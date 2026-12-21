//! Background API worker: owns the tokio runtime, the session lifecycle and
//! the per-request task fan-out.
//!
//! The worker runs on its own OS thread with a multi-thread tokio runtime so
//! the egui event loop never blocks on network I/O. Tokens are never logged.
//!
//! Ownership model:
//! - Every installed [`ApiClient`] gets a monotonically increasing
//!   *session generation* (`session_generation`). Events produced on behalf of
//!   that client (`TokensUpdated`, `Connectivity`, `SessionExpired`,
//!   `Response`) carry its generation so the UI can ignore events from a
//!   discarded/replaced session.
//! - Every login attempt carries an `attempt_id` chosen by the UI. The worker
//!   resolves cancel-versus-commit atomically under the state lock and emits
//!   exactly one terminal `LoginFinished` per attempt.

use std::collections::HashSet;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use chrono::Utc;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::task::JoinHandle;

use super::*;
use crate::auth::{self, DevicePoll};
use crate::config::{Config, QualityPref};

pub type RequestId = u64;

#[allow(dead_code)] // Variants are sent by the UI tasks; the worker maps all of them.
#[derive(Clone, Debug)]
pub enum ApiRequest {
    DailyMixes,
    DiscoveryMixes,
    NewReleaseMixes,
    Search {
        kind: SearchKind,
        query: String,
        next: Option<String>,
    },
    FavoriteTracks,
    FavoriteAlbums,
    FavoriteArtists,
    UserPlaylists,
    OwnedPlaylistIds,
    Album {
        id: u64,
    },
    AlbumTracks {
        id: u64,
    },
    Artist {
        id: u64,
    },
    ArtistTopTracks {
        id: u64,
    },
    ArtistAlbums {
        id: u64,
        kind: AlbumKind,
    },
    ArtistBio {
        id: u64,
    },
    Playlist {
        uuid: String,
    },
    PlaylistTracks {
        uuid: String,
        next: Option<String>,
    },
    MixTracks {
        mix_id: String,
    },
    Lyrics {
        track_id: u64,
    },
    ResolveStream {
        track_id: u64,
        quality: QualityPref,
    },
    RadioTrack {
        track_id: u64,
    },
    RadioArtist {
        artist_id: u64,
    },
    SetFavoriteTrack {
        track_id: u64,
        favorite: bool,
    },
    SetFavoriteAlbum {
        album_id: u64,
        favorite: bool,
    },
    SetFollowArtist {
        artist_id: u64,
        follow: bool,
    },
    CreatePlaylist {
        name: String,
    },
    RenamePlaylist {
        uuid: String,
        name: String,
    },
    DeletePlaylist {
        uuid: String,
    },
    AddToPlaylist {
        uuid: String,
        track_id: u64,
    },
    RemoveFromPlaylist {
        uuid: String,
        track_id: u64,
        item_id: String,
    },
    MovePlaylistItem {
        uuid: String,
        track_id: u64,
        item_id: String,
        before_item_id: Option<String>,
    },
    SetPlaylistSaved {
        uuid: String,
        saved: bool,
    },
    /// Track detail: maps to [`ApiPayload::TrackDetail`].
    TrackDetails {
        id: u64,
    },
}

#[allow(dead_code)] // Payload fields are read by the view tasks.
#[derive(Clone, Debug)]
pub enum ApiPayload {
    Unit,
    Playlists(Vec<Playlist>),
    Tracks(Vec<Track>),
    Albums(Vec<Album>),
    Artists(Vec<Artist>),
    FavoriteTracks(FavoriteTracks),
    FavoriteAlbums(FavoriteAlbums),
    FavoriteArtists(FavoriteArtists),
    SearchTracks(SearchPage<Track>),
    SearchAlbums(SearchPage<Album>),
    SearchArtists(SearchPage<Artist>),
    SearchPlaylists(SearchPage<Playlist>),
    OwnedPlaylistIds(HashSet<String>),
    AlbumDetail {
        album: Album,
        cover: Option<String>,
    },
    TrackDetail {
        track: Track,
        cover: Option<String>,
    },
    ArtistProfile(ArtistProfile),
    Playlist(Playlist),
    PlaylistPage(PlaylistPage),
    Lyrics(LyricsResponse),
    Stream(StreamInfo),
    AddOutcome(AddOutcome),
    /// Artist biography text (`get_artist_bio`).
    Bio(String),
}

#[derive(Debug)]
pub enum ApiEvent {
    LoginCode {
        attempt_id: u64,
        user_code: String,
        url: String,
    },
    LoginFinished {
        attempt_id: u64,
        result: Result<(), String>,
    },
    TokensUpdated {
        session_generation: u64,
        /// `Some(attempt_id)` when the update comes from a freshly authorized
        /// login; `None` for token renewals of the installed session.
        login_attempt: Option<u64>,
        update: TokenUpdate,
    },
    Connectivity {
        session_generation: u64,
        offline: bool,
    },
    SessionExpired {
        session_generation: u64,
        detail: String,
    },
    Response {
        id: RequestId,
        session_generation: u64,
        result: Result<ApiPayload, ApiError>,
    },
}

#[derive(Clone, Debug)]
pub enum WorkerCmd {
    StartLogin {
        attempt_id: u64,
    },
    CancelLogin {
        attempt_id: u64,
    },
    SignOut,
    Request {
        id: RequestId,
        req: ApiRequest,
    },
    Shutdown {
        /// Optional acknowledgement sent after the worker runtime has stopped
        /// emitting events (tasks cancelled), used for graceful shutdown.
        ack: Option<std::sync::mpsc::Sender<()>>,
    },
}

#[derive(Clone)]
pub struct ApiHandle {
    pub cmds: UnboundedSender<WorkerCmd>,
}

/// Error returned by command helpers when the worker thread is gone.
pub const WORKER_UNAVAILABLE: &str = "API worker unavailable";

impl ApiHandle {
    /// Sends a request to the worker command loop. Returns false when the
    /// worker channel is gone so callers can settle instead of waiting for a
    /// response that can never arrive.
    pub fn request(&self, id: RequestId, req: ApiRequest) -> bool {
        self.cmds.send(WorkerCmd::Request { id, req }).is_ok()
    }

    pub fn start_login(&self, attempt_id: u64) -> Result<(), String> {
        self.cmds
            .send(WorkerCmd::StartLogin { attempt_id })
            .map_err(|_| WORKER_UNAVAILABLE.to_owned())
    }

    pub fn cancel_login(&self, attempt_id: u64) -> Result<(), String> {
        self.cmds
            .send(WorkerCmd::CancelLogin { attempt_id })
            .map_err(|_| WORKER_UNAVAILABLE.to_owned())
    }

    pub fn sign_out(&self) -> Result<(), String> {
        self.cmds
            .send(WorkerCmd::SignOut)
            .map_err(|_| WORKER_UNAVAILABLE.to_owned())
    }

    pub fn shutdown(&self) {
        let _ = self.cmds.send(WorkerCmd::Shutdown { ack: None });
    }

    /// Graceful shutdown: asks the worker to stop, waits until its runtime has
    /// shut down (no more events can be emitted), and returns whether the
    /// acknowledgement arrived within `timeout`. Any events emitted before the
    /// stop remain queued in the event receiver for the caller to drain.
    pub fn shutdown_and_wait(&self, timeout: Duration) -> bool {
        let (ack_tx, ack_rx) = std::sync::mpsc::channel();
        if self
            .cmds
            .send(WorkerCmd::Shutdown { ack: Some(ack_tx) })
            .is_err()
        {
            return false;
        }
        matches!(ack_rx.recv_timeout(timeout), Ok(()))
    }
}

pub fn spawn_api_worker(
    cfg: Config,
    ctx: egui::Context,
) -> (ApiHandle, UnboundedReceiver<ApiEvent>) {
    spawn_api_worker_with(cfg, Endpoints::default(), ctx)
}

pub fn spawn_api_worker_with(
    cfg: Config,
    endpoints: Endpoints,
    ctx: egui::Context,
) -> (ApiHandle, UnboundedReceiver<ApiEvent>) {
    spawn_api_worker_with_options(cfg, endpoints, ctx, DEFAULT_RETRY_BACKOFF)
}

/// Test seam: same as [`spawn_api_worker_with`] with an injectable initial
/// offline-retry backoff (doubles up to 30 s).
pub(crate) fn spawn_api_worker_with_options(
    cfg: Config,
    endpoints: Endpoints,
    ctx: egui::Context,
    retry_initial_backoff: Duration,
) -> (ApiHandle, UnboundedReceiver<ApiEvent>) {
    spawn_api_worker_with_options_and_clock(
        cfg,
        endpoints,
        ctx,
        retry_initial_backoff,
        system_clock(),
    )
}

/// Test seam: same as [`spawn_api_worker_with_options`] with an injectable
/// token-expiry clock so retry-margin tests do not depend on wall-clock timing.
pub(crate) fn spawn_api_worker_with_options_and_clock(
    cfg: Config,
    endpoints: Endpoints,
    ctx: egui::Context,
    retry_initial_backoff: Duration,
    clock: ClockFn,
) -> (ApiHandle, UnboundedReceiver<ApiEvent>) {
    spawn_api_worker_with_options_clock_gate(
        cfg,
        endpoints,
        ctx,
        retry_initial_backoff,
        clock,
        None,
    )
}

/// Test seam: controlled clock plus an optional retry gate. The first offline
/// retry waits for one semaphore permit before synchronizing, letting tests
/// advance the injected clock before the retry can run.
pub(crate) fn spawn_api_worker_with_options_clock_gate(
    cfg: Config,
    endpoints: Endpoints,
    ctx: egui::Context,
    retry_initial_backoff: Duration,
    clock: ClockFn,
    retry_gate: Option<Arc<tokio::sync::Semaphore>>,
) -> (ApiHandle, UnboundedReceiver<ApiEvent>) {
    let (cmd_tx, cmd_rx) = unbounded_channel();
    let (event_tx, event_rx) = unbounded_channel();
    std::thread::Builder::new()
        .name("tidal-api-worker".to_owned())
        .spawn(move || {
            worker_main(
                cfg,
                endpoints,
                cmd_rx,
                event_tx,
                ctx,
                retry_initial_backoff,
                clock,
                retry_gate,
            )
        })
        .expect("failed to spawn API worker thread");
    (ApiHandle { cmds: cmd_tx }, event_rx)
}

/// First session generation assigned to the startup probe (the UI starts
/// expecting this generation when the stored config contains tokens).
pub const INITIAL_SESSION_GENERATION: u64 = 1;
pub const NOT_SIGNED_IN: &str = "not signed in";
pub const EXPIRED_CODE: &str = "expired_token";
pub const ACCESS_DENIED_CODE: &str = "access_denied";
pub const INCOMPLETE_SESSION_CODE: &str = "incomplete_session";
pub const LOGIN_CANCELLED_CODE: &str = "cancelled";
pub const INVALID_DEVICE_LIFETIME_CODE: &str = "invalid_device_lifetime";

const DEFAULT_RETRY_BACKOFF: Duration = Duration::from_secs(2);
const MAX_RETRY_BACKOFF: Duration = Duration::from_secs(30);
const MIN_RETRY_BACKOFF: Duration = Duration::from_millis(1);

enum ForwarderCmd {
    /// Drain every token update already queued for the active generation,
    /// forward them, and acknowledge on the oneshot.
    Flush(tokio::sync::oneshot::Sender<()>),
}

struct TokenForwarderHandle {
    flush_tx: UnboundedSender<ForwarderCmd>,
    task: JoinHandle<()>,
}

struct ClientSlot {
    client: Arc<ApiClient>,
    generation: u64,
    forwarder: TokenForwarderHandle,
}

struct ActiveLogin {
    attempt_id: u64,
    task: JoinHandle<()>,
}

struct WorkerState {
    cfg: Config,
    client: Option<ClientSlot>,
    session_generation: u64,
    active_login: Option<ActiveLogin>,
    clock: ClockFn,
    retry_gate: Option<Arc<tokio::sync::Semaphore>>,
}

fn lock_state(state: &Mutex<WorkerState>) -> MutexGuard<'_, WorkerState> {
    state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn emit(tx: &UnboundedSender<ApiEvent>, ctx: &egui::Context, event: ApiEvent) {
    let _ = tx.send(event);
    ctx.request_repaint();
}

fn slot_matches(guard: &WorkerState, client: &Arc<ApiClient>, generation: u64) -> bool {
    guard
        .client
        .as_ref()
        .is_some_and(|slot| slot.generation == generation && Arc::ptr_eq(&slot.client, client))
}

fn client_is_active(state: &Mutex<WorkerState>, client: &Arc<ApiClient>, generation: u64) -> bool {
    let guard = lock_state(state);
    slot_matches(&guard, client, generation)
}

fn login_is_active(state: &Mutex<WorkerState>, attempt_id: u64) -> bool {
    lock_state(state)
        .active_login
        .as_ref()
        .is_some_and(|active| active.attempt_id == attempt_id)
}

/// Emits a login event only while `attempt_id` is still the active attempt.
fn emit_login_active(
    state: &Mutex<WorkerState>,
    attempt_id: u64,
    tx: &UnboundedSender<ApiEvent>,
    ctx: &egui::Context,
    event: ApiEvent,
) -> bool {
    let guard = lock_state(state);
    if guard
        .active_login
        .as_ref()
        .is_none_or(|active| active.attempt_id != attempt_id)
    {
        return false;
    }
    emit(tx, ctx, event);
    true
}

/// Resolves an attempt with a terminal error (expiry, denial, cancel,
/// incomplete session, network failure). No-op if the attempt was already
/// resolved (e.g. cancellation won the race).
fn finish_login_error(
    state: &Mutex<WorkerState>,
    attempt_id: u64,
    code: String,
    tx: &UnboundedSender<ApiEvent>,
    ctx: &egui::Context,
) {
    let mut guard = lock_state(state);
    if guard
        .active_login
        .as_ref()
        .is_some_and(|active| active.attempt_id == attempt_id)
    {
        guard.active_login = None;
        emit(
            tx,
            ctx,
            ApiEvent::LoginFinished {
                attempt_id,
                result: Err(code),
            },
        );
    }
}

fn finish_login_expired(
    state: &Mutex<WorkerState>,
    attempt_id: u64,
    tx: &UnboundedSender<ApiEvent>,
    ctx: &egui::Context,
) {
    finish_login_error(state, attempt_id, EXPIRED_CODE.to_owned(), tx, ctx);
}

/// RFC 8628 §3.5: on `slow_down`, add 5 seconds to the current interval and
/// honor a larger server-supplied interval (never below 1 s).
pub(crate) fn slow_down_interval(current_secs: u64, server_interval: Option<u64>) -> u64 {
    let increased = current_secs.saturating_add(5).max(1);
    match server_interval {
        Some(server) => increased.max(server.max(1)),
        None => increased,
    }
}

#[allow(clippy::too_many_arguments)]
fn worker_main(
    cfg: Config,
    endpoints: Endpoints,
    mut cmd_rx: UnboundedReceiver<WorkerCmd>,
    event_tx: UnboundedSender<ApiEvent>,
    ctx: egui::Context,
    retry_initial_backoff: Duration,
    clock: ClockFn,
    retry_gate: Option<Arc<tokio::sync::Semaphore>>,
) {
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            tracing::error!("no se pudo crear el runtime del worker de API: {err}");
            return;
        }
    };
    let shutdown_ack = runtime.block_on(worker_loop(
        cfg,
        endpoints,
        &mut cmd_rx,
        event_tx,
        ctx,
        retry_initial_backoff,
        clock,
        retry_gate,
    ));
    // Cancel every spawned task first: after this returns no task can emit
    // events, so an acknowledgement is a true "worker stopped" barrier.
    runtime.shutdown_timeout(Duration::from_secs(1));
    if let Some(ack) = shutdown_ack {
        let _ = ack.send(());
    }
}

#[allow(clippy::too_many_arguments)]
async fn worker_loop(
    initial_cfg: Config,
    endpoints: Endpoints,
    cmd_rx: &mut UnboundedReceiver<WorkerCmd>,
    event_tx: UnboundedSender<ApiEvent>,
    ctx: egui::Context,
    retry_initial_backoff: Duration,
    clock: ClockFn,
    retry_gate: Option<Arc<tokio::sync::Semaphore>>,
) -> Option<std::sync::mpsc::Sender<()>> {
    let state = Arc::new(Mutex::new(WorkerState {
        cfg: initial_cfg,
        client: None,
        session_generation: 0,
        active_login: None,
        clock,
        retry_gate,
    }));

    // Startup probe runs concurrently with the command loop so login/cancel
    // commands are processed immediately even while the old session is being
    // checked. It claims session generation 1 (the generation the UI expects
    // for a stored session).
    let startup = {
        let guard = lock_state(&state);
        let stored = guard.cfg.refresh_token.is_some() || guard.cfg.access_token.is_some();
        stored.then(|| guard.cfg.clone())
    };
    if let Some(cfg_snapshot) = startup {
        let (generation, client) = {
            let mut guard = lock_state(&state);
            install_client_locked(
                &state,
                &mut guard,
                &cfg_snapshot,
                &endpoints,
                &event_tx,
                &ctx,
            )
        };
        tokio::spawn(run_startup_probe(
            state.clone(),
            client,
            generation,
            event_tx.clone(),
            ctx.clone(),
            retry_initial_backoff,
        ));
    }
    let mut shutdown_ack: Option<std::sync::mpsc::Sender<()>> = None;

    while let Some(cmd) = cmd_rx.recv().await {
        match cmd {
            WorkerCmd::StartLogin { attempt_id } => {
                let mut guard = lock_state(&state);
                if let Some(old) = guard.active_login.take() {
                    emit(
                        &event_tx,
                        &ctx,
                        ApiEvent::LoginFinished {
                            attempt_id: old.attempt_id,
                            result: Err(LOGIN_CANCELLED_CODE.to_owned()),
                        },
                    );
                    old.task.abort();
                }
                let task = tokio::spawn(run_login(
                    state.clone(),
                    endpoints.clone(),
                    event_tx.clone(),
                    ctx.clone(),
                    attempt_id,
                    retry_initial_backoff,
                ));
                guard.active_login = Some(ActiveLogin { attempt_id, task });
            }
            WorkerCmd::CancelLogin { attempt_id } => {
                let handle = {
                    let mut guard = lock_state(&state);
                    if guard
                        .active_login
                        .as_ref()
                        .is_some_and(|active| active.attempt_id == attempt_id)
                    {
                        let active = guard.active_login.take().expect("active login checked");
                        emit(
                            &event_tx,
                            &ctx,
                            ApiEvent::LoginFinished {
                                attempt_id,
                                result: Err(LOGIN_CANCELLED_CODE.to_owned()),
                            },
                        );
                        Some(active.task)
                    } else {
                        // Commit already won (or the attempt is unknown): cancel
                        // is a no-op and the success outcome stands.
                        None
                    }
                };
                if let Some(handle) = handle {
                    handle.abort();
                }
            }
            WorkerCmd::SignOut => {
                let handle = {
                    let mut guard = lock_state(&state);
                    if let Some(old) = guard.client.as_ref() {
                        old.client.close_token_publication();
                    }
                    guard.session_generation = guard.session_generation.wrapping_add(1);
                    if let Some(old) = guard.client.take() {
                        old.forwarder.task.abort();
                    }
                    guard.cfg.clear_auth();
                    guard.active_login.take().map(|active| {
                        emit(
                            &event_tx,
                            &ctx,
                            ApiEvent::LoginFinished {
                                attempt_id: active.attempt_id,
                                result: Err(LOGIN_CANCELLED_CODE.to_owned()),
                            },
                        );
                        active.task
                    })
                };
                if let Some(handle) = handle {
                    handle.abort();
                }
            }
            WorkerCmd::Request { id, req } => {
                // Read the client slot and its generation together under one
                // lock: a no-client response must carry the generation that was
                // current while the slot was empty, never a later login's.
                let ready = {
                    let guard = lock_state(&state);
                    match guard.client.as_ref() {
                        Some(slot) => Ok((slot.client.clone(), slot.generation)),
                        None => Err(guard.session_generation),
                    }
                };
                let (client, generation) = match ready {
                    Ok(slot) => slot,
                    Err(generation) => {
                        emit(
                            &event_tx,
                            &ctx,
                            ApiEvent::Response {
                                id,
                                session_generation: generation,
                                result: Err(ApiError::Unauthorized(NOT_SIGNED_IN.to_owned())),
                            },
                        );
                        continue;
                    }
                };
                let task_state = state.clone();
                let task_events = event_tx.clone();
                let task_ctx = ctx.clone();
                tokio::spawn(async move {
                    // Lyrics are optional panel data: a direct resource 401
                    // must surface as a request error without expiring a still
                    // valid session. A rejected token refresh (invalid_grant)
                    // still means the session credentials are invalid and
                    // expires it like any required request.
                    let (result, expired) = match req {
                        ApiRequest::Lyrics { track_id } => {
                            match client.get_track_lyrics_optional(track_id).await {
                                Ok(resp) => (Ok(ApiPayload::Lyrics(resp)), None),
                                Err(OptionalApiError::RefreshFailed(ApiError::Unauthorized(
                                    detail,
                                ))) => (Err(ApiError::Unauthorized(detail.clone())), Some(detail)),
                                Err(OptionalApiError::RefreshFailed(err))
                                | Err(OptionalApiError::Request(err)) => (Err(err), None),
                            }
                        }
                        other => {
                            let result = execute_request(&client, other).await;
                            let expired = match &result {
                                Err(ApiError::Unauthorized(detail)) => Some(detail.clone()),
                                _ => None,
                            };
                            (result, expired)
                        }
                    };
                    emit(
                        &task_events,
                        &task_ctx,
                        ApiEvent::Response {
                            id,
                            session_generation: generation,
                            result,
                        },
                    );
                    if let Some(detail) = expired {
                        expire_session(
                            &task_state,
                            &client,
                            generation,
                            detail,
                            &task_events,
                            &task_ctx,
                        );
                    }
                });
            }
            WorkerCmd::Shutdown { ack } => {
                // Atomic cutoff: under the state lock close the active
                // client's publication gate (no token update can be sent after
                // this boundary; everything committed before it is already in
                // the token channel) and detach/cancel the active login so it
                // cannot commit a fresh login after the cutoff either.
                let login_handle = {
                    let mut guard = lock_state(&state);
                    if let Some(slot) = guard.client.as_ref() {
                        slot.client.close_token_publication();
                    }
                    guard.active_login.take().map(|active| active.task)
                };
                if let Some(handle) = login_handle {
                    handle.abort();
                }
                // Complete the active generation's token handoff: every update
                // committed before the cutoff is drained and forwarded before
                // the generation is invalidated. Uncommitted grants are not
                // waited for (their later publication is discarded by the gate).
                flush_active_token_forwarder(&state).await;
                let old_client = {
                    let mut guard = lock_state(&state);
                    guard.session_generation = guard.session_generation.wrapping_add(1);
                    guard.client.take()
                };
                if let Some(slot) = old_client {
                    slot.forwarder.task.abort();
                }
                shutdown_ack = ack;
                break;
            }
        }
    }
    let handle = lock_state(&state)
        .active_login
        .take()
        .map(|active| active.task);
    if let Some(handle) = handle {
        handle.abort();
    }
    shutdown_ack
}

/// Forwards one token update if `generation` is still the active session;
/// returns `false` once the generation moved on (stale updates are discarded).
fn forward_token_update(
    state: &Mutex<WorkerState>,
    generation: u64,
    event_tx: &UnboundedSender<ApiEvent>,
    ctx: &egui::Context,
    update: TokenUpdate,
) -> bool {
    let guard = lock_state(state);
    if guard.session_generation != generation {
        return false;
    }
    emit(
        event_tx,
        ctx,
        ApiEvent::TokensUpdated {
            session_generation: generation,
            login_attempt: None,
            update,
        },
    );
    drop(guard);
    true
}

/// Forwards `TokenUpdate`s from one client generation; once the session
/// generation moves on (sign-out, re-login, expiry) the forwarder stops so a
/// stale refresh can never resurrect old tokens in the UI. A `Flush` command
/// drains every already-queued update before acknowledging so worker shutdown
/// can hand off renewals published before the generation is invalidated.
fn spawn_token_forwarder(
    state: &Arc<Mutex<WorkerState>>,
    generation: u64,
    mut token_rx: UnboundedReceiver<TokenUpdate>,
    event_tx: &UnboundedSender<ApiEvent>,
    ctx: &egui::Context,
) -> TokenForwarderHandle {
    let (flush_tx, mut flush_rx) = unbounded_channel::<ForwarderCmd>();
    let forward_state = state.clone();
    let forward_events = event_tx.clone();
    let forward_ctx = ctx.clone();
    let task = tokio::spawn(async move {
        let mut token_open = true;
        let mut flush_open = true;
        while token_open || flush_open {
            tokio::select! {
                biased;
                update = token_rx.recv(), if token_open => {
                    match update {
                        Some(update) => {
                            if !forward_token_update(
                                &forward_state,
                                generation,
                                &forward_events,
                                &forward_ctx,
                                update,
                            ) {
                                return;
                            }
                        }
                        None => token_open = false,
                    }
                }
                cmd = flush_rx.recv(), if flush_open => {
                    match cmd {
                        Some(ForwarderCmd::Flush(done)) => {
                            let mut still_active = true;
                            while let Ok(update) = token_rx.try_recv() {
                                if !forward_token_update(
                                    &forward_state,
                                    generation,
                                    &forward_events,
                                    &forward_ctx,
                                    update,
                                ) {
                                    still_active = false;
                                    break;
                                }
                            }
                            let _ = done.send(());
                            if !still_active {
                                return;
                            }
                        }
                        None => flush_open = false,
                    }
                }
            }
        }
    });
    TokenForwarderHandle { flush_tx, task }
}

/// Asks the active generation's forwarder to drain and forward all token
/// updates already queued on the client→worker channel, bounded so a dead
/// forwarder can never block shutdown.
async fn flush_active_token_forwarder(state: &Arc<Mutex<WorkerState>>) {
    let flush_tx = {
        let guard = lock_state(state);
        guard
            .client
            .as_ref()
            .map(|slot| slot.forwarder.flush_tx.clone())
    };
    if let Some(flush_tx) = flush_tx {
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        if flush_tx.send(ForwarderCmd::Flush(done_tx)).is_ok() {
            let _ = tokio::time::timeout(Duration::from_millis(750), done_rx).await;
        }
    }
}

/// Installs a new client and its token forwarder under a fresh session
/// generation. The caller must hold the state lock.
fn install_client_locked(
    state: &Arc<Mutex<WorkerState>>,
    guard: &mut WorkerState,
    cfg: &Config,
    endpoints: &Endpoints,
    event_tx: &UnboundedSender<ApiEvent>,
    ctx: &egui::Context,
) -> (u64, Arc<ApiClient>) {
    guard.session_generation = guard.session_generation.wrapping_add(1);
    let generation = guard.session_generation;
    let (token_tx, token_rx) = unbounded_channel::<TokenUpdate>();
    let clock = guard.clock.clone();
    let client = Arc::new(ApiClient::new_with_clock(
        cfg,
        endpoints.clone(),
        token_tx,
        clock,
    ));
    if let Some(old) = guard.client.take() {
        old.client.close_token_publication();
        old.forwarder.task.abort();
    }
    let forwarder = spawn_token_forwarder(state, generation, token_rx, event_tx, ctx);
    guard.client = Some(ClientSlot {
        client: client.clone(),
        generation,
        forwarder,
    });
    (generation, client)
}

/// Atomically clears the matched client and queues `SessionExpired` under the
/// same lock so a replacement session can never be erased by a delayed expiry
/// (and a replacement installed first makes this a no-op).
fn expire_session(
    state: &Arc<Mutex<WorkerState>>,
    client: &Arc<ApiClient>,
    generation: u64,
    detail: String,
    event_tx: &UnboundedSender<ApiEvent>,
    ctx: &egui::Context,
) -> bool {
    let mut guard = lock_state(state);
    if !slot_matches(&guard, client, generation) {
        return false;
    }
    if let Some(old) = guard.client.take() {
        old.client.close_token_publication();
        old.forwarder.task.abort();
    }
    guard.cfg.clear_auth();
    guard.session_generation = guard.session_generation.wrapping_add(1);
    emit(
        event_tx,
        ctx,
        ApiEvent::SessionExpired {
            session_generation: generation,
            detail,
        },
    );
    true
}

async fn run_startup_probe(
    state: Arc<Mutex<WorkerState>>,
    client: Arc<ApiClient>,
    generation: u64,
    event_tx: UnboundedSender<ApiEvent>,
    ctx: egui::Context,
    retry_initial_backoff: Duration,
) {
    match client.sync_session_startup().await {
        Ok(()) => {}
        Err(SessionSyncError::GrantRejected(err)) => {
            let detail = match err {
                ApiError::Unauthorized(detail) => detail,
                other => other.to_string(),
            };
            expire_session(&state, &client, generation, detail, &event_tx, &ctx);
        }
        Err(SessionSyncError::LookupFailed(ApiError::Unauthorized(detail))) => {
            tracing::debug!(
                reason = %detail,
                "consulta de sesión rechazada al arrancar; se conserva la sesión"
            );
        }
        Err(SessionSyncError::GrantTransport(err)) => {
            tracing::debug!(
                reason = %err,
                "grant de token no disponible al arrancar; se reintentará sin cerrar sesión"
            );
            schedule_offline_retry(
                &state,
                &client,
                generation,
                &event_tx,
                &ctx,
                retry_initial_backoff,
            );
        }
        Err(SessionSyncError::LookupFailed(err)) => {
            tracing::debug!(
                reason = %err,
                "consulta de sesión no disponible al arrancar; se reintentará"
            );
            schedule_offline_retry(
                &state,
                &client,
                generation,
                &event_tx,
                &ctx,
                retry_initial_backoff,
            );
        }
        Err(SessionSyncError::Superseded) => {
            tracing::debug!(
                "consulta de sesión obsoleta al arrancar; se reintentará con el token actual"
            );
            schedule_offline_retry(
                &state,
                &client,
                generation,
                &event_tx,
                &ctx,
                retry_initial_backoff,
            );
        }
    }
}

/// Marks the active session offline and spawns the background retry loop.
fn schedule_offline_retry(
    state: &Arc<Mutex<WorkerState>>,
    client: &Arc<ApiClient>,
    generation: u64,
    event_tx: &UnboundedSender<ApiEvent>,
    ctx: &egui::Context,
    retry_initial_backoff: Duration,
) {
    let spawn_retry = {
        let guard = lock_state(state);
        if slot_matches(&guard, client, generation) {
            emit(
                event_tx,
                ctx,
                ApiEvent::Connectivity {
                    session_generation: generation,
                    offline: true,
                },
            );
            true
        } else {
            false
        }
    };
    if spawn_retry {
        tokio::spawn(run_offline_retry(
            state.clone(),
            client.clone(),
            generation,
            event_tx.clone(),
            ctx.clone(),
            retry_initial_backoff,
        ));
    }
}

/// Emits `Connectivity { offline: false }` if the client is still the active
/// session; returns whether the client is still active. Any token update just
/// published by the successful sync is forwarded first so the App receives the
/// recovered metadata before the online transition.
async fn emit_online_if_active(
    state: &Arc<Mutex<WorkerState>>,
    client: &Arc<ApiClient>,
    generation: u64,
    event_tx: &UnboundedSender<ApiEvent>,
    ctx: &egui::Context,
) -> bool {
    flush_active_token_forwarder(state).await;
    let guard = lock_state(state);
    if !slot_matches(&guard, client, generation) {
        return false;
    }
    emit(
        event_tx,
        ctx,
        ApiEvent::Connectivity {
            session_generation: generation,
            offline: false,
        },
    );
    true
}

/// Retries the failed startup synchronization with exponential backoff using
/// `sync_session_startup`, which distinguishes every outcome:
/// - refresh grant transport failure (`GrantTransport`) -> keep credentials,
///   stay offline, backoff;
/// - refresh grant rejected (`GrantRejected`, e.g. `invalid_grant`) -> expire
///   the session atomically;
/// - session lookup transport failure (`LookupFailed(Transport)`) -> keep
///   credentials, stay offline, backoff (a freshly granted token is reused so
///   the next attempt retries only the lookup);
/// - session lookup rejection (`LookupFailed(Unauthorized)`) -> retain the
///   session, report online and stop retrying;
/// - success -> report online.
async fn run_offline_retry(
    state: Arc<Mutex<WorkerState>>,
    client: Arc<ApiClient>,
    generation: u64,
    event_tx: UnboundedSender<ApiEvent>,
    ctx: egui::Context,
    initial_backoff: Duration,
) {
    let max_backoff = initial_backoff.max(MAX_RETRY_BACKOFF);
    let mut backoff = initial_backoff.max(MIN_RETRY_BACKOFF);
    loop {
        tokio::time::sleep(backoff).await;
        if !client_is_active(&state, &client, generation) {
            return;
        }
        // Optional test gate: the first retry cannot run until the test has
        // advanced the controlled clock (only gated for the first attempt).
        let retry_gate = lock_state(&state).retry_gate.take();
        if let Some(gate) = retry_gate {
            let Ok(permit) = gate.acquire().await else {
                return;
            };
            permit.forget();
            if !client_is_active(&state, &client, generation) {
                return;
            }
        }
        match client.sync_session_startup().await {
            Ok(()) => {
                emit_online_if_active(&state, &client, generation, &event_tx, &ctx).await;
                return;
            }
            Err(SessionSyncError::GrantRejected(err)) => {
                let detail = match err {
                    ApiError::Unauthorized(detail) => detail,
                    other => other.to_string(),
                };
                expire_session(&state, &client, generation, detail, &event_tx, &ctx);
                return;
            }
            Err(SessionSyncError::LookupFailed(ApiError::Unauthorized(detail))) => {
                tracing::debug!(
                    reason = %detail,
                    "consulta de sesión rechazada tras reintento; se conserva la sesión"
                );
                emit_online_if_active(&state, &client, generation, &event_tx, &ctx).await;
                return;
            }
            Err(SessionSyncError::GrantTransport(err)) => {
                tracing::debug!(reason = %err, "reintento de grant de token fallido");
                backoff = backoff.saturating_mul(2).min(max_backoff);
            }
            Err(SessionSyncError::LookupFailed(err)) => {
                tracing::debug!(reason = %err, "reintento de consulta de sesión fallido");
                backoff = backoff.saturating_mul(2).min(max_backoff);
            }
            Err(SessionSyncError::Superseded) => {
                tracing::debug!(
                    "consulta de sesión obsoleta durante reintento; se repite con el token actual"
                );
                backoff = backoff.saturating_mul(2).min(max_backoff);
            }
        }
    }
}

async fn run_login(
    state: Arc<Mutex<WorkerState>>,
    endpoints: Endpoints,
    event_tx: UnboundedSender<ApiEvent>,
    ctx: egui::Context,
    attempt_id: u64,
    retry_initial_backoff: Duration,
) {
    let base_cfg = {
        let guard = lock_state(&state);
        if guard
            .active_login
            .as_ref()
            .is_none_or(|active| active.attempt_id != attempt_id)
        {
            return;
        }
        guard.cfg.clone()
    };
    let client_id = auth::client_id(&base_cfg).to_owned();
    let client_secret = auth::client_secret(&base_cfg).to_owned();
    let http = auth::http_client();

    let start = match auth::start_device_flow(&http, &endpoints.auth, &client_id).await {
        Ok(start) => start,
        Err(err) => {
            finish_login_error(&state, attempt_id, err.to_string(), &event_tx, &ctx);
            return;
        }
    };
    // Compute a checked deadline BEFORE publishing the code: an absurd
    // expiresIn must never panic `Instant + Duration` after LoginCode is out.
    let deadline =
        match tokio::time::Instant::now().checked_add(Duration::from_secs(start.expires_in)) {
            Some(deadline) => deadline,
            None => {
                finish_login_error(
                    &state,
                    attempt_id,
                    INVALID_DEVICE_LIFETIME_CODE.to_owned(),
                    &event_tx,
                    &ctx,
                );
                return;
            }
        };
    if !emit_login_active(
        &state,
        attempt_id,
        &event_tx,
        &ctx,
        ApiEvent::LoginCode {
            attempt_id,
            user_code: start.user_code.clone(),
            url: start.verification_uri_complete.clone(),
        },
    ) {
        return;
    }

    let mut interval_secs = start.interval.max(1);
    loop {
        let sleep = tokio::time::sleep(Duration::from_secs(interval_secs));
        if tokio::time::timeout_at(deadline, sleep).await.is_err()
            || tokio::time::Instant::now() >= deadline
        {
            finish_login_expired(&state, attempt_id, &event_tx, &ctx);
            return;
        }
        if !login_is_active(&state, attempt_id) {
            return;
        }
        // Never start a new HTTP poll at or after the deadline (timeout_at
        // polls the wrapped future once before checking the deadline); the
        // timeout below only bounds polls that started before expiry.
        if tokio::time::Instant::now() >= deadline {
            finish_login_expired(&state, attempt_id, &event_tx, &ctx);
            return;
        }
        let poll = auth::poll_device_token(
            &http,
            &endpoints.auth,
            &client_id,
            &client_secret,
            &start.device_code,
        );
        let poll = match tokio::time::timeout_at(deadline, poll).await {
            Ok(poll) => {
                if tokio::time::Instant::now() >= deadline {
                    finish_login_expired(&state, attempt_id, &event_tx, &ctx);
                    return;
                }
                poll
            }
            Err(_) => {
                finish_login_expired(&state, attempt_id, &event_tx, &ctx);
                return;
            }
        };
        match poll {
            DevicePoll::Pending => {}
            DevicePoll::SlowDown(server_interval) => {
                interval_secs = slow_down_interval(interval_secs, server_interval);
            }
            DevicePoll::Expired => {
                finish_login_error(&state, attempt_id, EXPIRED_CODE.to_owned(), &event_tx, &ctx);
                return;
            }
            DevicePoll::AccessDenied => {
                finish_login_error(
                    &state,
                    attempt_id,
                    ACCESS_DENIED_CODE.to_owned(),
                    &event_tx,
                    &ctx,
                );
                return;
            }
            DevicePoll::Failed(message) => {
                finish_login_error(&state, attempt_id, message, &event_tx, &ctx);
                return;
            }
            DevicePoll::Authorized(token) => {
                complete_authorized_login(
                    &state,
                    &endpoints,
                    &event_tx,
                    &ctx,
                    attempt_id,
                    &base_cfg,
                    &http,
                    token,
                    retry_initial_backoff,
                )
                .await;
                return;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn complete_authorized_login(
    state: &Arc<Mutex<WorkerState>>,
    endpoints: &Endpoints,
    event_tx: &UnboundedSender<ApiEvent>,
    ctx: &egui::Context,
    attempt_id: u64,
    base_cfg: &Config,
    http: &reqwest::Client,
    token: auth::TokenResponse,
    retry_initial_backoff: Duration,
) {
    if !login_is_active(state, attempt_id) {
        return;
    }
    let mut next_cfg = base_cfg.clone();
    // A fresh device login uses ONLY the refresh token supplied by its own
    // response; previous tokens and account/session identity never carry over.
    next_cfg.clear_auth();
    auth::apply_token(&mut next_cfg, token, Utc::now());

    // A complete session needs both tokens; an incomplete fresh login must be
    // reported as a retryable error and never install a half session.
    let has_access = next_cfg
        .access_token
        .as_deref()
        .is_some_and(|value| !value.trim().is_empty());
    let has_refresh = next_cfg
        .refresh_token
        .as_deref()
        .is_some_and(|value| !value.trim().is_empty());
    if !has_access || !has_refresh {
        finish_login_error(
            state,
            attempt_id,
            INCOMPLETE_SESSION_CODE.to_owned(),
            event_tx,
            ctx,
        );
        return;
    }

    let access_token = next_cfg.access_token.clone().unwrap_or_default();
    let mut lookup_failed_transport = false;
    match auth::fetch_session(http, &endpoints.v1, &access_token).await {
        Ok(session) => auth::apply_session(&mut next_cfg, &session),
        Err(auth::AuthError::Rejected(detail)) => {
            finish_login_error(state, attempt_id, detail, event_tx, ctx);
            return;
        }
        Err(err) => {
            // Transport failure (including HTTP 408, classified as Transport
            // by `fetch_session`): persist the new credentials, but do not
            // treat the session lookup as successful. Once the new generation
            // is installed it stays offline and retries `/sessions` in the
            // background with the cached fresh token (no repeated grant).
            tracing::debug!(
                reason = %err,
                "no se pudo consultar la sesión tras el login; se conservan los datos del token y se reintentará sin conexión"
            );
            lookup_failed_transport = true;
        }
    }
    if !login_is_active(state, attempt_id) {
        return;
    }
    let update = TokenUpdate {
        access_token: next_cfg.access_token.clone().unwrap_or_default(),
        refresh_token: next_cfg.refresh_token.clone(),
        expires_at: next_cfg.expires_at.clone().unwrap_or_default(),
        session_id: next_cfg.session_id.clone(),
        user_id: next_cfg.user_id,
        country_code: (!next_cfg.country_code.trim().is_empty())
            .then(|| next_cfg.country_code.clone()),
    };
    // Commit atomically with respect to CancelLogin: whichever takes the state
    // lock first wins, and the commit queues tokens + the single terminal
    // success event under that same lock.
    let mut guard = lock_state(state);
    if guard
        .active_login
        .as_ref()
        .is_none_or(|active| active.attempt_id != attempt_id)
    {
        return;
    }
    guard.active_login = None;
    guard.cfg = next_cfg.clone();
    let (generation, client) =
        install_client_locked(state, &mut guard, &next_cfg, endpoints, event_tx, ctx);
    emit(
        event_tx,
        ctx,
        ApiEvent::TokensUpdated {
            session_generation: generation,
            login_attempt: Some(attempt_id),
            update,
        },
    );
    emit(
        event_tx,
        ctx,
        ApiEvent::LoginFinished {
            attempt_id,
            result: Ok(()),
        },
    );
    drop(guard);
    if lookup_failed_transport {
        // Emits Connectivity { offline: true } for the new generation and
        // spawns the background `/sessions` retry loop; lookup success later
        // emits the metadata update + online transition.
        schedule_offline_retry(
            state,
            &client,
            generation,
            event_tx,
            ctx,
            retry_initial_backoff,
        );
    }
}

async fn execute_request(client: &ApiClient, request: ApiRequest) -> Result<ApiPayload, ApiError> {
    match request {
        ApiRequest::DailyMixes => client.get_daily_mixes().await.map(ApiPayload::Playlists),
        ApiRequest::DiscoveryMixes => client
            .get_discovery_mixes()
            .await
            .map(ApiPayload::Playlists),
        ApiRequest::NewReleaseMixes => client
            .get_new_release_mixes()
            .await
            .map(ApiPayload::Playlists),
        ApiRequest::Search { kind, query, next } => match kind {
            SearchKind::Tracks => client
                .search_tracks(&query, next.as_deref())
                .await
                .map(ApiPayload::SearchTracks),
            SearchKind::Albums => client
                .search_albums(&query, next.as_deref())
                .await
                .map(ApiPayload::SearchAlbums),
            SearchKind::Artists => client
                .search_artists(&query, next.as_deref())
                .await
                .map(ApiPayload::SearchArtists),
            SearchKind::Playlists => client
                .search_playlists(&query, next.as_deref())
                .await
                .map(ApiPayload::SearchPlaylists),
        },
        ApiRequest::FavoriteTracks => client
            .get_favorite_tracks_collection()
            .await
            .map(ApiPayload::FavoriteTracks),
        ApiRequest::FavoriteAlbums => client
            .get_favorite_albums_collection()
            .await
            .map(ApiPayload::FavoriteAlbums),
        ApiRequest::FavoriteArtists => client
            .get_favorite_artists_collection()
            .await
            .map(ApiPayload::FavoriteArtists),
        ApiRequest::UserPlaylists => client.get_user_playlists().await.map(ApiPayload::Playlists),
        ApiRequest::OwnedPlaylistIds => client
            .get_owned_playlist_ids()
            .await
            .map(ApiPayload::OwnedPlaylistIds),
        ApiRequest::Album { id } => client
            .get_album(id)
            .await
            .map(|(album, cover)| ApiPayload::AlbumDetail { album, cover }),
        ApiRequest::AlbumTracks { id } => client.get_album_tracks(id).await.map(ApiPayload::Tracks),
        ApiRequest::Artist { id } => client
            .get_artist_profile(id)
            .await
            .map(ApiPayload::ArtistProfile),
        ApiRequest::ArtistTopTracks { id } => client
            .get_artist_top_tracks(id)
            .await
            .map(ApiPayload::Tracks),
        ApiRequest::ArtistAlbums { id, kind } => client
            .get_artist_albums(id, kind)
            .await
            .map(ApiPayload::Albums),
        ApiRequest::ArtistBio { id } => client.get_artist_bio(id).await.map(ApiPayload::Bio),
        ApiRequest::Playlist { uuid } => client.get_playlist(&uuid).await.map(ApiPayload::Playlist),
        ApiRequest::PlaylistTracks { uuid, next } => client
            .get_playlist_tracks(&uuid, next.as_deref())
            .await
            .map(ApiPayload::PlaylistPage),
        ApiRequest::MixTracks { mix_id } => client
            .get_mix_tracks(&mix_id)
            .await
            .map(ApiPayload::PlaylistPage),
        ApiRequest::Lyrics { track_id } => client
            .get_track_lyrics(track_id)
            .await
            .map(ApiPayload::Lyrics),
        ApiRequest::ResolveStream { track_id, quality } => client
            .resolve_stream(track_id, quality)
            .await
            .map(ApiPayload::Stream),
        ApiRequest::RadioTrack { track_id } => client
            .get_track_radio(track_id)
            .await
            .map(ApiPayload::Tracks),
        ApiRequest::RadioArtist { artist_id } => client
            .get_artist_radio(artist_id)
            .await
            .map(ApiPayload::Tracks),
        ApiRequest::SetFavoriteTrack { track_id, favorite } => client
            .set_favorite_track(track_id, favorite)
            .await
            .map(|()| ApiPayload::Unit),
        ApiRequest::SetFavoriteAlbum { album_id, favorite } => client
            .set_favorite_album(album_id, favorite)
            .await
            .map(|()| ApiPayload::Unit),
        ApiRequest::SetFollowArtist { artist_id, follow } => client
            .set_follow_artist(artist_id, follow)
            .await
            .map(|()| ApiPayload::Unit),
        ApiRequest::CreatePlaylist { name } => client
            .create_playlist(&name)
            .await
            .map(ApiPayload::Playlist),
        ApiRequest::RenamePlaylist { uuid, name } => client
            .rename_playlist(&uuid, &name)
            .await
            .map(|()| ApiPayload::Unit),
        ApiRequest::DeletePlaylist { uuid } => client
            .delete_playlist(&uuid)
            .await
            .map(|()| ApiPayload::Unit),
        ApiRequest::AddToPlaylist { uuid, track_id } => client
            .add_to_playlist(&uuid, track_id)
            .await
            .map(ApiPayload::AddOutcome),
        ApiRequest::RemoveFromPlaylist {
            uuid,
            track_id,
            item_id,
        } => client
            .remove_from_playlist(&uuid, track_id, &item_id)
            .await
            .map(|()| ApiPayload::Unit),
        ApiRequest::MovePlaylistItem {
            uuid,
            track_id,
            item_id,
            before_item_id,
        } => client
            .move_in_playlist(&uuid, track_id, &item_id, before_item_id.as_deref())
            .await
            .map(|()| ApiPayload::Unit),
        ApiRequest::SetPlaylistSaved { uuid, saved } => client
            .set_playlist_saved(&uuid, saved)
            .await
            .map(|()| ApiPayload::Unit),
        ApiRequest::TrackDetails { id } => client
            .get_track_details(id)
            .await
            .map(|(track, cover)| ApiPayload::TrackDetail { track, cover }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::io::Write as _;
    use std::sync::Mutex as StdMutex;
    use std::time::{Duration, Instant};

    use chrono::{TimeDelta, Utc};
    use serde_json::{Value, json};
    use wiremock::matchers::{body_string_contains, method, path};
    use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

    fn mock_endpoints(server: &MockServer) -> Endpoints {
        Endpoints {
            auth: format!("{}/oauth2", server.uri()),
            v1: format!("{}/v1", server.uri()),
            v2: format!("{}/v2", server.uri()),
        }
    }

    fn sequence_with_times(
        responders: Vec<ResponseTemplate>,
        times: Option<Arc<StdMutex<Vec<Instant>>>>,
    ) -> impl Respond {
        let queue = StdMutex::new(VecDeque::from(responders));
        move |_request: &Request| {
            if let Some(times) = &times {
                times
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push(Instant::now());
            }
            let mut queue = queue
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if queue.len() > 1 {
                queue.pop_front().expect("queued response")
            } else {
                queue
                    .front()
                    .cloned()
                    .unwrap_or_else(|| ResponseTemplate::new(500))
            }
        }
    }

    /// Responds with the queued templates in order; the last one repeats.
    fn sequence(responders: Vec<ResponseTemplate>) -> impl Respond {
        sequence_with_times(responders, None)
    }

    fn device_auth_mock(interval: u64) -> Mock {
        device_auth_mock_with_expiry(interval, 300)
    }

    fn device_auth_mock_with_expiry(interval: u64, expires_in: u64) -> Mock {
        Mock::given(method("POST"))
            .and(path("/oauth2/device_authorization"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "deviceCode": "dev-code-123",
                "userCode": "ABCD-1234",
                "verificationUri": "https://link.tidal.com",
                "verificationUriComplete": "https://link.tidal.com/ABCD-1234",
                "expiresIn": expires_in,
                "interval": interval
            })))
    }

    fn token_json(access: &str, refresh: &str) -> Value {
        json!({
            "access_token": access,
            "refresh_token": refresh,
            "expires_in": 3600,
            "user": {"userId": 4242, "countryCode": "AR"}
        })
    }

    fn token_ok(access: &str, refresh: &str) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(token_json(access, refresh))
    }

    fn session_ok(session_id: &str, user_id: u64, country: &str) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(json!({
            "sessionId": session_id,
            "userId": user_id,
            "countryCode": country
        }))
    }

    fn favorite_artists_json() -> Value {
        json!({
            "data": {
                "id": "me",
                "type": "userCollectionArtists",
                "relationships": {
                    "items": { "data": [ { "id": "8847", "type": "artists" } ] }
                }
            },
            "included": [
                { "id": "8847", "type": "artists", "attributes": { "name": "Daft Punk" } }
            ]
        })
    }

    fn album_tracks_json() -> Value {
        json!({
            "data": [
                { "id": "431291038", "type": "tracks", "meta": { "trackNumber": 1 } }
            ],
            "included": [
                {
                    "id": "431291038",
                    "type": "tracks",
                    "attributes": {
                        "title": "One More Time",
                        "duration": "PT5M20S",
                        "trackNumber": 1,
                        "discNumber": 1
                    },
                    "relationships": {
                        "artists": { "data": [ { "id": "8847", "type": "artists" } ] }
                    }
                },
                { "id": "8847", "type": "artists", "attributes": { "name": "Daft Punk" } }
            ]
        })
    }

    async fn next_event(rx: &mut UnboundedReceiver<ApiEvent>) -> ApiEvent {
        tokio::time::timeout(Duration::from_secs(20), rx.recv())
            .await
            .expect("timed out waiting for worker event")
            .expect("worker event channel closed")
    }

    /// Waits for the first event matching `predicate`, returning it together
    /// with every event skipped while waiting.
    async fn wait_for(
        rx: &mut UnboundedReceiver<ApiEvent>,
        mut predicate: impl FnMut(&ApiEvent) -> bool,
    ) -> (ApiEvent, Vec<ApiEvent>) {
        let mut skipped = Vec::new();
        loop {
            let event = next_event(rx).await;
            if predicate(&event) {
                return (event, skipped);
            }
            skipped.push(event);
        }
    }

    struct LoginEvents {
        code: Option<(u64, String, String)>,
        updates: Vec<(u64, Option<u64>, TokenUpdate)>,
        finished: (u64, Result<(), String>),
    }

    async fn complete_login(rx: &mut UnboundedReceiver<ApiEvent>) -> LoginEvents {
        let mut code = None;
        let mut updates = Vec::new();
        loop {
            match next_event(rx).await {
                ApiEvent::LoginCode {
                    attempt_id,
                    user_code,
                    url,
                } => code = Some((attempt_id, user_code, url)),
                ApiEvent::TokensUpdated {
                    session_generation,
                    login_attempt,
                    update,
                } => updates.push((session_generation, login_attempt, update)),
                ApiEvent::LoginFinished { attempt_id, result } => {
                    return LoginEvents {
                        code,
                        updates,
                        finished: (attempt_id, result),
                    };
                }
                other => panic!("unexpected event while logging in: {other:?}"),
            }
        }
    }

    fn request_paths<'a>(
        requests: &'a [wiremock::Request],
        suffix: &str,
    ) -> Vec<&'a wiremock::Request> {
        requests
            .iter()
            .filter(|request| request.url.path().ends_with(suffix))
            .collect()
    }

    async fn recorded(server: &MockServer) -> Vec<wiremock::Request> {
        server
            .received_requests()
            .await
            .expect("wiremock records requests by default")
    }

    fn valid_cfg(cfg: &mut Config) {
        cfg.access_token = Some("valid-access".to_owned());
        cfg.refresh_token = Some("valid-refresh".to_owned());
        cfg.expires_at = Some((Utc::now() + TimeDelta::hours(2)).to_rfc3339());
        cfg.session_id = Some("stale-session".to_owned());
        cfg.user_id = Some(1);
        cfg.country_code = "US".to_owned();
    }

    #[derive(Clone)]
    struct Gate {
        inner: Arc<(StdMutex<bool>, std::sync::Condvar)>,
    }

    impl Gate {
        fn new() -> Self {
            Self {
                inner: Arc::new((StdMutex::new(false), std::sync::Condvar::new())),
            }
        }

        fn wait(&self) {
            let (lock, cv) = &*self.inner;
            let mut open = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            while !*open {
                open = cv
                    .wait(open)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
            }
        }

        fn release(&self) {
            let (lock, cv) = &*self.inner;
            let mut open = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            *open = true;
            cv.notify_all();
        }
    }

    struct TestHttpRequest {
        path: String,
        body: String,
    }

    /// Minimal HTTP test server that spawns one thread per connection, so a
    /// responder can block on a [`Gate`] without starving other requests. Used
    /// by the deterministic race tests. Dropping the fixture signals the accept
    /// loop to stop, releases every registered gate (so pending handlers cannot
    /// hang), joins the accept loop and joins every connection thread.
    struct GatedServer {
        addr: std::net::SocketAddr,
        shutdown: Arc<std::sync::atomic::AtomicBool>,
        gates: Vec<Gate>,
        accept_thread: Option<std::thread::JoinHandle<()>>,
        connection_threads: Arc<StdMutex<Vec<std::thread::JoinHandle<()>>>>,
    }

    impl GatedServer {
        fn start<F>(gates: Vec<Gate>, handler: F) -> Self
        where
            F: Fn(TestHttpRequest) -> (u16, String) + Send + Sync + 'static,
        {
            use std::sync::atomic::{AtomicBool, Ordering};
            let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind gated server");
            listener
                .set_nonblocking(true)
                .expect("nonblocking gated server");
            let addr = listener.local_addr().expect("gated server addr");
            let handler = Arc::new(handler);
            let shutdown = Arc::new(AtomicBool::new(false));
            let connection_threads =
                Arc::new(StdMutex::new(Vec::<std::thread::JoinHandle<()>>::new()));
            let accept_shutdown = shutdown.clone();
            let accept_connections = connection_threads.clone();
            let accept_thread = std::thread::spawn(move || {
                while !accept_shutdown.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            let handler = handler.clone();
                            let connection = std::thread::spawn(move || {
                                let Some(request) = read_test_http_request(&mut stream) else {
                                    return;
                                };
                                let (status, body) = handler(request);
                                let reason = match status {
                                    200 => "OK",
                                    400 => "Bad Request",
                                    401 => "Unauthorized",
                                    503 => "Service Unavailable",
                                    _ => "Error",
                                };
                                let response = format!(
                                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                    body.len()
                                );
                                let _ = stream.write_all(response.as_bytes());
                                let _ = stream.flush();
                            });
                            accept_connections
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner())
                                .push(connection);
                        }
                        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(2));
                        }
                        Err(_) => break,
                    }
                }
            });
            Self {
                addr,
                shutdown,
                gates,
                accept_thread: Some(accept_thread),
                connection_threads,
            }
        }

        fn base(&self) -> String {
            format!("http://{}", self.addr)
        }
    }

    impl Drop for GatedServer {
        fn drop(&mut self) {
            use std::sync::atomic::Ordering;
            self.shutdown.store(true, Ordering::SeqCst);
            // Release handlers blocked on gates so their connection threads can
            // finish and be joined.
            for gate in &self.gates {
                gate.release();
            }
            if let Some(thread) = self.accept_thread.take() {
                let _ = thread.join();
            }
            let handles = {
                let mut guard = self
                    .connection_threads
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                std::mem::take(&mut *guard)
            };
            for handle in handles {
                let _ = handle.join();
            }
        }
    }

    fn read_test_http_request(stream: &mut std::net::TcpStream) -> Option<TestHttpRequest> {
        use std::io::{Read, Write};
        let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
        let mut buffer = Vec::new();
        let mut chunk = [0_u8; 4096];
        let header_end;
        loop {
            let read = stream.read(&mut chunk).ok()?;
            if read == 0 {
                return None;
            }
            buffer.extend_from_slice(&chunk[..read]);
            if let Some(position) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
                header_end = position + 4;
                break;
            }
        }
        let header_text = String::from_utf8_lossy(&buffer[..header_end]).into_owned();
        let mut lines = header_text.lines();
        let request_line = lines.next().unwrap_or_default();
        let target = request_line.split_whitespace().nth(1).unwrap_or_default();
        let path = target.split('?').next().unwrap_or_default().to_owned();
        let mut content_length = 0_usize;
        for line in lines {
            if let Some((name, value)) = line.split_once(':')
                && name.trim().eq_ignore_ascii_case("content-length")
            {
                content_length = value.trim().parse().unwrap_or(0);
            }
        }
        let mut body = buffer[header_end..].to_vec();
        while body.len() < content_length {
            let read = stream.read(&mut chunk).ok()?;
            if read == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..read]);
        }
        let _ = stream.flush();
        Some(TestHttpRequest {
            path,
            body: String::from_utf8_lossy(&body).into_owned(),
        })
    }

    fn device_auth_json(interval: u64, expires_in: u64) -> Value {
        json!({
            "deviceCode": "dev-code-123",
            "userCode": "ABCD-1234",
            "verificationUri": "https://link.tidal.com",
            "verificationUriComplete": "https://link.tidal.com/ABCD-1234",
            "expiresIn": expires_in,
            "interval": interval
        })
    }

    fn token_json_without_refresh(access: &str) -> Value {
        json!({
            "access_token": access,
            "expires_in": 3600,
            "user": {"userId": 4242, "countryCode": "AR"}
        })
    }

    #[test]
    fn handle_command_helpers_report_closed_worker() {
        let (tx, rx) = unbounded_channel::<WorkerCmd>();
        drop(rx);
        let handle = ApiHandle { cmds: tx };
        assert_eq!(handle.start_login(1).unwrap_err(), WORKER_UNAVAILABLE);
        assert_eq!(handle.cancel_login(1).unwrap_err(), WORKER_UNAVAILABLE);
        assert_eq!(handle.sign_out().unwrap_err(), WORKER_UNAVAILABLE);
    }

    #[test]
    fn slow_down_interval_adds_five_seconds_and_honors_larger_server_interval() {
        assert_eq!(slow_down_interval(10, None), 15);
        assert_eq!(slow_down_interval(10, Some(12)), 15);
        assert_eq!(slow_down_interval(10, Some(20)), 20);
        assert_eq!(slow_down_interval(1, Some(0)), 6);
        assert_eq!(slow_down_interval(0, None), 5);
    }

    #[tokio::test]
    async fn request_without_session_returns_unauthorized() {
        let ctx = egui::Context::default();
        let (handle, mut rx) = spawn_api_worker(Config::default(), ctx);
        handle.request(7, ApiRequest::FavoriteTracks);

        match next_event(&mut rx).await {
            ApiEvent::Response {
                id,
                session_generation,
                result,
            } => {
                assert_eq!(id, 7);
                assert_eq!(session_generation, 0);
                match result {
                    Err(ApiError::Unauthorized(message)) => {
                        assert_eq!(message, NOT_SIGNED_IN);
                    }
                    other => panic!("expected Unauthorized(\"not signed in\"), got {other:?}"),
                }
            }
            other => panic!("expected Response, got {other:?}"),
        }
        handle.shutdown();
    }

    #[tokio::test]
    async fn login_flow_emits_code_tokens_and_serves_requests() {
        let server = MockServer::start().await;
        device_auth_mock(1).mount(&server).await;
        Mock::given(method("POST"))
            .and(path("/oauth2/token"))
            .respond_with(token_ok("login-access", "login-refresh"))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/sessions"))
            .respond_with(session_ok("sess-login", 4242, "AR"))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v2/userCollectionArtists/me"))
            .respond_with(ResponseTemplate::new(200).set_body_json(favorite_artists_json()))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v2/albums/55/relationships/items"))
            .respond_with(ResponseTemplate::new(200).set_body_json(album_tracks_json()))
            .mount(&server)
            .await;

        let ctx = egui::Context::default();
        let (handle, mut rx) =
            spawn_api_worker_with(Config::default(), mock_endpoints(&server), ctx);
        handle.start_login(7).expect("worker running");

        let events = complete_login(&mut rx).await;
        assert_eq!(
            events.code,
            Some((
                7,
                "ABCD-1234".to_owned(),
                "https://link.tidal.com/ABCD-1234".to_owned()
            ))
        );
        assert_eq!(events.finished, (7, Ok(())));
        assert_eq!(
            events.updates.len(),
            1,
            "login must emit exactly one TokensUpdated"
        );
        let (generation, login_attempt, update) = &events.updates[0];
        assert_eq!(*generation, 1);
        assert_eq!(*login_attempt, Some(7));
        assert_eq!(update.access_token, "login-access");
        assert_eq!(update.refresh_token.as_deref(), Some("login-refresh"));
        assert_eq!(update.session_id.as_deref(), Some("sess-login"));
        assert_eq!(update.user_id, Some(4242));
        assert_eq!(update.country_code.as_deref(), Some("AR"));
        assert!(
            chrono::DateTime::parse_from_rfc3339(&update.expires_at).is_ok(),
            "expires_at must be RFC 3339, got {}",
            update.expires_at
        );

        // FavoriteArtists -> ApiPayload::FavoriteArtists
        handle.request(1, ApiRequest::FavoriteArtists);
        let (event, skipped) = wait_for(&mut rx, |event| {
            matches!(event, ApiEvent::Response { id: 1, .. })
        })
        .await;
        assert!(skipped.is_empty(), "unexpected events: {skipped:?}");
        match event {
            ApiEvent::Response {
                session_generation,
                result,
                ..
            } => {
                assert_eq!(session_generation, 1);
                match result {
                    Ok(ApiPayload::FavoriteArtists(favorites)) => {
                        assert_eq!(favorites.artists.len(), 1);
                        assert_eq!(favorites.artists[0].id, 8847);
                        assert_eq!(favorites.artists[0].name, "Daft Punk");
                        assert!(favorites.member_ids.contains(&8847));
                    }
                    other => panic!("expected FavoriteArtists payload, got {other:?}"),
                }
            }
            other => panic!("expected Response, got {other:?}"),
        }

        // AlbumTracks -> ApiPayload::Tracks
        handle.request(2, ApiRequest::AlbumTracks { id: 55 });
        let (event, skipped) = wait_for(&mut rx, |event| {
            matches!(event, ApiEvent::Response { id: 2, .. })
        })
        .await;
        assert!(skipped.is_empty(), "unexpected events: {skipped:?}");
        match event {
            ApiEvent::Response { result, .. } => match result {
                Ok(ApiPayload::Tracks(tracks)) => {
                    assert_eq!(tracks.len(), 1);
                    assert_eq!(tracks[0].id, 431291038);
                    assert_eq!(tracks[0].title, "One More Time");
                    assert_eq!(tracks[0].album_id(), Some(55));
                }
                other => panic!("expected Tracks payload, got {other:?}"),
            },
            other => panic!("expected Response, got {other:?}"),
        }

        let requests = recorded(&server).await;
        assert_eq!(
            request_paths(&requests, "/oauth2/device_authorization").len(),
            1
        );
        assert_eq!(request_paths(&requests, "/oauth2/token").len(), 1);
        let artist_request = request_paths(&requests, "/v2/userCollectionArtists/me")
            .into_iter()
            .next()
            .expect("favorite artists request recorded");
        assert_eq!(
            artist_request
                .headers
                .get("authorization")
                .expect("authorization header")
                .to_str()
                .unwrap(),
            "Bearer login-access"
        );
        let album_request = request_paths(&requests, "/v2/albums/55/relationships/items")
            .into_iter()
            .next()
            .expect("album tracks request recorded");
        assert_eq!(
            album_request
                .headers
                .get("authorization")
                .expect("authorization header")
                .to_str()
                .unwrap(),
            "Bearer login-access"
        );

        handle.shutdown();
    }

    #[tokio::test]
    async fn login_expired_reports_error_and_can_restart() {
        let server = MockServer::start().await;
        device_auth_mock(1).mount(&server).await;
        Mock::given(method("POST"))
            .and(path("/oauth2/token"))
            .respond_with(sequence(vec![
                ResponseTemplate::new(400).set_body_json(json!({"error": "expired_token"})),
                token_ok("restart-access", "restart-refresh"),
            ]))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/sessions"))
            .respond_with(session_ok("sess-restart", 4242, "AR"))
            .mount(&server)
            .await;

        let ctx = egui::Context::default();
        let (handle, mut rx) =
            spawn_api_worker_with(Config::default(), mock_endpoints(&server), ctx);

        handle.start_login(1).expect("worker running");
        let events = complete_login(&mut rx).await;
        assert_eq!(events.code.as_ref().map(|(id, _, _)| *id), Some(1));
        assert!(
            events.updates.is_empty(),
            "expired login must not emit tokens"
        );
        assert_eq!(events.finished, (1, Err(EXPIRED_CODE.to_owned())));

        // Restarting with a new attempt id starts a fresh device flow.
        handle.start_login(2).expect("worker running");
        let events = complete_login(&mut rx).await;
        assert_eq!(
            events.code,
            Some((
                2,
                "ABCD-1234".to_owned(),
                "https://link.tidal.com/ABCD-1234".to_owned()
            ))
        );
        assert_eq!(events.finished, (2, Ok(())));
        assert_eq!(events.updates.len(), 1);
        assert_eq!(events.updates[0].0, 1);
        assert_eq!(events.updates[0].1, Some(2));
        assert_eq!(events.updates[0].2.access_token, "restart-access");

        let requests = recorded(&server).await;
        assert_eq!(
            request_paths(&requests, "/oauth2/device_authorization").len(),
            2
        );
        handle.shutdown();
    }

    #[tokio::test]
    async fn sign_out_clears_client_and_requests_fail_unauthorized() {
        let server = MockServer::start().await;
        device_auth_mock(1).mount(&server).await;
        Mock::given(method("POST"))
            .and(path("/oauth2/token"))
            .respond_with(token_ok("signout-access", "signout-refresh"))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/sessions"))
            .respond_with(session_ok("sess-signout", 4242, "AR"))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v2/userCollectionArtists/me"))
            .respond_with(ResponseTemplate::new(200).set_body_json(favorite_artists_json()))
            .mount(&server)
            .await;

        let ctx = egui::Context::default();
        let (handle, mut rx) =
            spawn_api_worker_with(Config::default(), mock_endpoints(&server), ctx);
        handle.start_login(1).expect("worker running");
        let events = complete_login(&mut rx).await;
        assert_eq!(events.finished, (1, Ok(())));

        handle.request(1, ApiRequest::FavoriteArtists);
        let (event, _) = wait_for(&mut rx, |event| {
            matches!(event, ApiEvent::Response { id: 1, .. })
        })
        .await;
        match event {
            ApiEvent::Response { result, .. } => {
                assert!(
                    matches!(result, Ok(ApiPayload::FavoriteArtists(_))),
                    "{result:?}"
                );
            }
            other => panic!("expected Response, got {other:?}"),
        }

        // SignOut emits no event and drops the client.
        handle.sign_out().expect("worker running");
        handle.request(2, ApiRequest::FavoriteArtists);
        let (event, skipped) = wait_for(&mut rx, |event| {
            matches!(event, ApiEvent::Response { id: 2, .. })
        })
        .await;
        assert!(
            skipped.is_empty(),
            "SignOut must not emit events: {skipped:?}"
        );
        match event {
            ApiEvent::Response {
                id,
                session_generation,
                result,
            } => {
                assert_eq!(id, 2);
                assert_eq!(
                    session_generation, 2,
                    "no-client response carries the empty slot's generation"
                );
                match result {
                    Err(ApiError::Unauthorized(message)) => {
                        assert_eq!(message, NOT_SIGNED_IN);
                    }
                    other => panic!("expected Unauthorized(\"not signed in\"), got {other:?}"),
                }
            }
            other => panic!("expected Response, got {other:?}"),
        }
        handle.shutdown();
    }

    #[tokio::test]
    async fn sign_out_during_inflight_refresh_drops_stale_token_updates() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/sessions"))
            .respond_with(session_ok("sess-verified", 7, "ES"))
            .mount(&server)
            .await;
        // Every resource call answers 401, forcing the client to refresh.
        Mock::given(method("GET"))
            .and(path("/v2/userCollectionArtists/me"))
            .respond_with(
                ResponseTemplate::new(401)
                    .set_body_json(json!({"errors": [{"detail": "expired"}]}))
                    .set_delay(Duration::from_millis(80)),
            )
            .mount(&server)
            .await;
        // Delayed token response: sign-out is processed while the refresh is
        // still in flight, so its TokenUpdate must never reach the UI.
        Mock::given(method("POST"))
            .and(path("/oauth2/token"))
            .respond_with(
                token_ok("refreshed-access", "refreshed-refresh")
                    .set_delay(Duration::from_millis(300)),
            )
            .mount(&server)
            .await;

        let mut cfg = Config::default();
        valid_cfg(&mut cfg);
        let ctx = egui::Context::default();
        let (handle, mut rx) = spawn_api_worker_with(cfg, mock_endpoints(&server), ctx);
        wait_for(&mut rx, |event| {
            matches!(
                event,
                ApiEvent::TokensUpdated { session_generation: 1, login_attempt: None, update }
                    if update.session_id.as_deref() == Some("sess-verified")
            )
        })
        .await;

        handle.request(21, ApiRequest::FavoriteArtists);
        handle.sign_out().expect("worker running");

        // The already-spawned request task finishes with its old client, but
        // no token update or expiry from that client may be emitted.
        let (event, skipped) = wait_for(&mut rx, |event| {
            matches!(event, ApiEvent::Response { id: 21, .. })
        })
        .await;
        assert!(
            !skipped.iter().any(|event| matches!(
                event,
                ApiEvent::TokensUpdated { .. } | ApiEvent::SessionExpired { .. }
            )),
            "signed-out client leaked events: {skipped:?}"
        );
        match event {
            ApiEvent::Response {
                session_generation,
                result,
                ..
            } => {
                assert_eq!(session_generation, 1);
                assert!(
                    matches!(result, Err(ApiError::Unauthorized(_))),
                    "expected Unauthorized, got {result:?}"
                );
            }
            other => panic!("expected Response, got {other:?}"),
        }
        let requests = recorded(&server).await;
        assert_eq!(
            request_paths(&requests, "/oauth2/token").len(),
            1,
            "the stale refresh must have run (and been filtered)"
        );
        handle.shutdown();
    }

    #[tokio::test]
    async fn startup_with_expired_access_token_refreshes_and_emits_tokens() {
        // --- Expired access token: refresh against the token endpoint. ---
        let expired_server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth2/token"))
            .respond_with(token_ok("fresh-access", "fresh-refresh"))
            .mount(&expired_server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/sessions"))
            .respond_with(session_ok("sess-fresh", 4242, "AR"))
            .mount(&expired_server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v2/userCollectionArtists/me"))
            .respond_with(ResponseTemplate::new(200).set_body_json(favorite_artists_json()))
            .mount(&expired_server)
            .await;

        let expired_cfg = Config {
            access_token: Some("stale-access".to_owned()),
            refresh_token: Some("stale-refresh".to_owned()),
            expires_at: Some("2020-01-01T00:00:00Z".to_owned()),
            session_id: Some("old-session".to_owned()),
            user_id: Some(1),
            country_code: "US".to_owned(),
            ..Config::default()
        };
        let ctx = egui::Context::default();
        let (handle, mut rx) =
            spawn_api_worker_with(expired_cfg, mock_endpoints(&expired_server), ctx.clone());

        let (event, skipped) = wait_for(&mut rx, |event| {
            matches!(
                event,
                ApiEvent::TokensUpdated { session_generation: 1, login_attempt: None, update }
                    if update.access_token == "fresh-access"
            )
        })
        .await;
        assert!(
            !skipped
                .iter()
                .any(|event| matches!(event, ApiEvent::SessionExpired { .. })),
            "refresh must not expire the session: {skipped:?}"
        );
        let ApiEvent::TokensUpdated { update, .. } = event else {
            unreachable!();
        };
        assert_eq!(update.refresh_token.as_deref(), Some("fresh-refresh"));
        assert_eq!(
            update.session_id.as_deref(),
            Some("old-session"),
            "grant publication happens before /sessions with cached metadata"
        );
        let expiry = chrono::DateTime::parse_from_rfc3339(&update.expires_at)
            .expect("expires_at must be RFC 3339");
        assert!(expiry.with_timezone(&Utc) > Utc::now());

        // /sessions success publishes the follow-up metadata update.
        let (metadata_event, skipped) = wait_for(&mut rx, |event| {
            matches!(
                event,
                ApiEvent::TokensUpdated { session_generation: 1, login_attempt: None, update }
                    if update.session_id.as_deref() == Some("sess-fresh")
            )
        })
        .await;
        assert!(
            !skipped
                .iter()
                .any(|event| matches!(event, ApiEvent::SessionExpired { .. })),
            "session metadata update must not expire the session: {skipped:?}"
        );
        let ApiEvent::TokensUpdated { update, .. } = metadata_event else {
            unreachable!();
        };
        assert_eq!(update.access_token, "fresh-access");
        assert_eq!(update.refresh_token.as_deref(), Some("fresh-refresh"));
        assert_eq!(update.session_id.as_deref(), Some("sess-fresh"));
        assert_eq!(update.user_id, Some(4242));
        assert_eq!(update.country_code.as_deref(), Some("AR"));

        // The refreshed client serves requests with the new token.
        handle.request(7, ApiRequest::FavoriteArtists);
        let (event, skipped) = wait_for(&mut rx, |event| {
            matches!(event, ApiEvent::Response { id: 7, .. })
        })
        .await;
        assert!(
            !skipped
                .iter()
                .any(|event| matches!(event, ApiEvent::SessionExpired { .. })),
            "unexpected session expiry: {skipped:?}"
        );
        match event {
            ApiEvent::Response {
                session_generation,
                result,
                ..
            } => {
                assert_eq!(session_generation, 1);
                match result {
                    Ok(ApiPayload::FavoriteArtists(favorites)) => {
                        assert_eq!(favorites.artists.len(), 1);
                        assert!(favorites.member_ids.contains(&favorites.artists[0].id));
                    }
                    other => panic!("expected FavoriteArtists payload, got {other:?}"),
                }
            }
            other => panic!("expected Response, got {other:?}"),
        }

        let requests = recorded(&expired_server).await;
        assert_eq!(
            request_paths(&requests, "/oauth2/token").len(),
            1,
            "expired startup token must be refreshed exactly once"
        );
        assert_eq!(
            request_paths(&requests, "/v1/sessions").len(),
            1,
            "refresh already fetched the session; no duplicate lookup"
        );
        let artist_request = request_paths(&requests, "/v2/userCollectionArtists/me")
            .into_iter()
            .next()
            .expect("favorite artists request recorded");
        assert_eq!(
            artist_request
                .headers
                .get("authorization")
                .expect("authorization header")
                .to_str()
                .unwrap(),
            "Bearer fresh-access"
        );
        handle.shutdown();

        // --- Unexpired access token: keep it and refresh the session. ---
        let valid_server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/sessions"))
            .respond_with(session_ok("sess-verified", 7, "ES"))
            .mount(&valid_server)
            .await;

        let valid_cfg = Config {
            access_token: Some("valid-access".to_owned()),
            refresh_token: Some("valid-refresh".to_owned()),
            expires_at: Some((Utc::now() + TimeDelta::hours(2)).to_rfc3339()),
            session_id: Some("stale-session".to_owned()),
            user_id: Some(1),
            country_code: "US".to_owned(),
            ..Config::default()
        };
        let (handle, mut rx) = spawn_api_worker_with(valid_cfg, mock_endpoints(&valid_server), ctx);

        let (event, skipped) = wait_for(&mut rx, |event| {
            matches!(
                event,
                ApiEvent::TokensUpdated { session_generation: 1, login_attempt: None, update }
                    if update.session_id.as_deref() == Some("sess-verified")
            )
        })
        .await;
        assert!(
            !skipped
                .iter()
                .any(|event| matches!(event, ApiEvent::SessionExpired { .. })),
            "unexpected session expiry: {skipped:?}"
        );
        let ApiEvent::TokensUpdated { update, .. } = event else {
            unreachable!();
        };
        assert_eq!(update.access_token, "valid-access");
        assert_eq!(update.refresh_token.as_deref(), Some("valid-refresh"));
        assert_eq!(update.user_id, Some(7));
        assert_eq!(update.country_code.as_deref(), Some("ES"));

        let requests = recorded(&valid_server).await;
        assert!(
            request_paths(&requests, "/oauth2/token").is_empty(),
            "valid access token must not hit the token endpoint"
        );
        assert_eq!(request_paths(&requests, "/v1/sessions").len(), 1);
        handle.shutdown();
    }

    #[tokio::test]
    async fn startup_refresh_rejected_emits_session_expired() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth2/token"))
            .respond_with(ResponseTemplate::new(401).set_body_json(json!({
                "error": "invalid_grant",
                "error_description": "refresh token revoked"
            })))
            .mount(&server)
            .await;

        let cfg = Config {
            access_token: Some("stale-access".to_owned()),
            refresh_token: Some("revoked-refresh".to_owned()),
            expires_at: Some("2020-01-01T00:00:00Z".to_owned()),
            session_id: Some("old-session".to_owned()),
            ..Config::default()
        };
        let ctx = egui::Context::default();
        let (handle, mut rx) = spawn_api_worker_with(cfg, mock_endpoints(&server), ctx);

        let (event, skipped) = wait_for(&mut rx, |event| {
            matches!(event, ApiEvent::SessionExpired { .. })
        })
        .await;
        assert!(skipped.is_empty(), "unexpected events: {skipped:?}");
        match event {
            ApiEvent::SessionExpired {
                session_generation,
                detail,
            } => {
                assert_eq!(session_generation, 1);
                assert!(detail.contains("invalid_grant"), "{detail}");
            }
            other => panic!("expected SessionExpired, got {other:?}"),
        }

        handle.request(3, ApiRequest::FavoriteTracks);
        let (event, _) = wait_for(&mut rx, |event| {
            matches!(event, ApiEvent::Response { id: 3, .. })
        })
        .await;
        match event {
            ApiEvent::Response { result, .. } => match result {
                Err(ApiError::Unauthorized(message)) => assert_eq!(message, NOT_SIGNED_IN),
                other => panic!("expected Unauthorized, got {other:?}"),
            },
            other => panic!("expected Response, got {other:?}"),
        }
        handle.shutdown();
    }

    #[tokio::test]
    async fn startup_transport_failure_keeps_client_without_signout() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth2/token"))
            .respond_with(ResponseTemplate::new(503).set_body_string("upstream down"))
            .mount(&server)
            .await;

        let cfg = Config {
            access_token: Some("stale-access".to_owned()),
            refresh_token: Some("stale-refresh".to_owned()),
            expires_at: Some("2020-01-01T00:00:00Z".to_owned()),
            ..Config::default()
        };
        let ctx = egui::Context::default();
        // Long retry backoff so the deterministic request path is exercised.
        let (handle, mut rx) = spawn_api_worker_with_options(
            cfg,
            mock_endpoints(&server),
            ctx,
            Duration::from_secs(5),
        );

        let (event, skipped) = wait_for(&mut rx, |event| {
            matches!(event, ApiEvent::Connectivity { .. })
        })
        .await;
        assert!(skipped.is_empty(), "unexpected events: {skipped:?}");
        assert!(matches!(
            event,
            ApiEvent::Connectivity {
                session_generation: 1,
                offline: true
            }
        ));

        handle.request(5, ApiRequest::FavoriteTracks);
        let (event, skipped) = wait_for(&mut rx, |event| {
            matches!(event, ApiEvent::Response { id: 5, .. })
        })
        .await;
        assert!(
            !skipped
                .iter()
                .any(|event| matches!(event, ApiEvent::SessionExpired { .. })),
            "transport failure must never sign out: {skipped:?}"
        );
        match event {
            ApiEvent::Response {
                session_generation,
                result,
                ..
            } => {
                assert_eq!(session_generation, 1);
                assert!(
                    matches!(result, Err(ApiError::Transport(_))),
                    "kept client must surface a transport error, got {result:?}"
                );
            }
            other => panic!("expected Response, got {other:?}"),
        }
        handle.shutdown();
    }

    #[tokio::test]
    async fn startup_offline_retry_http_408_is_transient_and_keeps_credentials() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth2/token"))
            .respond_with(sequence(vec![
                ResponseTemplate::new(503).set_body_string("offline"),
                ResponseTemplate::new(408).set_body_string("request timeout"),
                token_ok("recovered-after-timeout", "refresh-timeout"),
            ]))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/sessions"))
            .respond_with(session_ok("sess-timeout", 4242, "AR"))
            .mount(&server)
            .await;

        let cfg = Config {
            access_token: Some("stale-access".to_owned()),
            refresh_token: Some("stale-refresh".to_owned()),
            expires_at: Some("2020-01-01T00:00:00Z".to_owned()),
            ..Config::default()
        };
        let ctx = egui::Context::default();
        let (handle, mut rx) = spawn_api_worker_with_options(
            cfg,
            mock_endpoints(&server),
            ctx,
            Duration::from_millis(20),
        );

        wait_for(&mut rx, |event| {
            matches!(
                event,
                ApiEvent::Connectivity {
                    session_generation: 1,
                    offline: true
                }
            )
        })
        .await;

        let mut saw_tokens = false;
        let mut saw_online = false;
        while !(saw_tokens && saw_online) {
            match next_event(&mut rx).await {
                ApiEvent::TokensUpdated {
                    session_generation: 1,
                    login_attempt: None,
                    update,
                } if update.access_token == "recovered-after-timeout" => saw_tokens = true,
                ApiEvent::Connectivity {
                    session_generation: 1,
                    offline: false,
                } => saw_online = true,
                ApiEvent::SessionExpired { .. } => {
                    panic!("HTTP 408 during retry must not expire the session")
                }
                other => panic!("unexpected event: {other:?}"),
            }
        }
        let requests = recorded(&server).await;
        assert_eq!(
            request_paths(&requests, "/oauth2/token").len(),
            3,
            "503 then 408 then 200 must be three token attempts"
        );
        handle.shutdown();
    }

    #[test]
    fn shutdown_command_acknowledges_after_worker_stops() {
        let ctx = egui::Context::default();
        let (handle, _rx) = spawn_api_worker(Config::default(), ctx);
        assert!(
            handle.shutdown_and_wait(Duration::from_secs(3)),
            "worker must acknowledge graceful shutdown once its runtime stops"
        );
    }

    #[tokio::test]
    async fn shutdown_after_grant_publication_delivers_tokens_before_ack() {
        let (arrived_tx, arrived_rx) = std::sync::mpsc::channel();
        let gate = Gate::new();
        let handler_gate = gate.clone();
        let server = GatedServer::start(vec![gate.clone()], move |request| {
            if request.path.ends_with("/oauth2/token") {
                return (
                    200,
                    token_json("renewed-access", "renewed-refresh").to_string(),
                );
            }
            if request.path.ends_with("/v1/sessions") {
                let _ = arrived_tx.send(());
                handler_gate.wait();
                return (
                    200,
                    json!({"sessionId": "sess-after", "userId": 42, "countryCode": "AR"})
                        .to_string(),
                );
            }
            (404, "{}".to_owned())
        });
        let endpoints = Endpoints {
            auth: format!("{}/oauth2", server.base()),
            v1: format!("{}/v1", server.base()),
            v2: format!("{}/v2", server.base()),
        };
        let cfg = Config {
            access_token: Some("expired-access".to_owned()),
            refresh_token: Some("old-refresh".to_owned()),
            expires_at: Some("2020-01-01T00:00:00Z".to_owned()),
            session_id: Some("old-session".to_owned()),
            ..Config::default()
        };
        let ctx = egui::Context::default();
        let (handle, mut rx) = spawn_api_worker_with(cfg, endpoints, ctx);
        // The lookup request being observed means the grant already committed
        // and published its TokenUpdate into the client→worker token channel.
        tokio::task::spawn_blocking(move || {
            arrived_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("pending session lookup arrived")
        })
        .await
        .unwrap();

        let acked = handle.shutdown_and_wait(Duration::from_secs(3));
        gate.release();
        assert!(acked, "worker must acknowledge shutdown within the timeout");

        let mut updates = Vec::new();
        while let Ok(event) = rx.try_recv() {
            if let ApiEvent::TokensUpdated {
                session_generation: 1,
                login_attempt: None,
                update,
            } = event
            {
                updates.push(update);
            }
        }
        assert!(
            updates.iter().any(|update| {
                update.access_token == "renewed-access"
                    && update.refresh_token.as_deref() == Some("renewed-refresh")
            }),
            "the renewal published right before shutdown must reach the App before the ack: {updates:?}"
        );
    }

    #[tokio::test]
    async fn shutdown_while_grant_uncommitted_acks_bounded_without_tokens() {
        let (arrived_tx, arrived_rx) = std::sync::mpsc::channel();
        let gate = Gate::new();
        let handler_gate = gate.clone();
        let server = GatedServer::start(vec![gate.clone()], move |request| {
            if request.path.ends_with("/oauth2/token") {
                let _ = arrived_tx.send(());
                handler_gate.wait();
                return (200, token_json("late-access", "late-refresh").to_string());
            }
            if request.path.ends_with("/v1/sessions") {
                return (503, "down".to_owned());
            }
            (404, "{}".to_owned())
        });
        let endpoints = Endpoints {
            auth: format!("{}/oauth2", server.base()),
            v1: format!("{}/v1", server.base()),
            v2: format!("{}/v2", server.base()),
        };
        let cfg = Config {
            access_token: Some("expired-access".to_owned()),
            refresh_token: Some("old-refresh".to_owned()),
            expires_at: Some("2020-01-01T00:00:00Z".to_owned()),
            ..Config::default()
        };
        let ctx = egui::Context::default();
        let (handle, mut rx) = spawn_api_worker_with(cfg, endpoints, ctx);
        tokio::task::spawn_blocking(move || {
            arrived_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("uncommitted grant request arrived")
        })
        .await
        .unwrap();

        // Shutdown must not wait for the blocked (uncommitted) grant.
        let started = Instant::now();
        let acked = handle.shutdown_and_wait(Duration::from_secs(3));
        let elapsed = started.elapsed();
        gate.release();
        assert!(
            acked,
            "shutdown must acknowledge even with a grant in flight"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "shutdown must be bounded and not wait for the uncommitted grant: {elapsed:?}"
        );
        assert!(
            rx.try_recv().is_err(),
            "an uncommitted grant must not publish tokens or expiry during shutdown"
        );
    }

    #[tokio::test]
    async fn startup_grant_rejection_redacts_echoed_credentials_in_session_expired() {
        let server = MockServer::start().await;
        let refresh_token = "refresh-echo-worker-secret";
        let client_secret = "client-echo-worker-secret";
        Mock::given(method("POST"))
            .and(path("/oauth2/token"))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({
                "error": "invalid_grant",
                "error_description": format!("echoed {refresh_token} and {client_secret}")
            })))
            .mount(&server)
            .await;
        let cfg = Config {
            access_token: Some("stale-access".to_owned()),
            refresh_token: Some(refresh_token.to_owned()),
            expires_at: Some("2020-01-01T00:00:00Z".to_owned()),
            client_secret: Some(client_secret.to_owned()),
            ..Config::default()
        };
        let ctx = egui::Context::default();
        let (handle, mut rx) = spawn_api_worker_with_options(
            cfg,
            mock_endpoints(&server),
            ctx,
            Duration::from_millis(25),
        );
        let (event, _) = wait_for(&mut rx, |event| {
            matches!(event, ApiEvent::SessionExpired { .. })
        })
        .await;
        match event {
            ApiEvent::SessionExpired { detail, .. } => {
                assert!(detail.contains("invalid_grant"), "{detail}");
                assert!(
                    !detail.contains(refresh_token),
                    "leaked refresh token: {detail}"
                );
                assert!(
                    !detail.contains(client_secret),
                    "leaked client secret: {detail}"
                );
            }
            other => panic!("expected SessionExpired, got {other:?}"),
        }
        handle.shutdown();
    }

    #[tokio::test]
    async fn token_forwarder_flush_drains_queued_updates_before_generation_change() {
        let state = Arc::new(Mutex::new(WorkerState {
            cfg: Config::default(),
            client: None,
            session_generation: 7,
            active_login: None,
            clock: system_clock(),
            retry_gate: None,
        }));
        let (token_tx, token_rx) = unbounded_channel::<TokenUpdate>();
        let (event_tx, mut event_rx) = unbounded_channel::<ApiEvent>();
        let ctx = egui::Context::default();
        let forwarder = spawn_token_forwarder(&state, 7, token_rx, &event_tx, &ctx);
        let update = |access: &str| TokenUpdate {
            access_token: access.to_owned(),
            refresh_token: Some("refresh".to_owned()),
            expires_at: "2035-01-01T00:00:00Z".to_owned(),
            session_id: None,
            user_id: None,
            country_code: None,
        };

        // Queue renewals before the forwarder gets a chance to run, then ask
        // for the same flush worker Shutdown performs before invalidating.
        token_tx.send(update("queued-1")).unwrap();
        token_tx.send(update("queued-2")).unwrap();
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        forwarder
            .flush_tx
            .send(ForwarderCmd::Flush(done_tx))
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), done_rx)
            .await
            .expect("forwarder must acknowledge flush")
            .unwrap();

        let mut seen = Vec::new();
        while let Ok(event) = event_rx.try_recv() {
            match event {
                ApiEvent::TokensUpdated {
                    session_generation: 7,
                    login_attempt: None,
                    update,
                } => seen.push(update.access_token),
                other => panic!("unexpected event: {other:?}"),
            }
        }
        assert_eq!(seen, vec!["queued-1".to_owned(), "queued-2".to_owned()]);

        // Updates from a replaced/signed-out generation are discarded.
        lock_state(&state).session_generation = 8;
        token_tx.send(update("stale-generation")).unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            event_rx.try_recv().is_err(),
            "stale generation updates must not reach the App"
        );
        forwarder.task.abort();
    }

    #[tokio::test]
    async fn startup_grant_success_lookup_failure_retries_lookup_without_regrant() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth2/token"))
            .respond_with(token_ok("fresh-access", "fresh-refresh"))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/sessions"))
            .respond_with(sequence(vec![
                ResponseTemplate::new(503).set_body_string("lookup down"),
                session_ok("sess-recovered", 4242, "AR"),
            ]))
            .mount(&server)
            .await;

        let cfg = Config {
            access_token: Some("stale-access".to_owned()),
            refresh_token: Some("stale-refresh".to_owned()),
            expires_at: Some("2020-01-01T00:00:00Z".to_owned()),
            session_id: Some("old-session".to_owned()),
            user_id: Some(1),
            country_code: "US".to_owned(),
            ..Config::default()
        };
        let ctx = egui::Context::default();
        let (handle, mut rx) = spawn_api_worker_with_options(
            cfg,
            mock_endpoints(&server),
            ctx,
            Duration::from_millis(25),
        );

        let mut offline_events = Vec::new();
        let mut token_updates = Vec::new();
        let mut saw_online = false;
        let mut saw_recovered = false;
        while !(saw_online && saw_recovered) {
            match next_event(&mut rx).await {
                ApiEvent::Connectivity {
                    session_generation: 1,
                    offline,
                } => {
                    offline_events.push(offline);
                    if !offline {
                        saw_online = true;
                    }
                }
                ApiEvent::TokensUpdated {
                    session_generation: 1,
                    login_attempt: None,
                    update,
                } => {
                    if update.access_token == "fresh-access"
                        && update.session_id.as_deref() == Some("sess-recovered")
                    {
                        saw_recovered = true;
                    }
                    token_updates.push(update);
                }
                ApiEvent::SessionExpired { .. } => {
                    panic!("lookup transport failure must not expire the session")
                }
                other => panic!("unexpected event: {other:?}"),
            }
        }
        assert_eq!(
            offline_events,
            vec![true, false],
            "lookup failure keeps offline until the lookup recovers"
        );
        assert!(
            saw_recovered,
            "recovered session metadata must be published: {token_updates:?}"
        );

        let requests = recorded(&server).await;
        assert_eq!(
            request_paths(&requests, "/oauth2/token").len(),
            1,
            "the successful grant must not be repeated while retrying the lookup"
        );
        assert_eq!(request_paths(&requests, "/v1/sessions").len(), 2);
        handle.shutdown();
    }

    #[tokio::test]
    async fn startup_lookup_retry_grant_rejection_expires_session() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/sessions"))
            .respond_with(ResponseTemplate::new(503).set_body_string("down"))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/oauth2/token"))
            .respond_with(
                ResponseTemplate::new(400).set_body_json(json!({"error": "invalid_grant"})),
            )
            .mount(&server)
            .await;

        // Controlled clock: the cached token is fresh for the first lookup
        // regardless of worker startup timing; the first retry is additionally
        // gated until this test advances the clock past the refresh margin, so
        // the retry deterministically performs the rejected grant.
        let clock_now = Arc::new(StdMutex::new(Utc::now()));
        let mut cfg = Config::default();
        valid_cfg(&mut cfg);
        cfg.expires_at = Some((*clock_now.lock().unwrap() + TimeDelta::hours(2)).to_rfc3339());
        let clock_value = clock_now.clone();
        let clock: ClockFn = Arc::new(move || {
            *clock_value
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
        });
        let retry_gate = Arc::new(tokio::sync::Semaphore::new(0));
        let ctx = egui::Context::default();
        let (handle, mut rx) = spawn_api_worker_with_options_clock_gate(
            cfg,
            mock_endpoints(&server),
            ctx,
            Duration::from_millis(20),
            clock,
            Some(retry_gate.clone()),
        );

        wait_for(&mut rx, |event| {
            matches!(
                event,
                ApiEvent::Connectivity {
                    session_generation: 1,
                    offline: true
                }
            )
        })
        .await;
        assert_eq!(
            request_paths(&recorded(&server).await, "/oauth2/token").len(),
            0,
            "the fresh cached token must only run the lookup, no grant yet"
        );
        // Even after the retry backoff elapsed, the gate keeps the retry from
        // running until the test has advanced the clock.
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(
            request_paths(&recorded(&server).await, "/v1/sessions").len(),
            1,
            "first retry must wait for the test gate"
        );
        assert_eq!(
            request_paths(&recorded(&server).await, "/oauth2/token").len(),
            0,
            "no grant may happen before the clock is advanced"
        );

        // Advance token time, then release the gated first retry: it uses an
        // in-margin token and performs the rejected grant.
        *clock_now.lock().unwrap() = Utc::now() + TimeDelta::hours(3);
        retry_gate.add_permits(1);
        let (event, skipped) = wait_for(&mut rx, |event| {
            matches!(event, ApiEvent::SessionExpired { .. })
        })
        .await;
        assert!(skipped.is_empty(), "unexpected events: {skipped:?}");
        match event {
            ApiEvent::SessionExpired {
                session_generation,
                detail,
            } => {
                assert_eq!(session_generation, 1);
                assert!(detail.contains("invalid_grant"), "{detail}");
            }
            other => panic!("expected SessionExpired, got {other:?}"),
        }
        let requests = recorded(&server).await;
        assert_eq!(request_paths(&requests, "/v1/sessions").len(), 1);
        assert_eq!(request_paths(&requests, "/oauth2/token").len(), 1);
        handle.shutdown();
    }

    #[tokio::test]
    async fn startup_offline_emits_connectivity_and_retries_until_online() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth2/token"))
            .respond_with(sequence(vec![
                ResponseTemplate::new(503).set_body_string("offline"),
                token_ok("recovered-access", "recovered-refresh"),
            ]))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/sessions"))
            .respond_with(session_ok("sess-recovered", 4242, "AR"))
            .mount(&server)
            .await;

        let cfg = Config {
            access_token: Some("stale-access".to_owned()),
            refresh_token: Some("stale-refresh".to_owned()),
            expires_at: Some("2020-01-01T00:00:00Z".to_owned()),
            ..Config::default()
        };
        let ctx = egui::Context::default();
        let (handle, mut rx) = spawn_api_worker_with_options(
            cfg,
            mock_endpoints(&server),
            ctx,
            Duration::from_millis(25),
        );

        let (event, _) = wait_for(&mut rx, |event| {
            matches!(
                event,
                ApiEvent::Connectivity {
                    session_generation: 1,
                    offline: true
                }
            )
        })
        .await;
        let _ = event;

        let mut saw_tokens = false;
        let mut saw_online = false;
        while !(saw_tokens && saw_online) {
            match next_event(&mut rx).await {
                ApiEvent::TokensUpdated {
                    session_generation: 1,
                    login_attempt: None,
                    update,
                } if update.access_token == "recovered-access" => {
                    // The grant commit publishes the credentials with cached
                    // metadata first; /sessions success follows with metadata.
                    if update.session_id.as_deref() == Some("sess-recovered") {
                        saw_tokens = true;
                    }
                }
                ApiEvent::Connectivity {
                    session_generation: 1,
                    offline: false,
                } => {
                    assert!(
                        saw_tokens,
                        "online transition must follow the recovered metadata update"
                    );
                    saw_online = true;
                }
                other => panic!("unexpected event while retrying: {other:?}"),
            }
        }

        let requests = recorded(&server).await;
        assert_eq!(request_paths(&requests, "/oauth2/token").len(), 2);
        assert_eq!(request_paths(&requests, "/v1/sessions").len(), 1);
        handle.shutdown();
    }

    #[tokio::test]
    async fn startup_offline_retry_rejection_emits_session_expired() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth2/token"))
            .respond_with(sequence(vec![
                ResponseTemplate::new(503).set_body_string("offline"),
                ResponseTemplate::new(401).set_body_json(json!({
                    "error": "invalid_grant",
                    "error_description": "refresh token revoked"
                })),
            ]))
            .mount(&server)
            .await;

        let cfg = Config {
            access_token: Some("stale-access".to_owned()),
            refresh_token: Some("stale-refresh".to_owned()),
            expires_at: Some("2020-01-01T00:00:00Z".to_owned()),
            ..Config::default()
        };
        let ctx = egui::Context::default();
        let (handle, mut rx) = spawn_api_worker_with_options(
            cfg,
            mock_endpoints(&server),
            ctx,
            Duration::from_millis(25),
        );

        wait_for(&mut rx, |event| {
            matches!(
                event,
                ApiEvent::Connectivity {
                    session_generation: 1,
                    offline: true
                }
            )
        })
        .await;
        let (event, skipped) = wait_for(&mut rx, |event| {
            matches!(event, ApiEvent::SessionExpired { .. })
        })
        .await;
        assert!(
            !skipped.iter().any(|event| matches!(
                event,
                ApiEvent::TokensUpdated { .. } | ApiEvent::Connectivity { .. }
            )),
            "unexpected events: {skipped:?}"
        );
        match event {
            ApiEvent::SessionExpired {
                session_generation,
                detail,
            } => {
                assert_eq!(session_generation, 1);
                assert!(detail.contains("invalid_grant"), "{detail}");
            }
            other => panic!("expected SessionExpired, got {other:?}"),
        }

        handle.request(8, ApiRequest::FavoriteTracks);
        let (event, _) = wait_for(&mut rx, |event| {
            matches!(event, ApiEvent::Response { id: 8, .. })
        })
        .await;
        match event {
            ApiEvent::Response { result, .. } => match result {
                Err(ApiError::Unauthorized(message)) => assert_eq!(message, NOT_SIGNED_IN),
                other => panic!("expected Unauthorized, got {other:?}"),
            },
            other => panic!("expected Response, got {other:?}"),
        }
        let requests = recorded(&server).await;
        assert_eq!(request_paths(&requests, "/oauth2/token").len(), 2);
        handle.shutdown();
    }

    #[tokio::test]
    async fn startup_expiry_does_not_cancel_active_login() {
        let sessions = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/sessions"))
            .respond_with(session_ok("sess-login", 4242, "AR"))
            .mount(&sessions)
            .await;

        // Deterministic gates: startup refresh is rejected only after LoginCode
        // is observed, and the device token poll is answered only after
        // SessionExpired is observed.
        let release_refresh = Gate::new();
        let release_device_token = Gate::new();
        let refresh_gate = release_refresh.clone();
        let device_gate = release_device_token.clone();
        let auth = GatedServer::start(
            vec![release_refresh.clone(), release_device_token.clone()],
            move |request| {
                if request.path.ends_with("/oauth2/device_authorization") {
                    return (200, device_auth_json(1, 300).to_string());
                }
                if request.path.ends_with("/oauth2/token") {
                    if request.body.contains("grant_type=refresh_token") {
                        refresh_gate.wait();
                        return (401, json!({"error": "invalid_grant"}).to_string());
                    }
                    if request.body.contains("device_code=") {
                        device_gate.wait();
                        return (200, token_json("login-access", "login-refresh").to_string());
                    }
                }
                (404, "{}".to_owned())
            },
        );
        let endpoints = Endpoints {
            auth: format!("{}/oauth2", auth.base()),
            v1: format!("{}/v1", sessions.uri()),
            v2: format!("{}/v2", sessions.uri()),
        };

        let cfg = Config {
            refresh_token: Some("old-refresh".to_owned()),
            ..Config::default()
        };
        let ctx = egui::Context::default();
        let (handle, mut rx) =
            spawn_api_worker_with_options(cfg, endpoints, ctx, Duration::from_secs(5));
        handle.start_login(1).expect("worker running");

        // 1. LoginCode arrives while the startup refresh is still blocked.
        let (_, skipped) = wait_for(&mut rx, |event| {
            matches!(event, ApiEvent::LoginCode { attempt_id: 1, .. })
        })
        .await;
        assert!(
            skipped.is_empty(),
            "startup rejection released before LoginCode: {skipped:?}"
        );

        // 2. Release the startup rejection and wait for its SessionExpired.
        release_refresh.release();
        let (event, skipped) = wait_for(&mut rx, |event| {
            matches!(event, ApiEvent::SessionExpired { .. })
        })
        .await;
        assert!(
            skipped.is_empty(),
            "login finished before startup expiry: {skipped:?}"
        );
        match event {
            ApiEvent::SessionExpired {
                session_generation,
                detail,
            } => {
                assert_eq!(session_generation, 1);
                assert!(detail.contains("invalid_grant"), "{detail}");
            }
            _ => unreachable!(),
        }

        // 3. Only now allow the device token poll to be answered.
        release_device_token.release();

        let mut saw_login_tokens = false;
        let finished = loop {
            match next_event(&mut rx).await {
                ApiEvent::TokensUpdated {
                    session_generation,
                    login_attempt,
                    update,
                } => {
                    assert_eq!(login_attempt, Some(1));
                    assert!(
                        session_generation > 1,
                        "login installed a new session generation"
                    );
                    assert_eq!(update.access_token, "login-access");
                    saw_login_tokens = true;
                }
                ApiEvent::LoginFinished { attempt_id, result } => {
                    assert_eq!(attempt_id, 1);
                    break result;
                }
                other => panic!("unexpected event: {other:?}"),
            }
        };
        assert_eq!(finished, Ok(()));
        assert!(saw_login_tokens);
        handle.shutdown();
    }

    #[tokio::test]
    async fn request_session_rejection_emits_session_expired_once() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/sessions"))
            .respond_with(session_ok("sess-verified", 7, "ES"))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v2/userCollectionArtists/me"))
            .respond_with(ResponseTemplate::new(401).set_body_json(json!({
                "errors": [{"detail": "Session does not exist"}]
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/oauth2/token"))
            .respond_with(
                ResponseTemplate::new(400).set_body_json(json!({"error": "invalid_grant"})),
            )
            .mount(&server)
            .await;

        let mut cfg = Config::default();
        valid_cfg(&mut cfg);
        let ctx = egui::Context::default();
        let (handle, mut rx) = spawn_api_worker_with(cfg, mock_endpoints(&server), ctx);

        wait_for(&mut rx, |event| {
            matches!(
                event,
                ApiEvent::TokensUpdated { session_generation: 1, login_attempt: None, update }
                    if update.session_id.as_deref() == Some("sess-verified")
            )
        })
        .await;

        handle.request(11, ApiRequest::FavoriteArtists);
        let (event, skipped) = wait_for(&mut rx, |event| {
            matches!(event, ApiEvent::Response { id: 11, .. })
        })
        .await;
        assert!(skipped.is_empty(), "unexpected events: {skipped:?}");
        match event {
            ApiEvent::Response {
                session_generation,
                result,
                ..
            } => {
                assert_eq!(session_generation, 1);
                match result {
                    Err(ApiError::Unauthorized(message)) => {
                        assert!(message.contains("invalid_grant"), "{message}");
                    }
                    other => panic!("expected Unauthorized, got {other:?}"),
                }
            }
            other => panic!("expected Response, got {other:?}"),
        }

        // A real authorization rejection emits SessionExpired and drops the client.
        match next_event(&mut rx).await {
            ApiEvent::SessionExpired {
                session_generation,
                detail,
            } => {
                assert_eq!(session_generation, 1);
                assert!(detail.contains("invalid_grant"), "{detail}");
            }
            other => panic!("expected SessionExpired, got {other:?}"),
        }

        handle.request(12, ApiRequest::FavoriteArtists);
        let (event, skipped) = wait_for(&mut rx, |event| {
            matches!(event, ApiEvent::Response { id: 12, .. })
        })
        .await;
        assert!(
            !skipped
                .iter()
                .any(|event| matches!(event, ApiEvent::SessionExpired { .. })),
            "a dropped client must not emit a second SessionExpired: {skipped:?}"
        );
        match event {
            ApiEvent::Response { result, .. } => match result {
                Err(ApiError::Unauthorized(message)) => assert_eq!(message, NOT_SIGNED_IN),
                other => panic!("expected Unauthorized, got {other:?}"),
            },
            other => panic!("expected Response, got {other:?}"),
        }
        handle.shutdown();
    }

    #[tokio::test]
    async fn delayed_expiry_from_replaced_session_does_not_clear_new_login() {
        let server = MockServer::start().await;
        device_auth_mock(1).mount(&server).await;
        // Device-flow token poll succeeds; refresh-token grant (old session A)
        // is rejected with invalid_grant.
        Mock::given(method("POST"))
            .and(path("/oauth2/token"))
            .and(body_string_contains("grant_type=refresh_token"))
            .respond_with(
                ResponseTemplate::new(400).set_body_json(json!({"error": "invalid_grant"})),
            )
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/oauth2/token"))
            .and(body_string_contains("device_code="))
            .respond_with(token_ok("login-access", "login-refresh"))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/sessions"))
            .respond_with(session_ok("sess-login", 4242, "AR"))
            .mount(&server)
            .await;

        // Gate the old session's v2 401 until the new login has committed.
        let release_old_request = Gate::new();
        let old_request_gate = release_old_request.clone();
        let v2 = GatedServer::start(vec![old_request_gate.clone()], move |request| {
            if request.path.ends_with("/v2/userCollectionArtists/me") {
                old_request_gate.wait();
                return (
                    401,
                    json!({"errors": [{"detail": "Session does not exist"}]}).to_string(),
                );
            }
            if request.path.ends_with("/v2/albums/77/relationships/items") {
                return (200, album_tracks_json().to_string());
            }
            (404, "{}".to_owned())
        });
        let endpoints = Endpoints {
            auth: format!("{}/oauth2", server.uri()),
            v1: format!("{}/v1", server.uri()),
            v2: format!("{}/v2", v2.base()),
        };

        let mut cfg = Config::default();
        valid_cfg(&mut cfg);
        let ctx = egui::Context::default();
        let (handle, mut rx) =
            spawn_api_worker_with_options(cfg, endpoints, ctx, Duration::from_secs(5));
        wait_for(&mut rx, |event| {
            matches!(
                event,
                ApiEvent::TokensUpdated { session_generation: 1, login_attempt: None, update }
                    if update.session_id.as_deref() == Some("sess-login")
            )
        })
        .await;

        // The old request blocks inside the v2 gate; it cannot finish before
        // the replacement login commits.
        handle.request(21, ApiRequest::FavoriteArtists);
        handle.start_login(1).expect("worker running");
        wait_for(&mut rx, |event| {
            matches!(event, ApiEvent::LoginCode { attempt_id: 1, .. })
        })
        .await;
        let (tokens_event, skipped) = wait_for(&mut rx, |event| {
            matches!(
                event,
                ApiEvent::TokensUpdated {
                    session_generation: 2,
                    login_attempt: Some(1),
                    ..
                }
            )
        })
        .await;
        assert!(
            !skipped.iter().any(|event| matches!(
                event,
                ApiEvent::SessionExpired { .. } | ApiEvent::Response { id: 21, .. }
            )),
            "old session request must still be gated: {skipped:?}"
        );
        let _ = tokens_event;
        match next_event(&mut rx).await {
            ApiEvent::LoginFinished {
                attempt_id: 1,
                result,
            } => assert_eq!(result, Ok(())),
            other => panic!("expected LoginFinished(Ok), got {other:?}"),
        }

        // Release the old request's 401 only after the new login committed.
        release_old_request.release();
        let (event, skipped) = wait_for(&mut rx, |event| {
            matches!(event, ApiEvent::Response { id: 21, .. })
        })
        .await;
        assert!(
            !skipped
                .iter()
                .any(|event| matches!(event, ApiEvent::SessionExpired { .. })),
            "stale request emitted SessionExpired: {skipped:?}"
        );
        match event {
            ApiEvent::Response {
                session_generation,
                result,
                ..
            } => {
                assert_eq!(session_generation, 1);
                assert!(
                    matches!(result, Err(ApiError::Unauthorized(_))),
                    "expected Unauthorized, got {result:?}"
                );
            }
            other => panic!("expected Response, got {other:?}"),
        }
        // No delayed SessionExpired may follow the response either.
        let outcome = tokio::time::timeout(Duration::from_millis(250), rx.recv()).await;
        assert!(
            outcome.is_err(),
            "delayed expiry from the replaced session leaked: {outcome:?}"
        );

        // The replacement session's client still serves requests.
        handle.request(22, ApiRequest::AlbumTracks { id: 77 });
        let (event, skipped) = wait_for(&mut rx, |event| {
            matches!(event, ApiEvent::Response { id: 22, .. })
        })
        .await;
        assert!(
            skipped.is_empty(),
            "unexpected events after stale rejection: {skipped:?}"
        );
        match event {
            ApiEvent::Response {
                session_generation,
                result,
                ..
            } => {
                assert_eq!(session_generation, 2);
                assert!(matches!(result, Ok(ApiPayload::Tracks(_))), "{result:?}");
            }
            other => panic!("expected Response, got {other:?}"),
        }
        handle.shutdown();
    }

    #[tokio::test]
    async fn cancel_login_aborts_polling_and_emits_terminal_cancelled() {
        let server = MockServer::start().await;
        device_auth_mock(1).mount(&server).await;
        Mock::given(method("POST"))
            .and(path("/oauth2/token"))
            .respond_with(token_ok("cancelled-access", "cancelled-refresh"))
            .mount(&server)
            .await;

        let ctx = egui::Context::default();
        let (handle, mut rx) =
            spawn_api_worker_with(Config::default(), mock_endpoints(&server), ctx);
        handle.start_login(1).expect("worker running");
        wait_for(&mut rx, |event| {
            matches!(event, ApiEvent::LoginCode { attempt_id: 1, .. })
        })
        .await;
        let started = Instant::now();
        handle.cancel_login(1).expect("worker running");

        match next_event(&mut rx).await {
            ApiEvent::LoginFinished { attempt_id, result } => {
                assert_eq!(attempt_id, 1);
                assert_eq!(result, Err(LOGIN_CANCELLED_CODE.to_owned()));
            }
            other => panic!("expected terminal LoginFinished(Err(cancelled)), got {other:?}"),
        }
        assert!(
            started.elapsed() < Duration::from_millis(800),
            "cancel must resolve promptly, took {:?}",
            started.elapsed()
        );

        // The poll would have succeeded after 1 s if the task was not aborted.
        let outcome = tokio::time::timeout(Duration::from_millis(1300), rx.recv()).await;
        assert!(
            outcome.is_err(),
            "cancelled login must not emit more events, got {outcome:?}"
        );
        let requests = recorded(&server).await;
        assert!(
            request_paths(&requests, "/oauth2/token").is_empty(),
            "cancelled login must not poll the token endpoint"
        );
        handle.shutdown();
    }

    #[tokio::test]
    async fn cancel_after_login_commit_is_noop_and_success_stands() {
        let server = MockServer::start().await;
        device_auth_mock(1).mount(&server).await;
        Mock::given(method("POST"))
            .and(path("/oauth2/token"))
            .respond_with(token_ok("commit-access", "commit-refresh"))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/sessions"))
            .respond_with(session_ok("sess-commit", 4242, "AR"))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v2/userCollectionArtists/me"))
            .respond_with(ResponseTemplate::new(200).set_body_json(favorite_artists_json()))
            .mount(&server)
            .await;

        let ctx = egui::Context::default();
        let (handle, mut rx) =
            spawn_api_worker_with(Config::default(), mock_endpoints(&server), ctx);
        handle.start_login(1).expect("worker running");
        wait_for(&mut rx, |event| {
            matches!(event, ApiEvent::LoginCode { attempt_id: 1, .. })
        })
        .await;
        // The commit succeeded (tokens queued) before cancel is processed.
        wait_for(&mut rx, |event| {
            matches!(
                event,
                ApiEvent::TokensUpdated {
                    session_generation: 1,
                    login_attempt: Some(1),
                    ..
                }
            )
        })
        .await;
        handle.cancel_login(1).expect("worker running");

        match next_event(&mut rx).await {
            ApiEvent::LoginFinished { attempt_id, result } => {
                assert_eq!(attempt_id, 1);
                assert_eq!(result, Ok(()));
            }
            other => panic!("expected LoginFinished(Ok), got {other:?}"),
        }
        handle.request(3, ApiRequest::FavoriteArtists);
        let (event, skipped) = wait_for(&mut rx, |event| {
            matches!(event, ApiEvent::Response { id: 3, .. })
        })
        .await;
        assert!(
            skipped.is_empty(),
            "cancel after commit must be a no-op: {skipped:?}"
        );
        match event {
            ApiEvent::Response { result, .. } => {
                assert!(
                    matches!(result, Ok(ApiPayload::FavoriteArtists(_))),
                    "{result:?}"
                );
            }
            other => panic!("expected Response, got {other:?}"),
        }
        handle.shutdown();
    }

    #[tokio::test]
    async fn login_slow_down_waits_increased_interval_before_next_poll() {
        let server = MockServer::start().await;
        device_auth_mock(1).mount(&server).await;
        let call_times = Arc::new(StdMutex::new(Vec::<Instant>::new()));
        Mock::given(method("POST"))
            .and(path("/oauth2/token"))
            .respond_with(sequence_with_times(
                vec![
                    ResponseTemplate::new(400).set_body_json(json!({"error": "slow_down"})),
                    token_ok("slow-access", "slow-refresh"),
                ],
                Some(call_times.clone()),
            ))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/sessions"))
            .respond_with(session_ok("sess-slow", 4242, "AR"))
            .mount(&server)
            .await;

        let ctx = egui::Context::default();
        let (handle, mut rx) =
            spawn_api_worker_with(Config::default(), mock_endpoints(&server), ctx);
        handle.start_login(1).expect("worker running");
        let events = complete_login(&mut rx).await;

        assert_eq!(events.finished, (1, Ok(())));
        assert_eq!(events.updates.len(), 1);
        assert_eq!(events.updates[0].2.access_token, "slow-access");

        let times = call_times
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        assert_eq!(times.len(), 2, "expected two token polls");
        let gap = times[1].saturating_duration_since(times[0]);
        assert!(
            gap >= Duration::from_millis(5500),
            "slow_down must add 5 s to the current 1 s interval (gap {gap:?})"
        );
        handle.shutdown();
    }

    #[tokio::test]
    async fn login_expires_at_device_code_deadline_while_pending() {
        let server = MockServer::start().await;
        device_auth_mock_with_expiry(1, 2).mount(&server).await;
        Mock::given(method("POST"))
            .and(path("/oauth2/token"))
            .respond_with(
                ResponseTemplate::new(400).set_body_json(json!({"error": "authorization_pending"})),
            )
            .mount(&server)
            .await;

        let ctx = egui::Context::default();
        let (handle, mut rx) =
            spawn_api_worker_with(Config::default(), mock_endpoints(&server), ctx);
        let started = Instant::now();
        handle.start_login(1).expect("worker running");
        let events = complete_login(&mut rx).await;
        let elapsed = started.elapsed();

        assert_eq!(events.finished, (1, Err(EXPIRED_CODE.to_owned())));
        assert!(events.updates.is_empty());
        assert!(
            elapsed >= Duration::from_millis(1500) && elapsed < Duration::from_secs(5),
            "login must stop at the 2 s device-code deadline, took {elapsed:?}"
        );
        let requests = recorded(&server).await;
        let polls = request_paths(&requests, "/oauth2/token").len();
        assert!(
            (1..=2).contains(&polls),
            "deadline must bound polling, got {polls} polls"
        );
        handle.shutdown();
    }

    #[tokio::test]
    async fn login_deadline_bounds_in_flight_token_poll() {
        let server = MockServer::start().await;
        device_auth_mock_with_expiry(1, 2).mount(&server).await;
        // The poll would not answer until well after the device code expires.
        Mock::given(method("POST"))
            .and(path("/oauth2/token"))
            .respond_with(
                ResponseTemplate::new(400)
                    .set_body_json(json!({"error": "authorization_pending"}))
                    .set_delay(Duration::from_millis(3000)),
            )
            .mount(&server)
            .await;

        let ctx = egui::Context::default();
        let (handle, mut rx) =
            spawn_api_worker_with(Config::default(), mock_endpoints(&server), ctx);
        let started = Instant::now();
        handle.start_login(1).expect("worker running");
        let events = complete_login(&mut rx).await;
        let elapsed = started.elapsed();

        assert_eq!(events.finished, (1, Err(EXPIRED_CODE.to_owned())));
        assert!(
            elapsed < Duration::from_millis(2900),
            "in-flight poll must be cancelled at the 2 s deadline, took {elapsed:?}"
        );
        let requests = recorded(&server).await;
        assert_eq!(request_paths(&requests, "/oauth2/token").len(), 1);
        handle.shutdown();
    }

    #[tokio::test]
    async fn login_deadline_reached_at_first_interval_starts_no_poll() {
        let server = MockServer::start().await;
        device_auth_mock_with_expiry(1, 1).mount(&server).await;
        Mock::given(method("POST"))
            .and(path("/oauth2/token"))
            .respond_with(
                ResponseTemplate::new(400).set_body_json(json!({"error": "authorization_pending"})),
            )
            .mount(&server)
            .await;

        let ctx = egui::Context::default();
        let (handle, mut rx) =
            spawn_api_worker_with(Config::default(), mock_endpoints(&server), ctx);
        let started = Instant::now();
        handle.start_login(1).expect("worker running");
        let events = complete_login(&mut rx).await;

        assert_eq!(events.finished, (1, Err(EXPIRED_CODE.to_owned())));
        assert!(events.code.is_some());
        let requests = recorded(&server).await;
        assert!(
            request_paths(&requests, "/oauth2/token").is_empty(),
            "no token poll may start when the first interval reaches the deadline"
        );
        assert!(started.elapsed() < Duration::from_secs(5));
        handle.shutdown();
    }

    #[tokio::test]
    async fn login_rejects_unrepresentable_device_lifetime() {
        let server = MockServer::start().await;
        device_auth_mock_with_expiry(1, u64::MAX)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/oauth2/token"))
            .respond_with(token_ok("never-access", "never-refresh"))
            .mount(&server)
            .await;

        let ctx = egui::Context::default();
        let (handle, mut rx) =
            spawn_api_worker_with(Config::default(), mock_endpoints(&server), ctx);
        handle.start_login(1).expect("worker running");
        let events = complete_login(&mut rx).await;

        assert_eq!(
            events.code, None,
            "code must not be published for a bad lifetime"
        );
        assert!(events.updates.is_empty());
        assert_eq!(
            events.finished,
            (1, Err(INVALID_DEVICE_LIFETIME_CODE.to_owned()))
        );
        let requests = recorded(&server).await;
        assert!(request_paths(&requests, "/oauth2/token").is_empty());
        handle.shutdown();
    }

    #[tokio::test]
    async fn startup_session_lookup_failure_emits_offline_and_retries_lookup() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/sessions"))
            .respond_with(sequence(vec![
                ResponseTemplate::new(503).set_body_string("down"),
                ResponseTemplate::new(503).set_body_string("still down"),
                session_ok("sess-recovered", 7, "ES"),
            ]))
            .mount(&server)
            .await;

        let mut cfg = Config::default();
        valid_cfg(&mut cfg);
        let ctx = egui::Context::default();
        let (handle, mut rx) = spawn_api_worker_with_options(
            cfg,
            mock_endpoints(&server),
            ctx,
            Duration::from_millis(25),
        );

        wait_for(&mut rx, |event| {
            matches!(
                event,
                ApiEvent::Connectivity {
                    session_generation: 1,
                    offline: true
                }
            )
        })
        .await;

        let mut saw_tokens = false;
        let mut saw_online = false;
        while !(saw_tokens && saw_online) {
            match next_event(&mut rx).await {
                ApiEvent::TokensUpdated {
                    session_generation: 1,
                    login_attempt: None,
                    update,
                } if update.session_id.as_deref() == Some("sess-recovered") => {
                    assert_eq!(update.user_id, Some(7));
                    saw_tokens = true;
                }
                ApiEvent::Connectivity {
                    session_generation: 1,
                    offline: false,
                } => saw_online = true,
                other => panic!("unexpected event while retrying lookup: {other:?}"),
            }
        }

        let requests = recorded(&server).await;
        assert!(
            request_paths(&requests, "/oauth2/token").is_empty(),
            "session-lookup retry must not pretend a cache hit is recovery"
        );
        assert_eq!(
            request_paths(&requests, "/v1/sessions").len(),
            3,
            "initial lookup + two retried lookups must hit /sessions"
        );
        handle.shutdown();
    }

    #[tokio::test]
    async fn startup_session_lookup_retry_rejected_emits_online_without_signout() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/sessions"))
            .respond_with(sequence(vec![
                ResponseTemplate::new(503).set_body_string("down"),
                ResponseTemplate::new(401).set_body_json(json!({"error": "invalid_token"})),
            ]))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v2/userCollectionArtists/me"))
            .respond_with(ResponseTemplate::new(200).set_body_json(favorite_artists_json()))
            .mount(&server)
            .await;

        let mut cfg = Config::default();
        valid_cfg(&mut cfg);
        let ctx = egui::Context::default();
        let (handle, mut rx) = spawn_api_worker_with_options(
            cfg,
            mock_endpoints(&server),
            ctx,
            Duration::from_millis(25),
        );

        wait_for(&mut rx, |event| {
            matches!(
                event,
                ApiEvent::Connectivity {
                    session_generation: 1,
                    offline: true
                }
            )
        })
        .await;
        let (event, skipped) = wait_for(&mut rx, |event| {
            matches!(
                event,
                ApiEvent::Connectivity {
                    session_generation: 1,
                    offline: false
                }
            )
        })
        .await;
        assert!(
            !skipped
                .iter()
                .any(|event| matches!(event, ApiEvent::SessionExpired { .. })),
            "a rejected session lookup must not sign out: {skipped:?}"
        );
        let _ = event;

        // Client/credentials are retained: requests still work.
        handle.request(5, ApiRequest::FavoriteArtists);
        let (event, skipped) = wait_for(&mut rx, |event| {
            matches!(event, ApiEvent::Response { id: 5, .. })
        })
        .await;
        assert!(skipped.is_empty(), "unexpected events: {skipped:?}");
        match event {
            ApiEvent::Response { result, .. } => {
                assert!(
                    matches!(result, Ok(ApiPayload::FavoriteArtists(_))),
                    "{result:?}"
                );
            }
            other => panic!("expected Response, got {other:?}"),
        }
        let requests = recorded(&server).await;
        assert_eq!(request_paths(&requests, "/v1/sessions").len(), 2);
        handle.shutdown();
    }

    #[tokio::test]
    async fn fresh_login_access_only_is_incomplete_and_never_uses_old_refresh_token() {
        let sessions = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/sessions"))
            .respond_with(session_ok("sess-fresh", 4242, "AR"))
            .mount(&sessions)
            .await;

        // Hold the startup refresh rejection until LoginCode is observed, and
        // hold the access-only token poll until SessionExpired is observed, so
        // the attempt snapshot definitely still contains the old refresh token.
        let release_refresh = Gate::new();
        let release_access_only_poll = Gate::new();
        let refresh_gate = release_refresh.clone();
        let poll_gate = release_access_only_poll.clone();
        let device_polls = Arc::new(StdMutex::new(0_usize));
        let polls_handler = device_polls.clone();
        let auth = GatedServer::start(
            vec![release_refresh.clone(), release_access_only_poll.clone()],
            move |request| {
                if request.path.ends_with("/oauth2/device_authorization") {
                    return (200, device_auth_json(1, 300).to_string());
                }
                if request.path.ends_with("/oauth2/token") {
                    if request.body.contains("grant_type=refresh_token") {
                        refresh_gate.wait();
                        return (401, json!({"error": "invalid_grant"}).to_string());
                    }
                    if request.body.contains("device_code=") {
                        let poll_number = {
                            let mut polls = polls_handler
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                            *polls += 1;
                            *polls
                        };
                        if poll_number == 1 {
                            poll_gate.wait();
                            return (200, token_json_without_refresh("access-only").to_string());
                        }
                        return (200, token_json("new-access", "new-refresh").to_string());
                    }
                }
                (404, "{}".to_owned())
            },
        );
        let endpoints = Endpoints {
            auth: format!("{}/oauth2", auth.base()),
            v1: format!("{}/v1", sessions.uri()),
            v2: format!("{}/v2", sessions.uri()),
        };
        let cfg = Config {
            refresh_token: Some("old-rejected-refresh".to_owned()),
            ..Config::default()
        };
        let ctx = egui::Context::default();
        let (handle, mut rx) =
            spawn_api_worker_with_options(cfg, endpoints, ctx, Duration::from_secs(5));
        handle.start_login(1).expect("worker running");

        wait_for(&mut rx, |event| {
            matches!(event, ApiEvent::LoginCode { attempt_id: 1, .. })
        })
        .await;
        release_refresh.release();
        wait_for(&mut rx, |event| {
            matches!(
                event,
                ApiEvent::SessionExpired {
                    session_generation: 1,
                    ..
                }
            )
        })
        .await;
        release_access_only_poll.release();

        // Access-only response: incomplete, no tokens, no session lookup.
        loop {
            match next_event(&mut rx).await {
                ApiEvent::LoginFinished { attempt_id, result } => {
                    assert_eq!(attempt_id, 1);
                    assert_eq!(result, Err(INCOMPLETE_SESSION_CODE.to_owned()));
                    break;
                }
                ApiEvent::TokensUpdated {
                    login_attempt: Some(1),
                    ..
                } => panic!("access-only login must not emit tokens"),
                other => panic!("unexpected event for attempt 1: {other:?}"),
            }
        }
        let requests = recorded(&sessions).await;
        assert!(
            request_paths(&requests, "/v1/sessions").is_empty(),
            "incomplete token pair is rejected before fetching the session"
        );

        // A second attempt with both new tokens completes using the new pair.
        handle.start_login(2).expect("worker running");
        let events = complete_login(&mut rx).await;
        assert_eq!(events.code.as_ref().map(|(id, _, _)| *id), Some(2));
        assert_eq!(events.finished, (2, Ok(())));
        assert_eq!(events.updates.len(), 1);
        assert_eq!(events.updates[0].1, Some(2));
        assert_eq!(events.updates[0].2.access_token, "new-access");
        assert_eq!(
            events.updates[0].2.refresh_token.as_deref(),
            Some("new-refresh")
        );
        let requests = recorded(&sessions).await;
        assert_eq!(request_paths(&requests, "/v1/sessions").len(), 1);
        assert_eq!(
            *device_polls
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
            2
        );
        handle.shutdown();
    }

    #[tokio::test]
    async fn login_without_refresh_token_reports_incomplete_session() {
        let server = MockServer::start().await;
        device_auth_mock(1).mount(&server).await;
        Mock::given(method("POST"))
            .and(path("/oauth2/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "no-refresh-access",
                "expires_in": 3600,
                "user": {"userId": 4242, "countryCode": "AR"}
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/sessions"))
            .respond_with(session_ok("sess-should-not-be-called", 4242, "AR"))
            .mount(&server)
            .await;

        let ctx = egui::Context::default();
        let (handle, mut rx) =
            spawn_api_worker_with(Config::default(), mock_endpoints(&server), ctx);
        handle.start_login(1).expect("worker running");
        let events = complete_login(&mut rx).await;

        assert_eq!(
            events.finished,
            (1, Err(INCOMPLETE_SESSION_CODE.to_owned()))
        );
        assert!(
            events.updates.is_empty(),
            "incomplete session must not emit tokens"
        );

        handle.request(5, ApiRequest::FavoriteArtists);
        let (event, _) = wait_for(&mut rx, |event| {
            matches!(event, ApiEvent::Response { id: 5, .. })
        })
        .await;
        match event {
            ApiEvent::Response { result, .. } => match result {
                Err(ApiError::Unauthorized(message)) => assert_eq!(message, NOT_SIGNED_IN),
                other => panic!("expected Unauthorized (no client installed), got {other:?}"),
            },
            other => panic!("expected Response, got {other:?}"),
        }
        let requests = recorded(&server).await;
        assert!(
            request_paths(&requests, "/v1/sessions").is_empty(),
            "incomplete token pair must be rejected before fetching the session"
        );
        handle.shutdown();
    }

    #[tokio::test]
    async fn fresh_login_lookup_timeout_persists_tokens_offline_then_retries_lookup() {
        let server = MockServer::start().await;
        device_auth_mock(1).mount(&server).await;
        Mock::given(method("POST"))
            .and(path("/oauth2/token"))
            .and(body_string_contains("device_code="))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(token_json("login-access", "login-refresh")),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/sessions"))
            .respond_with(sequence(vec![
                ResponseTemplate::new(408).set_body_string("request timeout"),
                session_ok("sess-login", 4242, "AR"),
            ]))
            .mount(&server)
            .await;

        let ctx = egui::Context::default();
        let (handle, mut rx) = spawn_api_worker_with_options(
            Config::default(),
            mock_endpoints(&server),
            ctx,
            Duration::from_millis(25),
        );
        handle.start_login(1).expect("worker running");

        let mut saw_login_tokens = false;
        let mut saw_finished_ok = false;
        let mut saw_offline = false;
        let mut saw_recovered_metadata = false;
        let mut saw_online = false;
        let mut generation = None;
        while !(saw_login_tokens
            && saw_finished_ok
            && saw_offline
            && saw_recovered_metadata
            && saw_online)
        {
            match next_event(&mut rx).await {
                ApiEvent::LoginCode { .. } => {}
                ApiEvent::TokensUpdated {
                    session_generation,
                    login_attempt,
                    update,
                } => {
                    if login_attempt == Some(1) {
                        assert_eq!(update.access_token, "login-access");
                        assert_eq!(update.refresh_token.as_deref(), Some("login-refresh"));
                        assert_eq!(
                            update.session_id, None,
                            "timed-out lookup must not invent session metadata"
                        );
                        generation = Some(session_generation);
                        saw_login_tokens = true;
                    } else {
                        assert_eq!(
                            Some(session_generation),
                            generation,
                            "background lookup retry belongs to the new generation"
                        );
                        if update.access_token == "login-access"
                            && update.session_id.as_deref() == Some("sess-login")
                        {
                            assert!(
                                saw_offline,
                                "lookup recovery metadata must come after the offline state"
                            );
                            saw_recovered_metadata = true;
                        }
                    }
                }
                ApiEvent::LoginFinished { attempt_id, result } => {
                    assert_eq!(attempt_id, 1);
                    assert_eq!(result, Ok(()));
                    saw_finished_ok = true;
                }
                ApiEvent::Connectivity {
                    session_generation,
                    offline,
                } => {
                    assert_eq!(Some(session_generation), generation);
                    if offline {
                        saw_offline = true;
                    } else {
                        assert!(
                            saw_recovered_metadata,
                            "must not report online before the session lookup recovers"
                        );
                        saw_online = true;
                    }
                }
                ApiEvent::SessionExpired { .. } => {
                    panic!("408 on /sessions after login must not expire the fresh session")
                }
                other => panic!("unexpected event: {other:?}"),
            }
        }
        let requests = recorded(&server).await;
        assert_eq!(
            request_paths(&requests, "/oauth2/token").len(),
            1,
            "background lookup retry must reuse the fresh login token, no regrant"
        );
        assert_eq!(
            request_paths(&requests, "/v1/sessions").len(),
            2,
            "the timed-out lookup is retried once it succeeds"
        );
        handle.shutdown();
    }

    #[tokio::test]
    async fn fresh_login_lookup_401_rejects_attempt_without_offline_retry() {
        let server = MockServer::start().await;
        device_auth_mock(1).mount(&server).await;
        Mock::given(method("POST"))
            .and(path("/oauth2/token"))
            .and(body_string_contains("device_code="))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(token_json("login-access", "login-refresh")),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v1/sessions"))
            .respond_with(
                ResponseTemplate::new(401).set_body_json(json!({"error": "invalid_token"})),
            )
            .mount(&server)
            .await;

        let ctx = egui::Context::default();
        let (handle, mut rx) = spawn_api_worker_with_options(
            Config::default(),
            mock_endpoints(&server),
            ctx,
            Duration::from_millis(25),
        );
        handle.start_login(1).expect("worker running");

        let finished = loop {
            match next_event(&mut rx).await {
                ApiEvent::LoginCode { .. } => {}
                ApiEvent::LoginFinished { attempt_id, result } => {
                    assert_eq!(attempt_id, 1);
                    break result;
                }
                ApiEvent::TokensUpdated { .. } => {
                    panic!("401 session rejection must not emit login tokens")
                }
                ApiEvent::Connectivity { .. } => {
                    panic!("401 session rejection must not enter offline retry")
                }
                other => panic!("unexpected event: {other:?}"),
            }
        };
        assert!(
            matches!(finished, Err(ref detail) if detail.contains("invalid_token")),
            "401 session lookup rejection must fail the login attempt: {finished:?}"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(150), rx.recv())
                .await
                .is_err(),
            "rejected login must not start a background retry"
        );
        let requests = recorded(&server).await;
        assert_eq!(request_paths(&requests, "/v1/sessions").len(), 1);
        assert_eq!(request_paths(&requests, "/oauth2/token").len(), 1);
        handle.shutdown();
    }

    #[tokio::test]
    async fn lyrics_401_returns_error_without_expiring_session() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/sessions"))
            .respond_with(session_ok("sess-verified", 7, "ES"))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/oauth2/token"))
            .respond_with(token_ok("refreshed-access", "refreshed-refresh"))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v2/tracks/111/relationships/lyrics"))
            .respond_with(ResponseTemplate::new(401).set_body_json(json!({
                "errors": [{"detail": "Lyrics endpoint rejected token"}]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v2/userCollectionArtists/me"))
            .respond_with(ResponseTemplate::new(200).set_body_json(favorite_artists_json()))
            .mount(&server)
            .await;

        let mut cfg = Config::default();
        valid_cfg(&mut cfg);
        let ctx = egui::Context::default();
        let (handle, mut rx) = spawn_api_worker_with(cfg, mock_endpoints(&server), ctx);
        wait_for(&mut rx, |event| {
            matches!(
                event,
                ApiEvent::TokensUpdated { session_generation: 1, login_attempt: None, update }
                    if update.session_id.as_deref() == Some("sess-verified")
            )
        })
        .await;

        handle.request(21, ApiRequest::Lyrics { track_id: 111 });
        let (event, skipped) = wait_for(&mut rx, |event| {
            matches!(event, ApiEvent::Response { id: 21, .. })
        })
        .await;
        assert!(
            !skipped
                .iter()
                .any(|event| matches!(event, ApiEvent::SessionExpired { .. })),
            "lyrics 401 must not emit SessionExpired: {skipped:?}"
        );
        match event {
            ApiEvent::Response {
                session_generation,
                result,
                ..
            } => {
                assert_eq!(session_generation, 1);
                assert!(
                    matches!(result, Err(ApiError::Unauthorized(_))),
                    "lyrics 401 must be delivered as a request error, got {result:?}"
                );
            }
            other => panic!("expected Response, got {other:?}"),
        }

        // Session/client remain active: a required request still succeeds and
        // no delayed SessionExpired arrives.
        handle.request(22, ApiRequest::FavoriteArtists);
        let (event, skipped) = wait_for(&mut rx, |event| {
            matches!(event, ApiEvent::Response { id: 22, .. })
        })
        .await;
        assert!(
            !skipped
                .iter()
                .any(|event| matches!(event, ApiEvent::SessionExpired { .. })),
            "lyrics 401 must not emit a delayed SessionExpired: {skipped:?}"
        );
        match event {
            ApiEvent::Response { result, .. } => assert!(
                matches!(result, Ok(ApiPayload::FavoriteArtists(_))),
                "session must stay usable after lyrics 401, got {result:?}"
            ),
            other => panic!("expected Response, got {other:?}"),
        }
        handle.shutdown();
    }

    #[tokio::test]
    async fn lyrics_refresh_rejection_still_expires_session() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/v1/sessions"))
            .respond_with(session_ok("sess-verified", 7, "ES"))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/v2/tracks/111/relationships/lyrics"))
            .respond_with(ResponseTemplate::new(401).set_body_json(json!({
                "errors": [{"detail": "Lyrics endpoint rejected token"}]
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/oauth2/token"))
            .respond_with(
                ResponseTemplate::new(400).set_body_json(json!({"error": "invalid_grant"})),
            )
            .mount(&server)
            .await;

        let mut cfg = Config::default();
        valid_cfg(&mut cfg);
        let ctx = egui::Context::default();
        let (handle, mut rx) = spawn_api_worker_with(cfg, mock_endpoints(&server), ctx);
        wait_for(&mut rx, |event| {
            matches!(
                event,
                ApiEvent::TokensUpdated { session_generation: 1, login_attempt: None, update }
                    if update.session_id.as_deref() == Some("sess-verified")
            )
        })
        .await;

        handle.request(31, ApiRequest::Lyrics { track_id: 111 });
        let (event, skipped) = wait_for(&mut rx, |event| {
            matches!(event, ApiEvent::Response { id: 31, .. })
        })
        .await;
        assert!(
            !skipped
                .iter()
                .any(|event| matches!(event, ApiEvent::SessionExpired { .. })),
            "SessionExpired must follow the response, not precede it: {skipped:?}"
        );
        match event {
            ApiEvent::Response { result, .. } => match result {
                Err(ApiError::Unauthorized(message)) => {
                    assert!(message.contains("invalid_grant"), "{message}");
                }
                other => panic!("expected Unauthorized invalid_grant, got {other:?}"),
            },
            other => panic!("expected Response, got {other:?}"),
        }

        // A rejected refresh grant is session-invalid even on the optional
        // lyrics request: SessionExpired still follows.
        match next_event(&mut rx).await {
            ApiEvent::SessionExpired {
                session_generation,
                detail,
            } => {
                assert_eq!(session_generation, 1);
                assert!(detail.contains("invalid_grant"), "{detail}");
            }
            other => panic!("expected SessionExpired, got {other:?}"),
        }

        handle.request(32, ApiRequest::Lyrics { track_id: 111 });
        let (event, skipped) = wait_for(&mut rx, |event| {
            matches!(event, ApiEvent::Response { id: 32, .. })
        })
        .await;
        assert!(
            !skipped
                .iter()
                .any(|event| matches!(event, ApiEvent::SessionExpired { .. })),
            "dropped client must not emit a second SessionExpired: {skipped:?}"
        );
        match event {
            ApiEvent::Response { result, .. } => match result {
                Err(ApiError::Unauthorized(message)) => assert_eq!(message, NOT_SIGNED_IN),
                other => panic!("expected Unauthorized not signed in, got {other:?}"),
            },
            other => panic!("expected Response, got {other:?}"),
        }
        handle.shutdown();
    }
}
