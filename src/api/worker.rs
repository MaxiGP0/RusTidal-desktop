//! Background API worker: owns the tokio runtime, the session lifecycle and
//! the per-request task fan-out.
//!
//! The worker runs on its own OS thread with a multi-thread tokio runtime so
//! the egui event loop never blocks on network I/O. Tokens are never logged.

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
        user_code: String,
        url: String,
    },
    LoginFinished(Result<(), String>),
    TokensUpdated(TokenUpdate),
    SessionExpired(String),
    Response {
        id: RequestId,
        result: Result<ApiPayload, ApiError>,
    },
}

#[derive(Clone, Debug)]
pub enum WorkerCmd {
    StartLogin,
    CancelLogin,
    SignOut,
    Request { id: RequestId, req: ApiRequest },
    Shutdown,
}

#[derive(Clone)]
pub struct ApiHandle {
    pub cmds: UnboundedSender<WorkerCmd>,
}

impl ApiHandle {
    pub fn request(&self, id: RequestId, req: ApiRequest) {
        let _ = self.cmds.send(WorkerCmd::Request { id, req });
    }

    pub fn start_login(&self) {
        let _ = self.cmds.send(WorkerCmd::StartLogin);
    }

    pub fn cancel_login(&self) {
        let _ = self.cmds.send(WorkerCmd::CancelLogin);
    }

    pub fn sign_out(&self) {
        let _ = self.cmds.send(WorkerCmd::SignOut);
    }

    pub fn shutdown(&self) {
        let _ = self.cmds.send(WorkerCmd::Shutdown);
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
    let (cmd_tx, cmd_rx) = unbounded_channel();
    let (event_tx, event_rx) = unbounded_channel();
    std::thread::Builder::new()
        .name("tidal-api-worker".to_owned())
        .spawn(move || worker_main(cfg, endpoints, cmd_rx, event_tx, ctx))
        .expect("failed to spawn API worker thread");
    (ApiHandle { cmds: cmd_tx }, event_rx)
}

const NOT_SIGNED_IN: &str = "not signed in";
const EXPIRED_CODE: &str = "expired_token";
const ACCESS_DENIED_CODE: &str = "access_denied";

struct WorkerState {
    cfg: Config,
    client: Option<Arc<ApiClient>>,
    /// Bumped on every StartLogin/CancelLogin/SignOut so an aborted login task
    /// can never commit a stale client or emit stale events.
    login_generation: u64,
    /// Bumped whenever the active client changes or is dropped so token
    /// updates from an old client (in-flight refresh after sign-out/re-login)
    /// are never forwarded.
    session_generation: u64,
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

fn login_is_current(state: &Mutex<WorkerState>, generation: u64) -> bool {
    lock_state(state).login_generation == generation
}

/// Emits a login event only while `generation` is still the active flow.
fn emit_login_event(
    state: &Mutex<WorkerState>,
    generation: u64,
    tx: &UnboundedSender<ApiEvent>,
    ctx: &egui::Context,
    event: ApiEvent,
) {
    let guard = lock_state(state);
    if guard.login_generation != generation {
        return;
    }
    emit(tx, ctx, event);
}

fn worker_main(
    cfg: Config,
    endpoints: Endpoints,
    mut cmd_rx: UnboundedReceiver<WorkerCmd>,
    event_tx: UnboundedSender<ApiEvent>,
    ctx: egui::Context,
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
    runtime.block_on(worker_loop(cfg, endpoints, &mut cmd_rx, event_tx, ctx));
    runtime.shutdown_timeout(Duration::from_secs(1));
}

async fn worker_loop(
    initial_cfg: Config,
    endpoints: Endpoints,
    cmd_rx: &mut UnboundedReceiver<WorkerCmd>,
    event_tx: UnboundedSender<ApiEvent>,
    ctx: egui::Context,
) {
    let state = Arc::new(Mutex::new(WorkerState {
        cfg: initial_cfg,
        client: None,
        login_generation: 0,
        session_generation: 0,
    }));

    startup(&state, &endpoints, &event_tx, &ctx).await;

    let mut login_task: Option<JoinHandle<()>> = None;
    while let Some(cmd) = cmd_rx.recv().await {
        match cmd {
            WorkerCmd::StartLogin => {
                if let Some(task) = login_task.take() {
                    task.abort();
                }
                let generation = {
                    let mut guard = lock_state(&state);
                    guard.login_generation = guard.login_generation.wrapping_add(1);
                    guard.login_generation
                };
                login_task = Some(tokio::spawn(run_login(
                    state.clone(),
                    endpoints.clone(),
                    event_tx.clone(),
                    ctx.clone(),
                    generation,
                )));
            }
            WorkerCmd::CancelLogin => {
                {
                    let mut guard = lock_state(&state);
                    guard.login_generation = guard.login_generation.wrapping_add(1);
                }
                if let Some(task) = login_task.take() {
                    task.abort();
                }
            }
            WorkerCmd::SignOut => {
                {
                    let mut guard = lock_state(&state);
                    guard.login_generation = guard.login_generation.wrapping_add(1);
                    guard.session_generation = guard.session_generation.wrapping_add(1);
                    guard.client = None;
                    guard.cfg.clear_auth();
                }
                if let Some(task) = login_task.take() {
                    task.abort();
                }
            }
            WorkerCmd::Request { id, req } => {
                let client = { lock_state(&state).client.clone() };
                let Some(client) = client else {
                    emit(
                        &event_tx,
                        &ctx,
                        ApiEvent::Response {
                            id,
                            result: Err(ApiError::Unauthorized(NOT_SIGNED_IN.to_owned())),
                        },
                    );
                    continue;
                };
                let task_state = state.clone();
                let task_events = event_tx.clone();
                let task_ctx = ctx.clone();
                tokio::spawn(async move {
                    let result = execute_request(&client, req).await;
                    let expired = match &result {
                        Err(ApiError::Unauthorized(detail)) => Some(detail.clone()),
                        _ => None,
                    };
                    emit(&task_events, &task_ctx, ApiEvent::Response { id, result });
                    let Some(detail) = expired else {
                        return;
                    };
                    // Only the client this request actually used can expire the
                    // session: a stale task from before sign-out or a re-login
                    // must never clear the current session.
                    let expired_now = {
                        let mut guard = lock_state(&task_state);
                        let same = guard
                            .client
                            .as_ref()
                            .is_some_and(|current| Arc::ptr_eq(current, &client));
                        if same {
                            guard.client = None;
                            guard.cfg.clear_auth();
                            guard.session_generation = guard.session_generation.wrapping_add(1);
                        }
                        same
                    };
                    if expired_now {
                        emit(&task_events, &task_ctx, ApiEvent::SessionExpired(detail));
                    }
                });
            }
            WorkerCmd::Shutdown => {
                if let Some(task) = login_task.take() {
                    task.abort();
                }
                let mut guard = lock_state(&state);
                guard.login_generation = guard.login_generation.wrapping_add(1);
                guard.session_generation = guard.session_generation.wrapping_add(1);
                guard.client = None;
                break;
            }
        }
    }
    if let Some(task) = login_task.take() {
        task.abort();
    }
}

/// Forwards `TokenUpdate`s from one client generation; once the session
/// generation moves on (sign-out, re-login, expiry) the forwarder stops so a
/// stale refresh can never resurrect old tokens in the UI.
fn spawn_token_forwarder(
    state: &Arc<Mutex<WorkerState>>,
    generation: u64,
    mut token_rx: UnboundedReceiver<TokenUpdate>,
    event_tx: &UnboundedSender<ApiEvent>,
    ctx: &egui::Context,
) {
    let forward_state = state.clone();
    let forward_events = event_tx.clone();
    let forward_ctx = ctx.clone();
    tokio::spawn(async move {
        while let Some(update) = token_rx.recv().await {
            let guard = lock_state(&forward_state);
            if guard.session_generation != generation {
                break;
            }
            emit(
                &forward_events,
                &forward_ctx,
                ApiEvent::TokensUpdated(update),
            );
            drop(guard);
        }
    });
}

/// Installs a freshly built client (and its token forwarder) as the active
/// session. The caller must hold the state lock.
fn install_new_client(
    state: &Arc<Mutex<WorkerState>>,
    guard: &mut WorkerState,
    cfg: &Config,
    endpoints: &Endpoints,
    event_tx: &UnboundedSender<ApiEvent>,
    ctx: &egui::Context,
) -> Arc<ApiClient> {
    let (token_tx, token_rx) = unbounded_channel::<TokenUpdate>();
    let client = Arc::new(ApiClient::new(cfg, endpoints.clone(), token_tx));
    guard.session_generation = guard.session_generation.wrapping_add(1);
    guard.client = Some(client.clone());
    spawn_token_forwarder(state, guard.session_generation, token_rx, event_tx, ctx);
    client
}

/// Adopts a client that was probed before being installed (startup): returns
/// the token updates already queued by the probe so the caller emits them
/// before the forwarder takes over.
fn adopt_probed_client(
    state: &Arc<Mutex<WorkerState>>,
    client: &Arc<ApiClient>,
    mut token_rx: UnboundedReceiver<TokenUpdate>,
    event_tx: &UnboundedSender<ApiEvent>,
    ctx: &egui::Context,
) -> Vec<TokenUpdate> {
    let mut queued = Vec::new();
    while let Ok(update) = token_rx.try_recv() {
        queued.push(update);
    }
    let mut guard = lock_state(state);
    guard.session_generation = guard.session_generation.wrapping_add(1);
    let generation = guard.session_generation;
    guard.client = Some(client.clone());
    spawn_token_forwarder(state, generation, token_rx, event_tx, ctx);
    queued
}

/// Startup session check: with stored tokens, builds the client and validates
/// the access token. Only a real authorization rejection emits `SessionExpired`;
/// a transport failure keeps the client so requests can retry offline.
async fn startup(
    state: &Arc<Mutex<WorkerState>>,
    endpoints: &Endpoints,
    event_tx: &UnboundedSender<ApiEvent>,
    ctx: &egui::Context,
) {
    let cfg = {
        let guard = lock_state(state);
        if guard.cfg.refresh_token.is_none() && guard.cfg.access_token.is_none() {
            return;
        }
        guard.cfg.clone()
    };
    let (token_tx, token_rx) = unbounded_channel::<TokenUpdate>();
    let client = Arc::new(ApiClient::new(&cfg, endpoints.clone(), token_tx));
    match client.access_token().await {
        Ok(_) => {
            let queued = adopt_probed_client(state, &client, token_rx, event_tx, ctx);
            for update in queued {
                emit(event_tx, ctx, ApiEvent::TokensUpdated(update));
            }
            client.refresh_session_best_effort().await;
        }
        Err(ApiError::Unauthorized(detail)) => {
            let mut guard = lock_state(state);
            guard.cfg.clear_auth();
            guard.client = None;
            drop(guard);
            emit(event_tx, ctx, ApiEvent::SessionExpired(detail));
        }
        Err(_) => {
            // Transport failure: stay signed in and keep the client (offline).
            let queued = adopt_probed_client(state, &client, token_rx, event_tx, ctx);
            for update in queued {
                emit(event_tx, ctx, ApiEvent::TokensUpdated(update));
            }
        }
    }
}

async fn run_login(
    state: Arc<Mutex<WorkerState>>,
    endpoints: Endpoints,
    event_tx: UnboundedSender<ApiEvent>,
    ctx: egui::Context,
    generation: u64,
) {
    let mut cfg = {
        let guard = lock_state(&state);
        if guard.login_generation != generation {
            return;
        }
        guard.cfg.clone()
    };
    // A fresh login never inherits tokens/session data from a previous session.
    cfg.clear_auth();
    let client_id = auth::client_id(&cfg).to_owned();
    let client_secret = auth::client_secret(&cfg).to_owned();
    let http = auth::http_client();

    let start = match auth::start_device_flow(&http, &endpoints.auth, &client_id).await {
        Ok(start) => start,
        Err(err) => {
            emit_login_event(
                &state,
                generation,
                &event_tx,
                &ctx,
                ApiEvent::LoginFinished(Err(err.to_string())),
            );
            return;
        }
    };
    if !login_is_current(&state, generation) {
        return;
    }
    emit_login_event(
        &state,
        generation,
        &event_tx,
        &ctx,
        ApiEvent::LoginCode {
            user_code: start.user_code.clone(),
            url: start.verification_uri_complete.clone(),
        },
    );
    if !login_is_current(&state, generation) {
        return;
    }

    let mut interval_secs = start.interval.max(1);
    loop {
        tokio::time::sleep(Duration::from_secs(interval_secs)).await;
        if !login_is_current(&state, generation) {
            return;
        }
        match auth::poll_device_token(
            &http,
            &endpoints.auth,
            &client_id,
            &client_secret,
            &start.device_code,
        )
        .await
        {
            DevicePoll::Pending => {}
            DevicePoll::SlowDown(seconds) => interval_secs = seconds.max(1),
            DevicePoll::Expired => {
                emit_login_event(
                    &state,
                    generation,
                    &event_tx,
                    &ctx,
                    ApiEvent::LoginFinished(Err(EXPIRED_CODE.to_owned())),
                );
                return;
            }
            DevicePoll::AccessDenied => {
                emit_login_event(
                    &state,
                    generation,
                    &event_tx,
                    &ctx,
                    ApiEvent::LoginFinished(Err(ACCESS_DENIED_CODE.to_owned())),
                );
                return;
            }
            DevicePoll::Failed(message) => {
                emit_login_event(
                    &state,
                    generation,
                    &event_tx,
                    &ctx,
                    ApiEvent::LoginFinished(Err(message)),
                );
                return;
            }
            DevicePoll::Authorized(token) => {
                if !login_is_current(&state, generation) {
                    return;
                }
                let mut next_cfg = cfg.clone();
                auth::apply_token(&mut next_cfg, token, Utc::now());
                let access_token = next_cfg.access_token.clone().unwrap_or_default();
                match auth::fetch_session(&http, &endpoints.v1, &access_token).await {
                    Ok(session) => auth::apply_session(&mut next_cfg, &session),
                    Err(auth::AuthError::Rejected(detail)) => {
                        emit_login_event(
                            &state,
                            generation,
                            &event_tx,
                            &ctx,
                            ApiEvent::LoginFinished(Err(detail)),
                        );
                        return;
                    }
                    Err(err) => {
                        tracing::debug!(
                            reason = %err,
                            "no se pudo consultar la sesión tras el login; se conservan los datos del token"
                        );
                    }
                }
                if !login_is_current(&state, generation) {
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
                // Commit the rebuilt client and emit the login events under the
                // state lock so a concurrent CancelLogin/SignOut cannot leave a
                // stale client behind.
                let mut guard = lock_state(&state);
                if guard.login_generation != generation {
                    return;
                }
                guard.cfg = next_cfg.clone();
                install_new_client(&state, &mut guard, &next_cfg, &endpoints, &event_tx, &ctx);
                emit(&event_tx, &ctx, ApiEvent::TokensUpdated(update));
                emit(&event_tx, &ctx, ApiEvent::LoginFinished(Ok(())));
                drop(guard);
                return;
            }
        }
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
        ApiRequest::FavoriteTracks => client.get_favorite_tracks().await.map(ApiPayload::Tracks),
        ApiRequest::FavoriteAlbums => client.get_favorite_albums().await.map(ApiPayload::Albums),
        ApiRequest::FavoriteArtists => client.get_favorite_artists().await.map(ApiPayload::Artists),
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
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    use chrono::{TimeDelta, Utc};
    use serde_json::{Value, json};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

    fn mock_endpoints(server: &MockServer) -> Endpoints {
        Endpoints {
            auth: format!("{}/oauth2", server.uri()),
            v1: format!("{}/v1", server.uri()),
            v2: format!("{}/v2", server.uri()),
        }
    }

    /// Responds with the queued templates in order; the last one repeats.
    fn sequence(responders: Vec<ResponseTemplate>) -> impl Respond {
        let queue = Mutex::new(VecDeque::from(responders));
        move |_request: &Request| {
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

    fn device_auth_mock(interval: u64) -> Mock {
        Mock::given(method("POST"))
            .and(path("/oauth2/device_authorization"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "deviceCode": "dev-code-123",
                "userCode": "ABCD-1234",
                "verificationUri": "https://link.tidal.com",
                "verificationUriComplete": "https://link.tidal.com/ABCD-1234",
                "expiresIn": 300,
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
        tokio::time::timeout(Duration::from_secs(10), rx.recv())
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

    async fn complete_login(
        rx: &mut UnboundedReceiver<ApiEvent>,
    ) -> (
        Option<(String, String)>,
        Vec<TokenUpdate>,
        Result<(), String>,
    ) {
        let mut code = None;
        let mut updates = Vec::new();
        loop {
            match next_event(rx).await {
                ApiEvent::LoginCode { user_code, url } => code = Some((user_code, url)),
                ApiEvent::TokensUpdated(update) => updates.push(update),
                ApiEvent::LoginFinished(result) => return (code, updates, result),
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

    #[tokio::test]
    async fn request_without_session_returns_unauthorized() {
        let ctx = egui::Context::default();
        let (handle, mut rx) = spawn_api_worker(Config::default(), ctx);
        handle.request(7, ApiRequest::FavoriteTracks);

        match next_event(&mut rx).await {
            ApiEvent::Response { id, result } => {
                assert_eq!(id, 7);
                match result {
                    Err(ApiError::Unauthorized(message)) => {
                        assert_eq!(message, "not signed in");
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
        handle.start_login();

        let (code, updates, finished) = complete_login(&mut rx).await;
        assert_eq!(
            code,
            Some((
                "ABCD-1234".to_owned(),
                "https://link.tidal.com/ABCD-1234".to_owned()
            ))
        );
        assert_eq!(finished, Ok(()));
        assert_eq!(
            updates.len(),
            1,
            "login must emit exactly one TokensUpdated"
        );
        let update = &updates[0];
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

        // FavoriteArtists -> ApiPayload::Artists
        handle.request(1, ApiRequest::FavoriteArtists);
        let (event, skipped) = wait_for(&mut rx, |event| {
            matches!(event, ApiEvent::Response { id: 1, .. })
        })
        .await;
        assert!(skipped.is_empty(), "unexpected events: {skipped:?}");
        match event {
            ApiEvent::Response { result, .. } => match result {
                Ok(ApiPayload::Artists(artists)) => {
                    assert_eq!(artists.len(), 1);
                    assert_eq!(artists[0].id, 8847);
                    assert_eq!(artists[0].name, "Daft Punk");
                }
                other => panic!("expected Artists payload, got {other:?}"),
            },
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

        handle.start_login();
        let (code, updates, finished) = complete_login(&mut rx).await;
        assert!(code.is_some(), "first attempt must still emit LoginCode");
        assert!(updates.is_empty(), "expired login must not emit tokens");
        match finished {
            Err(message) => assert_eq!(message, "expired_token"),
            other => panic!("expected LoginFinished(Err), got {other:?}"),
        }

        // Restarting starts a fresh device flow that succeeds.
        handle.start_login();
        let (code, updates, finished) = complete_login(&mut rx).await;
        assert_eq!(
            code,
            Some((
                "ABCD-1234".to_owned(),
                "https://link.tidal.com/ABCD-1234".to_owned()
            ))
        );
        assert_eq!(finished, Ok(()));
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].access_token, "restart-access");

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
        handle.start_login();
        let (_, _, finished) = complete_login(&mut rx).await;
        assert_eq!(finished, Ok(()));

        handle.request(1, ApiRequest::FavoriteArtists);
        let (event, _) = wait_for(&mut rx, |event| {
            matches!(event, ApiEvent::Response { id: 1, .. })
        })
        .await;
        match event {
            ApiEvent::Response { result, .. } => {
                assert!(matches!(result, Ok(ApiPayload::Artists(_))), "{result:?}");
            }
            other => panic!("expected Response, got {other:?}"),
        }

        // SignOut emits no event and drops the client.
        handle.sign_out();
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
            ApiEvent::Response { id, result } => {
                assert_eq!(id, 2);
                match result {
                    Err(ApiError::Unauthorized(message)) => {
                        assert_eq!(message, "not signed in");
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

        let cfg = Config {
            access_token: Some("valid-access".to_owned()),
            refresh_token: Some("valid-refresh".to_owned()),
            expires_at: Some((Utc::now() + TimeDelta::hours(2)).to_rfc3339()),
            session_id: Some("stale-session".to_owned()),
            user_id: Some(1),
            country_code: "US".to_owned(),
            ..Config::default()
        };
        let ctx = egui::Context::default();
        let (handle, mut rx) = spawn_api_worker_with(cfg, mock_endpoints(&server), ctx);
        wait_for(&mut rx, |event| {
            matches!(
                event,
                ApiEvent::TokensUpdated(update) if update.session_id.as_deref() == Some("sess-verified")
            )
        })
        .await;

        handle.request(21, ApiRequest::FavoriteArtists);
        handle.sign_out();

        // The already-spawned request task finishes with its old client, but
        // no token update or expiry from that client may be emitted.
        let (event, skipped) = wait_for(&mut rx, |event| {
            matches!(event, ApiEvent::Response { id: 21, .. })
        })
        .await;
        assert!(
            !skipped.iter().any(|event| matches!(
                event,
                ApiEvent::TokensUpdated(_) | ApiEvent::SessionExpired(_)
            )),
            "signed-out client leaked events: {skipped:?}"
        );
        match event {
            ApiEvent::Response { result, .. } => {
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
                ApiEvent::TokensUpdated(update) if update.access_token == "fresh-access"
            )
        })
        .await;
        assert!(
            !skipped
                .iter()
                .any(|event| matches!(event, ApiEvent::SessionExpired(_))),
            "refresh must not expire the session: {skipped:?}"
        );
        let ApiEvent::TokensUpdated(update) = event else {
            unreachable!();
        };
        assert_eq!(update.refresh_token.as_deref(), Some("fresh-refresh"));
        assert_eq!(update.session_id.as_deref(), Some("sess-fresh"));
        assert_eq!(update.user_id, Some(4242));
        assert_eq!(update.country_code.as_deref(), Some("AR"));
        let expiry = chrono::DateTime::parse_from_rfc3339(&update.expires_at)
            .expect("expires_at must be RFC 3339");
        assert!(expiry.with_timezone(&Utc) > Utc::now());

        // The refreshed client serves requests with the new token.
        handle.request(7, ApiRequest::FavoriteArtists);
        let (event, skipped) = wait_for(&mut rx, |event| {
            matches!(event, ApiEvent::Response { id: 7, .. })
        })
        .await;
        assert!(
            !skipped
                .iter()
                .any(|event| matches!(event, ApiEvent::SessionExpired(_))),
            "unexpected session expiry: {skipped:?}"
        );
        match event {
            ApiEvent::Response { result, .. } => match result {
                Ok(ApiPayload::Artists(artists)) => assert_eq!(artists.len(), 1),
                other => panic!("expected Artists payload, got {other:?}"),
            },
            other => panic!("expected Response, got {other:?}"),
        }

        let requests = recorded(&expired_server).await;
        assert_eq!(
            request_paths(&requests, "/oauth2/token").len(),
            1,
            "expired startup token must be refreshed exactly once"
        );
        assert!(!request_paths(&requests, "/v1/sessions").is_empty());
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
                ApiEvent::TokensUpdated(update) if update.session_id.as_deref() == Some("sess-verified")
            )
        })
        .await;
        assert!(
            !skipped
                .iter()
                .any(|event| matches!(event, ApiEvent::SessionExpired(_))),
            "unexpected session expiry: {skipped:?}"
        );
        let ApiEvent::TokensUpdated(update) = event else {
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
            matches!(event, ApiEvent::SessionExpired(_))
        })
        .await;
        assert!(skipped.is_empty(), "unexpected events: {skipped:?}");
        match event {
            ApiEvent::SessionExpired(message) => {
                assert!(message.contains("invalid_grant"), "{message}");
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
                Err(ApiError::Unauthorized(message)) => assert_eq!(message, "not signed in"),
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
        let (handle, mut rx) = spawn_api_worker_with(cfg, mock_endpoints(&server), ctx);
        handle.request(5, ApiRequest::FavoriteTracks);

        let (event, skipped) = wait_for(&mut rx, |event| {
            matches!(event, ApiEvent::Response { id: 5, .. })
        })
        .await;
        assert!(
            !skipped
                .iter()
                .any(|event| matches!(event, ApiEvent::SessionExpired(_))),
            "transport failure must never sign out: {skipped:?}"
        );
        match event {
            ApiEvent::Response { result, .. } => {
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

        let cfg = Config {
            access_token: Some("valid-access".to_owned()),
            refresh_token: Some("valid-refresh".to_owned()),
            expires_at: Some((Utc::now() + TimeDelta::hours(2)).to_rfc3339()),
            session_id: Some("stale-session".to_owned()),
            user_id: Some(1),
            country_code: "US".to_owned(),
            ..Config::default()
        };
        let ctx = egui::Context::default();
        let (handle, mut rx) = spawn_api_worker_with(cfg, mock_endpoints(&server), ctx);

        wait_for(&mut rx, |event| {
            matches!(event, ApiEvent::TokensUpdated(update) if update.session_id.as_deref() == Some("sess-verified"))
        })
        .await;

        handle.request(11, ApiRequest::FavoriteArtists);
        let (event, skipped) = wait_for(&mut rx, |event| {
            matches!(event, ApiEvent::Response { id: 11, .. })
        })
        .await;
        assert!(skipped.is_empty(), "unexpected events: {skipped:?}");
        match event {
            ApiEvent::Response { result, .. } => match result {
                Err(ApiError::Unauthorized(message)) => {
                    assert!(message.contains("invalid_grant"), "{message}");
                }
                other => panic!("expected Unauthorized, got {other:?}"),
            },
            other => panic!("expected Response, got {other:?}"),
        }

        // A real authorization rejection emits SessionExpired and drops the client.
        match next_event(&mut rx).await {
            ApiEvent::SessionExpired(message) => {
                assert!(message.contains("invalid_grant"), "{message}");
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
                .any(|event| matches!(event, ApiEvent::SessionExpired(_))),
            "a dropped client must not emit a second SessionExpired: {skipped:?}"
        );
        match event {
            ApiEvent::Response { result, .. } => match result {
                Err(ApiError::Unauthorized(message)) => assert_eq!(message, "not signed in"),
                other => panic!("expected Unauthorized, got {other:?}"),
            },
            other => panic!("expected Response, got {other:?}"),
        }
        handle.shutdown();
    }

    #[tokio::test]
    async fn cancel_login_aborts_polling_without_events() {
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
        handle.start_login();
        wait_for(&mut rx, |event| matches!(event, ApiEvent::LoginCode { .. })).await;
        handle.cancel_login();

        // The poll would have succeeded after 1 s if the task was not aborted.
        let outcome = tokio::time::timeout(Duration::from_millis(1500), rx.recv()).await;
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
    async fn login_polls_through_pending_and_slow_down_clamped_to_one_second() {
        let server = MockServer::start().await;
        device_auth_mock(1).mount(&server).await;
        Mock::given(method("POST"))
            .and(path("/oauth2/token"))
            .respond_with(sequence(vec![
                ResponseTemplate::new(400).set_body_json(json!({"error": "authorization_pending"})),
                ResponseTemplate::new(400)
                    .set_body_json(json!({"error": "slow_down", "interval": 0})),
                token_ok("slow-access", "slow-refresh"),
            ]))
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
        let started = Instant::now();
        handle.start_login();
        let (_, updates, finished) = complete_login(&mut rx).await;
        let elapsed = started.elapsed();

        assert_eq!(finished, Ok(()));
        assert_eq!(updates.len(), 1);
        assert_eq!(updates[0].access_token, "slow-access");
        assert!(
            elapsed >= Duration::from_millis(2500),
            "three polls at >=1s each must take at least ~3s, took {elapsed:?}"
        );
        let requests = recorded(&server).await;
        assert_eq!(request_paths(&requests, "/oauth2/token").len(), 3);
        handle.shutdown();
    }
}
