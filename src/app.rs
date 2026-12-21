//! Application state and eframe integration.

use std::collections::{HashMap, HashSet};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::{Duration, Instant};

use chrono::{DateTime, TimeDelta, Utc};

use crate::api::{
    AddOutcome, Album, AlbumKind, ApiError, ApiEvent, ApiHandle, ApiPayload, ApiRequest, Artist,
    ArtistProfile, ClockFn, FavoriteAlbums, FavoriteArtists, FavoriteTracks,
    INITIAL_SESSION_GENERATION, LOGIN_CANCELLED_CODE, Playlist, PlaylistKind, PlaylistPage,
    RequestId, SearchKind, StreamInfo, TokenUpdate, Track, spawn_api_worker, system_clock,
};
use crate::config::{
    self, Config, ConfigWriter, CredentialBinding, Paths, RepeatMode, RightPanelTab, SortKey,
    WriteOutcome,
};
use crate::covers::CoverCache;
use crate::i18n::{self, Language, LanguagePref};
use crate::lyrics::{self, ParsedLyrics};
use crate::player::{self, PlaySource, PlayerCmd, PlayerEvent, PlayerHandle};
use crate::queue::{NextAction, PeekNext, Queue, QueueTrack, RemoveResult};
use crate::search::{SEARCH_MIN_CHARS, SearchState, TabState};
use crate::session::{self, SessionFile};
use crate::ui;
use crate::ui::toast::{ToastLevel, ToastState};

/// Maximum consecutive automatic follow-up writes dispatched from snapshot
/// reconciliation for one favorite/follow entity after uncertain outcomes.
/// Once exceeded, the entity settles to the authoritative snapshot and shows
/// a terminal error instead of extending the write/reload loop.
pub const MAX_FAVORITE_RECONCILE_ATTEMPTS: u8 = 2;

/// Maximum consecutive stream-resolution failures before the controller stops
/// instead of skipping forever.
pub const MAX_STREAM_FAILURES: u8 = 5;

/// Tabs of the Library view.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum LibraryTab {
    #[default]
    Tracks,
    Albums,
    Artists,
    Playlists,
}

impl LibraryTab {
    pub const ALL: [LibraryTab; 4] = [
        LibraryTab::Tracks,
        LibraryTab::Albums,
        LibraryTab::Artists,
        LibraryTab::Playlists,
    ];

    pub fn index(self) -> usize {
        match self {
            LibraryTab::Tracks => 0,
            LibraryTab::Albums => 1,
            LibraryTab::Artists => 2,
            LibraryTab::Playlists => 3,
        }
    }
}

/// Per-section load bookkeeping for views whose sections load independently
/// (e.g. the three Home mix carousels).
#[derive(Clone, Debug, Default)]
pub struct LoadState<T> {
    pub data: Option<T>,
    pub loading: bool,
    pub error: Option<String>,
}

impl<T> LoadState<T> {
    /// True only once data arrived (`Some`), even when that data is an empty
    /// list. A pending load or an error without data is not loaded.
    pub fn is_loaded(&self) -> bool {
        self.data.is_some()
    }
}

/// Sections of the Home view, in display order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HomeSection {
    Daily,
    Discovery,
    NewReleases,
}

impl HomeSection {
    pub const ALL: [HomeSection; 3] = [
        HomeSection::Daily,
        HomeSection::Discovery,
        HomeSection::NewReleases,
    ];

    pub fn index(self) -> usize {
        match self {
            HomeSection::Daily => 0,
            HomeSection::Discovery => 1,
            HomeSection::NewReleases => 2,
        }
    }
}

/// Daily, discovery and new-release mixes shown on the Home view.
#[derive(Default)]
pub struct HomeState {
    pub daily: LoadState<Vec<Playlist>>,
    pub discovery: LoadState<Vec<Playlist>>,
    pub new_releases: LoadState<Vec<Playlist>>,
}

/// Loaded favorites/follows and per-tab load bookkeeping for the Library view.
#[derive(Default)]
pub struct LibraryState {
    pub tab: LibraryTab,
    pub tracks: Vec<Track>,
    pub albums: Vec<Album>,
    pub artists: Vec<Artist>,
    pub playlists: Vec<Playlist>,
    pub owned_ids: HashSet<String>,
    pub owned_ids_loaded: bool,
    pub loaded: [bool; 4],
    pub loading: [bool; 4],
    pub errors: [Option<String>; 4],
    pub favorite_track_ids: HashSet<u64>,
    pub favorite_album_ids: HashSet<u64>,
    pub followed_artist_ids: HashSet<u64>,
}

/// Tabs of the artist detail view.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ArtistTab {
    #[default]
    Popular,
    Albums,
    Eps,
    Singles,
}

impl ArtistTab {
    pub const ALL: [ArtistTab; 4] = [
        ArtistTab::Popular,
        ArtistTab::Albums,
        ArtistTab::Eps,
        ArtistTab::Singles,
    ];
}

/// Loaded state of the album detail view (`View::Album`).
#[derive(Clone, Debug, Default)]
pub struct AlbumDetailState {
    pub album: Option<Album>,
    pub cover: Option<String>,
    pub tracks: Vec<Track>,
    pub loading: bool,
    pub error: Option<String>,
    pub tracks_error: Option<String>,
}

/// Loaded state of the playlist/mix detail view (`View::Playlist`).
#[derive(Clone, Debug, Default)]
pub struct PlaylistDetailState {
    pub uuid: String,
    pub kind: Option<PlaylistKind>,
    pub title: String,
    pub cover: Option<String>,
    pub description: Option<String>,
    pub total: u32,
    pub tracks: Vec<Track>,
    pub next: Option<String>,
    pub loading: bool,
    pub loading_more: bool,
    pub error: Option<String>,
    pub owned: bool,
    pub saved: bool,
}

/// State of the add-to-playlist picker modal.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PlaylistPickerState {
    pub open: bool,
    pub track_id: Option<u64>,
    pub new_name: String,
    pub busy: bool,
}

/// Draft state of the rename-playlist dialog.
#[derive(Clone, Debug)]
pub struct PlaylistRenameDialog {
    pub uuid: String,
    pub name: String,
}

/// Target of the delete-playlist confirmation dialog.
#[derive(Clone, Debug)]
pub struct PlaylistDeleteDialog {
    pub uuid: String,
    pub title: String,
}

/// Playlist creation/rename/delete dialogs, rendered as global modals.
#[derive(Clone, Debug, Default)]
pub struct PlaylistDialogs {
    pub create_open: bool,
    pub create_name: String,
    pub create_focus: bool,
    pub rename: Option<PlaylistRenameDialog>,
    pub delete: Option<PlaylistDeleteDialog>,
}

/// Loaded state of the artist detail view (`View::Artist`).
#[derive(Clone, Debug, Default)]
pub struct ArtistDetailState {
    pub id: u64,
    pub name: String,
    pub picture: Option<String>,
    pub bio: Option<String>,
    pub tab: ArtistTab,
    pub top_tracks: Vec<Track>,
    pub albums: Vec<Album>,
    pub eps: Vec<Album>,
    pub singles: Vec<Album>,
    pub loading: bool,
    pub error: Option<String>,
    pub following: bool,
}

impl ArtistDetailState {
    /// Replaces only the bucket addressed by `kind`, leaving the other two
    /// sections untouched so late per-kind responses assemble independently.
    pub fn set_albums_for_kind(&mut self, kind: AlbumKind, albums: Vec<Album>) {
        match kind {
            AlbumKind::Albums => self.albums = albums,
            AlbumKind::Eps => self.eps = albums,
            AlbumKind::Singles => self.singles = albums,
        }
    }

    pub fn albums_for_kind(&self, kind: AlbumKind) -> &[Album] {
        match kind {
            AlbumKind::Albums => &self.albums,
            AlbumKind::Eps => &self.eps,
            AlbumKind::Singles => &self.singles,
        }
    }
}

/// Active in-flight album detail request ids for the current detail state.
#[derive(Clone, Copy, Debug)]
struct AlbumRequests {
    album_id: u64,
    album: Option<RequestId>,
    tracks: Option<RequestId>,
}

impl AlbumRequests {
    fn is_done(self) -> bool {
        self.album.is_none() && self.tracks.is_none()
    }
}

/// Active in-flight artist detail request ids for the current detail state.
#[derive(Clone, Copy, Debug)]
struct ArtistRequests {
    artist_id: u64,
    profile: Option<RequestId>,
    top_tracks: Option<RequestId>,
    albums: [Option<RequestId>; 3],
    bio: Option<RequestId>,
}

impl ArtistRequests {
    fn is_done(self) -> bool {
        self.profile.is_none()
            && self.top_tracks.is_none()
            && self.albums.iter().all(Option::is_none)
            && self.bio.is_none()
    }
}

fn album_kind_index(kind: AlbumKind) -> usize {
    match kind {
        AlbumKind::Albums => 0,
        AlbumKind::Eps => 1,
        AlbumKind::Singles => 2,
    }
}

/// Routable views of the shell.
#[derive(Clone, Debug, PartialEq)]
pub enum View {
    Home,
    Search,
    Library(LibraryTab),
    Playlists,
    Downloads,
    Settings,
    Album(u64),
    Artist {
        id: u64,
        name: String,
    },
    Playlist {
        uuid: String,
        kind: PlaylistKind,
        title: String,
    },
}

/// State machine of the device-flow login form shown in the content area.
#[derive(Clone, Debug, PartialEq)]
pub enum LoginUiState {
    Idle,
    Requesting,
    Waiting {
        user_code: String,
        url: String,
    },
    /// Cancellation was requested from the worker; waiting for its single
    /// terminal event (success may still win if the commit was already done).
    Cancelling,
    /// Tokens were received and are being persisted before entering Home.
    Saving,
    Expired(String),
    Failed(String),
}

/// Maps an in-flight request id to the view that issued it. Later tasks add
/// one variant per pending load/mutation.
pub enum PendingKind {
    /// `DailyMixes` for the Home Daily Mixes carousel.
    DailyMixes,
    /// `DiscoveryMixes` for the Home Discovery Mixes carousel.
    DiscoveryMixes,
    /// `NewReleaseMixes` for the Home New Releases carousel.
    NewReleaseMixes,
    /// `ResolveStream` for the track becoming current (`start_track`).
    PlayNow {
        track_id: u64,
    },
    /// `ResolveStream` for the next track queued into mpv (`update_prefetch`).
    PrefetchNext {
        track_id: u64,
    },
    /// `Lyrics` for the now-playing track (`request_lyrics_for_current`).
    Lyrics {
        track_id: u64,
    },
    FavoriteTracks,
    FavoriteAlbums,
    FavoriteArtists,
    UserPlaylists,
    OwnedPlaylistIds,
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
    /// `Search` for `kind` on `query`; `append` is true for `Cargar más`
    /// continuation pages and false for a fresh first page.
    Search {
        kind: SearchKind,
        query: String,
        append: bool,
    },
    /// `OwnedPlaylistIds` issued by Search so playlist ownership is classified
    /// without depending on the Library Playlists tab being opened.
    SearchOwnedPlaylistIds,
    AlbumDetail(u64),
    AlbumTracks(u64),
    ArtistProfile(u64),
    ArtistTopTracks(u64),
    ArtistAlbums {
        artist_id: u64,
        kind: AlbumKind,
    },
    ArtistBio(u64),
    RadioTracks,
    PlaylistDetail {
        uuid: String,
    },
    PlaylistTracks {
        uuid: String,
        append: bool,
    },
    MixTracks {
        mix_id: String,
        append: bool,
    },
    CreatePlaylist {
        name: String,
        then_add_track: Option<u64>,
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
}

/// Entity addressed by a favorite/follow mutation coordinator entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum FavoriteEntity {
    Track(u64),
    Album(u64),
    Artist(u64),
}

impl FavoriteEntity {
    fn id(self) -> u64 {
        match self {
            FavoriteEntity::Track(id) | FavoriteEntity::Album(id) | FavoriteEntity::Artist(id) => {
                id
            }
        }
    }

    fn tab(self) -> LibraryTab {
        match self {
            FavoriteEntity::Track(_) => LibraryTab::Tracks,
            FavoriteEntity::Album(_) => LibraryTab::Albums,
            FavoriteEntity::Artist(_) => LibraryTab::Artists,
        }
    }

    fn is_favorite(self, library: &LibraryState) -> bool {
        match self {
            FavoriteEntity::Track(id) => library.favorite_track_ids.contains(&id),
            FavoriteEntity::Album(id) => library.favorite_album_ids.contains(&id),
            FavoriteEntity::Artist(id) => library.followed_artist_ids.contains(&id),
        }
    }

    fn set_favorite(self, library: &mut LibraryState, value: bool) {
        let set = match self {
            FavoriteEntity::Track(_) => &mut library.favorite_track_ids,
            FavoriteEntity::Album(_) => &mut library.favorite_album_ids,
            FavoriteEntity::Artist(_) => &mut library.followed_artist_ids,
        };
        let id = self.id();
        if value {
            set.insert(id);
        } else {
            set.remove(&id);
        }
    }

    fn request(self, desired: bool) -> (ApiRequest, PendingKind) {
        match self {
            FavoriteEntity::Track(track_id) => (
                ApiRequest::SetFavoriteTrack {
                    track_id,
                    favorite: desired,
                },
                PendingKind::SetFavoriteTrack {
                    track_id,
                    favorite: desired,
                },
            ),
            FavoriteEntity::Album(album_id) => (
                ApiRequest::SetFavoriteAlbum {
                    album_id,
                    favorite: desired,
                },
                PendingKind::SetFavoriteAlbum {
                    album_id,
                    favorite: desired,
                },
            ),
            FavoriteEntity::Artist(artist_id) => (
                ApiRequest::SetFollowArtist {
                    artist_id,
                    follow: desired,
                },
                PendingKind::SetFollowArtist {
                    artist_id,
                    follow: desired,
                },
            ),
        }
    }
}

/// Per-entity favorite/follow mutation coordinator.
///
/// At most one request is in flight per entity; clicks that arrive meanwhile
/// overwrite `queued` (latest desired intent). `confirmed` is the last
/// server-confirmed (or authoritative-snapshot) value, used for rollback when
/// a request is definitively rejected. While `awaiting_reconcile` is true the
/// outcome was unknown and `queued` holds the latest desired intent until an
/// authoritative collection reload resolves it.
#[derive(Clone, Copy, Debug)]
struct FavoriteMutation {
    confirmed: bool,
    in_flight: Option<(RequestId, bool)>,
    queued: Option<bool>,
    awaiting_reconcile: bool,
    /// Consecutive automatic follow-up writes dispatched from snapshot
    /// reconciliation for this entity; reset by user-initiated actions.
    reconcile_attempts: u8,
}

impl FavoriteMutation {
    fn latest_desired(&self) -> bool {
        self.queued
            .or(self.in_flight.map(|(_, desired)| desired))
            .unwrap_or(self.confirmed)
    }
}

/// True when a failed favorite/follow mutation may still have been committed
/// on Tidal: transport/timeout/parse failures and the unknown-outcome 3xx,
/// 429 and 5xx answers that the worker marks with "outcome unknown". Direct
/// 4xx rejections and `Unauthorized` are definitive and never reach this.
fn mutation_outcome_unknown(err: &ApiError) -> bool {
    match err {
        ApiError::Transport(_) => true,
        ApiError::Unauthorized(_) => false,
        ApiError::Api { status, message } => {
            *status == 429 || *status >= 500 || message.contains("outcome unknown")
        }
    }
}

/// State machine for the right-panel lyrics tab, scoped to one track id.
#[derive(Clone, Debug, Default)]
pub enum LyricsState {
    #[default]
    Empty,
    Loading {
        track_id: u64,
    },
    Loaded {
        track_id: u64,
        lyrics: ParsedLyrics,
    },
    NotFound {
        track_id: u64,
    },
    Error {
        track_id: u64,
        message: String,
    },
}

impl LyricsState {
    /// Track the state belongs to, or `None` for [`LyricsState::Empty`].
    fn track_id(&self) -> Option<u64> {
        match self {
            LyricsState::Empty => None,
            LyricsState::Loading { track_id }
            | LyricsState::Loaded { track_id, .. }
            | LyricsState::NotFound { track_id }
            | LyricsState::Error { track_id, .. } => Some(*track_id),
        }
    }
}

/// Playback state shown by the now-playing bar.
#[derive(Clone, Debug, PartialEq)]
pub enum PlaybackStatus {
    Stopped,
    Loading,
    Playing,
    Paused,
    Error(String),
}

/// Controller state for the player worker: current stream, position anchor,
/// prefetched next track and in-flight stream-resolution requests.
#[derive(Debug)]
pub struct PlaybackUi {
    pub status: PlaybackStatus,
    pub track: Option<QueueTrack>,
    pub quality: Option<StreamInfo>,
    pub position_base: f64,
    pub position_at: Option<Instant>,
    pub duration: f64,
    pub volume: u8,
    pub prefetched: Option<(u64, StreamInfo)>,
    pub current_source: Option<PlaySource>,
    pub resume_at: Option<f64>,
    pub consecutive_failures: u8,
    /// In-flight `ResolveStream` for PlayNow: (request id, track id).
    pub play_request: Option<(RequestId, u64)>,
    /// In-flight `ResolveStream` for the prefetched next track.
    pub prefetch_request: Option<(RequestId, u64)>,
    /// Monotonic id of the current playback attempt; bumped each time a new
    /// track/replay lifecycle replaces the previous one.
    pub attempt: u64,
    /// True once the current attempt's `Play` was dispatched (or a gapless
    /// prefetched entry was adopted) and mpv's confirming `Started` is pending.
    pub awaiting_start: bool,
    /// True while `awaiting_start` refers to a gaplessly adopted prefetch
    /// whose queued append can still be rejected by `NextFailed`.
    pub awaiting_gapless: bool,
    /// Attempt id that owns the in-flight `prefetch_request`.
    pub prefetch_attempt: u64,
    /// Attempt id that owns the cached `prefetched` stream.
    pub prefetched_attempt: u64,
    /// Instant when the current `awaiting_start` state was entered (watchdog).
    pub awaiting_since: Option<Instant>,
    /// True once the watchdog already issued its single explicit retry for the
    /// current awaited lifecycle (prevents retry loops).
    pub watchdog_retried: bool,
}

impl Default for PlaybackUi {
    fn default() -> Self {
        Self {
            status: PlaybackStatus::Stopped,
            track: None,
            quality: None,
            position_base: 0.0,
            position_at: None,
            duration: 0.0,
            volume: 0,
            prefetched: None,
            current_source: None,
            resume_at: None,
            consecutive_failures: 0,
            play_request: None,
            prefetch_request: None,
            attempt: 0,
            awaiting_start: false,
            awaiting_gapless: false,
            prefetch_attempt: 0,
            prefetched_attempt: 0,
            awaiting_since: None,
            watchdog_retried: false,
        }
    }
}

/// Advances past a failed stream resolution. Counts consecutive failures; at
/// [`MAX_STREAM_FAILURES`] gives up (`NextAction::Stop`) so a broken queue can
/// never loop forever. The caller resets the counter after stopping.
pub fn on_stream_failure(queue: &mut Queue, consecutive_failures: &mut u8) -> NextAction {
    *consecutive_failures = consecutive_failures.saturating_add(1);
    if *consecutive_failures >= MAX_STREAM_FAILURES {
        NextAction::Stop
    } else {
        queue.on_playback_failure()
    }
}

/// Which persistence operation failed (used for the localized banner copy).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StorageErrorKind {
    Save,
    Clear,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ClearPurpose {
    SessionExpiry,
    SignOut,
    /// Conditional cleanup of the first fresh-login snapshot after the worker
    /// expired a staged login generation before/while App adopted it.
    StagedLoginExpiry,
}

/// How a failed persistence operation can be retried: by re-evaluating the
/// LATEST desired session state (never by replaying an obsolete snapshot).
#[derive(Clone, Debug, PartialEq)]
enum PersistenceRetry {
    SessionSync,
}

/// A failed background persistence operation surfaced to the UI with a Retry
/// action that re-applies the latest applicable renewal or clear under the
/// same ownership/binding rules.
#[derive(Clone, Debug, PartialEq)]
pub struct StorageError {
    pub kind: StorageErrorKind,
    pub detail: String,
    retry: PersistenceRetry,
}

#[derive(Clone)]
struct CommittedLogin {
    config: Config,
    binding: CredentialBinding,
}

struct PendingLoginSave {
    attempt_id: u64,
    session_generation: u64,
    /// Latest desired configuration for this fresh login (including background
    /// metadata/token updates merged during the staged login).
    staged_config: Config,
    /// Exact snapshot submitted in the first (unconditional) fresh save.
    save_snapshot: Config,
    /// First fresh-login snapshot actually confirmed on disk by the writer.
    committed: Option<CommittedLogin>,
    ack: Option<Receiver<Result<WriteOutcome, String>>>,
    worker_finished: bool,
    /// Offline state reported by the worker for this new generation while the
    /// login save was still staged (e.g. fresh-login `/sessions` timeout).
    offline: bool,
}

struct InFlightSessionWrite {
    kind: SessionOpKind,
    ack: Receiver<Result<WriteOutcome, String>>,
}

enum SessionOpKind {
    Renewal {
        generation: Option<u64>,
        cfg_binding: CredentialBinding,
    },
    Clear {
        purpose: ClearPurpose,
        expected: CredentialBinding,
    },
}

pub struct App {
    pub paths: Paths,
    /// Disk cache of cover art with a background download worker.
    pub covers: CoverCache,
    pub config: Config,
    pub lang: Language,
    pub offline: bool,
    pub view: View,
    pub nav_stack: Vec<View>,
    pub api: ApiHandle,
    pub api_rx: tokio::sync::mpsc::UnboundedReceiver<ApiEvent>,
    pub next_request_id: RequestId,
    pub pending: HashMap<RequestId, PendingKind>,
    pub login: LoginUiState,
    /// Session generation of the worker client this App currently accepts
    /// events from (`Some(1)` for a stored session while startup validates it).
    pub session_generation: Option<u64>,
    /// Confirmed usability of the session for authenticated shell navigation
    /// and content, tracked separately from stored-token presence. A stored
    /// expired token pair stays inactive (Login + offline) until renewal or
    /// background recovery succeeds.
    pub session_active: bool,
    /// True while a stored session's startup validation/renewal is pending or
    /// waiting to reconnect offline. While set, the Login view is shown but
    /// does not auto-start a new device flow.
    pub session_reconnecting: bool,
    /// Login attempt id currently tracked by the UI (events for any other id
    /// are ignored).
    pub login_attempt: Option<u64>,
    /// Last background config persistence failure (shown with a Retry button).
    pub persistence_error: Option<StorageError>,
    /// Outcome of the last sign-out disk clear: `Ok(Applied)` only when
    /// credentials were actually removed (`SkippedBindingMismatch` means the
    /// disk profile belonged to another/newer login and was left untouched).
    pub sign_out_result: Option<Result<WriteOutcome, String>>,
    /// Last credential binding actually persisted for the active session (or
    /// loaded from disk at startup). Conditional session writes/clears use
    /// this as the expected disk binding, never the newer in-memory config.
    persisted_binding: CredentialBinding,
    session_write: Option<InFlightSessionWrite>,
    session_write_dirty: bool,
    /// Explicit Retry request received while a session write was in flight.
    /// Kept separately from `session_write_dirty` and honored once if that
    /// pending write fails, so a click can never be silently discarded.
    retry_requested: bool,
    renewal_desired: bool,
    clear_desired: Option<ClearPurpose>,
    /// Expected candidate binding for a StagedLoginExpiry conditional clear.
    staged_clear_binding: Option<CredentialBinding>,
    shutting_down: bool,
    shutdown_timeout: Duration,
    shutdown_flush_timeout: Duration,
    next_login_attempt_id: u64,
    pending_login_save: Option<PendingLoginSave>,
    config_writer: ConfigWriter,
    clock: ClockFn,
    /// Playback queue (current entry + upcoming order).
    pub queue: Queue,
    /// Playback controller state rendered by the now-playing bar.
    pub playback: PlaybackUi,
    /// Lyrics state for the current track (right-panel lyrics tab).
    pub lyrics: LyricsState,
    /// In-flight `Lyrics` request: (request id, track id).
    lyrics_request: Option<(RequestId, u64)>,
    player: PlayerHandle,
    player_rx: tokio::sync::mpsc::UnboundedReceiver<PlayerEvent>,
    /// True when queue/playback changed since the last session autosave.
    session_dirty: bool,
    last_session_save: Instant,
    volume_before_mute: u8,
    /// Transient toast notifications (bottom-left overlay).
    pub toasts: ToastState,
    /// Home view mixes (daily, discovery, new releases).
    pub home: HomeState,
    /// Active in-flight request id per [`HomeSection`], in [`HomeSection::ALL`]
    /// order. Responses for any other id are ignored as stale.
    home_active: [Option<RequestId>; 3],
    /// Library (favorites/follows) state.
    pub library: LibraryState,
    /// Album detail view state (`View::Album`).
    pub album_detail: AlbumDetailState,
    /// Artist detail view state (`View::Artist`).
    pub artist_detail: ArtistDetailState,
    /// Track waiting for the Task 16 "add to playlist" picker.
    pub pending_add_to_playlist: Option<u64>,
    /// Playlist/mix detail view state (`View::Playlist`).
    pub playlist_detail: PlaylistDetailState,
    /// Add-to-playlist picker modal state.
    pub playlist_picker: PlaylistPickerState,
    /// Create/rename/delete playlist dialogs.
    pub playlist_dialogs: PlaylistDialogs,
    /// Active `Playlist` metadata request for the current detail.
    playlist_detail_request: Option<RequestId>,
    /// Active `PlaylistTracks`/`MixTracks` request for the current detail.
    playlist_tracks_request: Option<RequestId>,
    /// Active `MovePlaylistItem` request and its target playlist. Preserved
    /// across detail reopens until the move response arrives so a confirmed or
    /// uncertain move still bumps the revision and refreshes the reopened view.
    playlist_move_request: Option<(RequestId, String)>,
    /// Playlists whose loaded tracks may be a pre-edit snapshot (confirmed
    /// move/remove/add awaiting an authoritative first page). Cleared only when
    /// a fresh full tracks page succeeds for that uuid, never on failure,
    /// disconnect or reopen.
    playlist_tracks_stale: HashSet<String>,
    /// Request id owning `playlist_picker.busy` (create+add or picker add).
    playlist_picker_request: Option<RequestId>,
    /// Owned playlists whose deletion outcome was unknown and await an
    /// authoritative playlist/ownership reload to reconcile. Every accepted
    /// delete is preserved independently until a fresh snapshot settles it.
    playlist_delete_unconfirmed: HashSet<String>,
    /// Per-source playlist detail errors; `playlist_detail.error` mirrors
    /// metadata.or(tracks).or(load-more) so a success clears only its own
    /// source regardless of response order.
    playlist_meta_error: Option<String>,
    playlist_tracks_error: Option<String>,
    playlist_more_error: Option<String>,
    /// Per-playlist tracks revision bumped on track mutations (remove/move/
    /// add) for the target playlist; tracks pages captured an older revision
    /// are discarded and an authoritative reload is scheduled.
    playlist_tracks_revs: HashMap<String, u64>,
    /// Tracks revision captured when the active page request was issued.
    playlist_tracks_load_rev: u64,
    /// True once a `UserPlaylists` snapshot has been received for this session
    /// (so collection membership can be trusted even while owned ids reload).
    playlists_collection_loaded: bool,
    /// Active library `UserPlaylists` request id (stale responses ignored).
    playlists_meta_request: Option<RequestId>,
    /// True when the current Playlists library load discarded a snapshot
    /// (stale mutation revision or superseded request); `finish_playlists_load`
    /// then skips sync/reconciliation and starts a fresh authoritative reload.
    playlists_load_discarded: bool,
    /// Playlist mutation revision captured when the newest `OwnedPlaylistIds`
    /// request was issued; older/completed snapshots are discarded when the
    /// revision moved (playlist mutation happened in between).
    owned_ids_load_rev: u64,
    /// Newest radio request id whose response may still replace the queue.
    /// Cleared when a newer radio starts or the user selects other playback.
    radio_intent: Option<RequestId>,
    /// Playback attempt waiting for mpv's `Started` to confirm a radio start;
    /// only that confirmation shows the `radio_started` success toast.
    radio_confirm_attempt: Option<u64>,
    /// Album id whose detail/tracks are currently loaded in `album_detail`.
    album_detail_id: u64,
    /// Active album detail requests (used to reject stale responses).
    album_requests: Option<AlbumRequests>,
    /// Active artist detail requests (used to reject stale responses).
    artist_requests: Option<ArtistRequests>,
    /// Search view state: query text, active tab and per-tab paginated results.
    pub search: SearchState,
    /// Current active request id per search tab, in [`SEARCH_TABS`] order
    /// (Tracks, Albums, Artists, Playlists). Responses from superseded ids
    /// are ignored so abandoned/replaced requests can never settle newer
    /// state.
    search_active: [Option<RequestId>; 4],
    /// True while Search's playlist ownership lookup is in flight.
    search_owned_ids_loading: bool,
    /// True when the last Search playlist ownership lookup failed; explicit
    /// Retry (or re-entering Search) resets it.
    search_owned_ids_failed: bool,
    /// Newest issued `OwnedPlaylistIds` request id across Library and Search
    /// paths. Only this request may publish the shared ownership snapshot or
    /// its failure status; older completions are ignored for snapshot/status.
    owned_ids_request: Option<RequestId>,
    /// Per-entity favorite/follow mutation coordinator (serializes requests).
    favorite_mutations: HashMap<FavoriteEntity, FavoriteMutation>,
    /// Set when a forced library reload is requested while one is in flight;
    /// completion starts another forced reload so no reconciliation is lost.
    library_reload_after: [bool; 4],
    /// Per-tab revision bumped on every favorite/follow mutation transition.
    library_mutation_rev: [u64; 4],
    /// Tab revision captured when each favorites GET was actually issued.
    library_load_rev: [u64; 4],
    /// When set, a contended startup/fresh-login session load is retried.
    session_restore_retry_at: Option<Instant>,
    /// Fresh login finished before `/sessions` supplied the account id; wait
    /// for a same-generation metadata update to retry owner-scoped restore.
    session_restore_awaiting_owner: bool,
}

const FIRST_REQUEST_ID: RequestId = 1;
const DEFAULT_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);
const DEFAULT_SHUTDOWN_FLUSH_TIMEOUT: Duration = Duration::from_secs(3);
#[cfg(test)]
const TEST_SHUTDOWN_FLUSH_TIMEOUT: Duration = Duration::from_millis(250);
const SESSION_AUTOSAVE_INTERVAL: Duration = Duration::from_secs(10);
/// Watchdog timeout for a pending `Started` confirmation (gapless adoption or
/// dispatched Play). After this long without confirmation, one explicit
/// `start_track` retry is issued for the current track.
pub const AWAITING_START_WATCHDOG: Duration = Duration::from_secs(2);
/// Delay before retrying a session load that hit lock contention.
pub const SESSION_RESTORE_RETRY_INTERVAL: Duration = Duration::from_millis(500);

/// Pure watchdog predicate: true once `since` is at least
/// [`AWAITING_START_WATCHDOG`] old.
pub fn awaiting_start_expired(now: Instant, since: Instant) -> bool {
    now.saturating_duration_since(since) >= AWAITING_START_WATCHDOG
}

fn session_tokens_present(config: &Config) -> bool {
    config.access_token.is_some() && config.refresh_token.is_some()
}

/// TIDAL user id when a complete token pair is present: session playback state
/// is only restored and persisted for a signed-in owner.
fn session_owner(config: &Config) -> Option<u64> {
    session_tokens_present(config)
        .then_some(config.user_id)
        .flatten()
}

/// Restores `saved` only when its owner matches the signed-in user. Signed-out
/// profiles, other users and legacy ownerless snapshots get `None`.
fn restore_session_for_owner(
    saved: SessionFile,
    config: &mut Config,
) -> Option<(Queue, PlaybackUi)> {
    let owner = session_owner(config)?;
    if saved.owner_user_id != Some(owner) {
        return None;
    }
    let mut queue = Queue::restore(saved.queue);
    if queue.is_empty() {
        queue = Queue::new(config.prefs.shuffle, config.prefs.repeat);
    } else {
        config.prefs.shuffle = queue.shuffle_enabled();
        config.prefs.repeat = queue.repeat_mode();
    }
    let mut playback = PlaybackUi {
        volume: config.prefs.volume,
        ..PlaybackUi::default()
    };
    if let Some(track) = queue.current().cloned() {
        let duration = track.duration as f64;
        let mut position = if saved.position_secs.is_finite() {
            saved.position_secs.max(0.0)
        } else {
            0.0
        };
        if duration > 0.0 {
            position = position.min(duration);
        }
        playback.track = Some(track);
        playback.status = PlaybackStatus::Paused;
        playback.position_base = position;
        playback.resume_at = (position > 1.0).then_some(position);
        playback.duration = duration;
    }
    Some((queue, playback))
}

/// Startup result of loading the saved session, including delayed-restore
/// bookkeeping for lock contention or missing account metadata.
struct InitialPlaybackState {
    queue: Queue,
    playback: PlaybackUi,
    session_restore_retry_at: Option<Instant>,
    session_restore_awaiting_owner: bool,
}

/// Restores the queue and playback bar state from `session.json` and the
/// persisted preferences. Only a snapshot owned by the currently signed-in user
/// is restored; otherwise the queue starts empty with the preference
/// shuffle/repeat flags. A contended load schedules a bounded retry; a stored
/// token pair without `user_id` waits for same-generation metadata.
fn initial_playback_state(paths: &Paths, config: &mut Config) -> InitialPlaybackState {
    let clean = |config: &Config,
                 retry_at: Option<Instant>,
                 awaiting_owner: bool|
     -> InitialPlaybackState {
        InitialPlaybackState {
            queue: Queue::new(config.prefs.shuffle, config.prefs.repeat),
            playback: PlaybackUi {
                volume: config.prefs.volume,
                ..PlaybackUi::default()
            },
            session_restore_retry_at: retry_at,
            session_restore_awaiting_owner: awaiting_owner,
        }
    };
    // Stored profile whose owner cannot be determined yet (user_id missing, or
    // only one token such as a refresh-only profile): keep waiting for
    // same-generation metadata to identify the account before restoring.
    let stored_profile = config.access_token.is_some() || config.refresh_token.is_some();
    let owner_unknown = stored_profile && session_owner(config).is_none();
    match session::load_session_outcome(paths) {
        session::LoadOutcome::Loaded(saved) => {
            if let Some((queue, playback)) = restore_session_for_owner(saved, config) {
                return InitialPlaybackState {
                    queue,
                    playback,
                    session_restore_retry_at: None,
                    session_restore_awaiting_owner: false,
                };
            }
            clean(config, None, owner_unknown)
        }
        session::LoadOutcome::Busy => {
            let retry_at =
                session_owner(config).map(|_| Instant::now() + SESSION_RESTORE_RETRY_INTERVAL);
            clean(config, retry_at, owner_unknown)
        }
        session::LoadOutcome::Missing | session::LoadOutcome::Corrupt => clean(config, None, false),
    }
}

/// Derives the initial shell usability gate from the loaded profile: a stored
/// credential pair whose access token is still beyond the refresh margin can be
/// used offline with its cached metadata; an expired/refresh-only profile is
/// inactive and marked reconnect-pending until the worker renews it.
fn initial_session_state(config: &Config, now: DateTime<Utc>) -> (bool, bool) {
    let has_stored_session = config.access_token.is_some() || config.refresh_token.is_some();
    let token_valid = config.token_valid_at(now);
    (
        has_stored_session && token_valid,
        has_stored_session && !token_valid,
    )
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        ui::theme::apply(&cc.egui_ctx);
        // Decodes `bytes://` covers (and any other image URIs) for egui.
        egui_extras::install_image_loaders(&cc.egui_ctx);

        let paths = Paths::detect();
        let covers = CoverCache::new(paths.covers_dir(), cc.egui_ctx.clone());
        let mut config = config::load_config(&paths);
        let system_locale = sys_locale::get_locale();
        let lang = i18n::resolve_language(config.prefs.language, system_locale.as_deref());
        let has_stored_session = config.access_token.is_some() || config.refresh_token.is_some();
        let session_generation = has_stored_session.then_some(INITIAL_SESSION_GENERATION);
        let (session_active, session_reconnecting) = initial_session_state(&config, Utc::now());
        let persisted_binding = config.credential_binding();
        let initial = initial_playback_state(&paths, &mut config);
        let volume_before_mute = if config.prefs.volume > 0 {
            config.prefs.volume
        } else {
            80
        };
        let (api, api_rx) = spawn_api_worker(config.clone(), cc.egui_ctx.clone());
        let config_writer = ConfigWriter::spawn(paths.clone());
        // The player worker writes multipart manifest playlists under
        // `<cache_dir>/cache/manifests` (`Paths::manifests_dir`).
        let (player, player_rx) =
            player::spawn_player(paths.cache_dir.join("cache"), cc.egui_ctx.clone());
        let _ = player.cmds.send(PlayerCmd::SetVolume(config.prefs.volume));

        let mut app = Self {
            paths,
            covers,
            config,
            lang,
            offline: false,
            view: View::Home,
            nav_stack: Vec::new(),
            api,
            api_rx,
            next_request_id: FIRST_REQUEST_ID,
            pending: HashMap::new(),
            login: LoginUiState::Idle,
            session_generation,
            session_active,
            session_reconnecting,
            login_attempt: None,
            persistence_error: None,
            sign_out_result: None,
            persisted_binding,
            session_write: None,
            session_write_dirty: false,
            retry_requested: false,
            renewal_desired: false,
            clear_desired: None,
            staged_clear_binding: None,
            shutting_down: false,
            shutdown_timeout: DEFAULT_SHUTDOWN_TIMEOUT,
            shutdown_flush_timeout: DEFAULT_SHUTDOWN_FLUSH_TIMEOUT,
            next_login_attempt_id: 1,
            pending_login_save: None,
            config_writer,
            clock: system_clock(),
            queue: initial.queue,
            playback: initial.playback,
            lyrics: LyricsState::Empty,
            lyrics_request: None,
            player,
            player_rx,
            session_dirty: false,
            last_session_save: Instant::now(),
            volume_before_mute,
            toasts: ToastState::default(),
            home: HomeState::default(),
            home_active: [None; 3],
            library: LibraryState::default(),
            album_detail: AlbumDetailState::default(),
            artist_detail: ArtistDetailState::default(),
            pending_add_to_playlist: None,
            playlist_detail: PlaylistDetailState::default(),
            playlist_picker: PlaylistPickerState::default(),
            playlist_dialogs: PlaylistDialogs::default(),
            playlist_detail_request: None,
            playlist_tracks_request: None,
            playlist_move_request: None,
            playlist_picker_request: None,
            playlist_delete_unconfirmed: HashSet::new(),
            playlist_meta_error: None,
            playlist_tracks_error: None,
            playlist_more_error: None,
            playlist_tracks_revs: HashMap::new(),
            playlist_tracks_load_rev: 0,
            playlist_tracks_stale: HashSet::new(),
            playlists_collection_loaded: false,
            playlists_meta_request: None,
            playlists_load_discarded: false,
            owned_ids_load_rev: 0,
            album_detail_id: 0,
            album_requests: None,
            artist_requests: None,
            radio_intent: None,
            radio_confirm_attempt: None,
            search: SearchState::default(),
            search_active: [None; 4],
            search_owned_ids_loading: false,
            search_owned_ids_failed: false,
            owned_ids_request: None,
            favorite_mutations: HashMap::new(),
            library_reload_after: [false; 4],
            library_mutation_rev: [0; 4],
            library_load_rev: [0; 4],
            session_restore_retry_at: initial.session_restore_retry_at,
            session_restore_awaiting_owner: initial.session_restore_awaiting_owner,
        };
        app.request_lyrics_for_current();
        app
    }

    /// Test-only constructor so UI modules can render an `App` without an
    /// eframe `CreationContext` or a live worker thread.
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new_for_tests(
        paths: Paths,
        mut config: Config,
        lang: Language,
        api: ApiHandle,
        api_rx: tokio::sync::mpsc::UnboundedReceiver<ApiEvent>,
        config_writer: ConfigWriter,
        login: LoginUiState,
    ) -> Self {
        let session_generation = (config.access_token.is_some() || config.refresh_token.is_some())
            .then_some(INITIAL_SESSION_GENERATION);
        let (session_active, session_reconnecting) = initial_session_state(&config, Utc::now());
        let persisted_binding = config.credential_binding();
        let initial = initial_playback_state(&paths, &mut config);
        let volume_before_mute = if config.prefs.volume > 0 {
            config.prefs.volume
        } else {
            80
        };
        let covers = CoverCache::new_for_tests(paths.covers_dir(), egui::Context::default());
        let (player, _player_cmds, _player_tx, player_rx) = PlayerHandle::test_pair();
        let mut app = Self {
            paths,
            covers,
            config,
            lang,
            offline: false,
            view: View::Home,
            nav_stack: Vec::new(),
            api,
            api_rx,
            next_request_id: FIRST_REQUEST_ID,
            pending: HashMap::new(),
            login,
            session_generation,
            session_active,
            session_reconnecting,
            login_attempt: None,
            persistence_error: None,
            sign_out_result: None,
            persisted_binding,
            session_write: None,
            session_write_dirty: false,
            retry_requested: false,
            renewal_desired: false,
            clear_desired: None,
            staged_clear_binding: None,
            shutting_down: false,
            shutdown_timeout: Duration::ZERO,
            shutdown_flush_timeout: TEST_SHUTDOWN_FLUSH_TIMEOUT,
            next_login_attempt_id: 1,
            pending_login_save: None,
            config_writer,
            clock: system_clock(),
            queue: initial.queue,
            playback: initial.playback,
            lyrics: LyricsState::Empty,
            lyrics_request: None,
            player,
            player_rx,
            session_dirty: false,
            last_session_save: Instant::now(),
            volume_before_mute,
            toasts: ToastState::default(),
            home: HomeState::default(),
            home_active: [None; 3],
            library: LibraryState::default(),
            album_detail: AlbumDetailState::default(),
            artist_detail: ArtistDetailState::default(),
            pending_add_to_playlist: None,
            playlist_detail: PlaylistDetailState::default(),
            playlist_picker: PlaylistPickerState::default(),
            playlist_dialogs: PlaylistDialogs::default(),
            playlist_detail_request: None,
            playlist_tracks_request: None,
            playlist_move_request: None,
            playlist_picker_request: None,
            playlist_delete_unconfirmed: HashSet::new(),
            playlist_meta_error: None,
            playlist_tracks_error: None,
            playlist_more_error: None,
            playlist_tracks_revs: HashMap::new(),
            playlist_tracks_load_rev: 0,
            playlist_tracks_stale: HashSet::new(),
            playlists_collection_loaded: false,
            playlists_meta_request: None,
            playlists_load_discarded: false,
            owned_ids_load_rev: 0,
            album_detail_id: 0,
            album_requests: None,
            artist_requests: None,
            radio_intent: None,
            radio_confirm_attempt: None,
            search: SearchState::default(),
            search_active: [None; 4],
            search_owned_ids_loading: false,
            search_owned_ids_failed: false,
            owned_ids_request: None,
            favorite_mutations: HashMap::new(),
            library_reload_after: [false; 4],
            library_mutation_rev: [0; 4],
            library_load_rev: [0; 4],
            session_restore_retry_at: initial.session_restore_retry_at,
            session_restore_awaiting_owner: initial.session_restore_awaiting_owner,
        };
        app.request_lyrics_for_current();
        app
    }

    #[cfg(test)]
    pub(crate) fn set_clock_for_tests(&mut self, clock: ClockFn) {
        self.clock = clock;
    }

    fn now(&self) -> DateTime<Utc> {
        (self.clock)()
    }

    /// Polls the offline cached-token boundary. While a session is active,
    /// offline and backed by a still-fresh cached token, returns the time until
    /// the token enters the 60 s refresh margin; once it crosses that boundary
    /// the shell moves to reconnect-pending WITHOUT clearing the stored
    /// credentials or starting a device login (background retry can recover).
    pub fn poll_session_expiry(&mut self) -> Option<Duration> {
        if !(self.offline
            && self.session_active
            && self.session_generation.is_some()
            && self.signed_in())
        {
            return None;
        }
        let now = self.now();
        if !self.config.token_valid_at(now) {
            self.session_active = false;
            self.session_reconnecting = true;
            return None;
        }
        let expiry = self
            .config
            .expires_at
            .as_deref()
            .and_then(|raw| DateTime::parse_from_rfc3339(raw).ok())
            .map(|parsed| parsed.with_timezone(&Utc));
        let Some(expiry) = expiry else {
            self.session_active = false;
            self.session_reconnecting = true;
            return None;
        };
        let boundary = expiry - TimeDelta::seconds(60);
        let remaining = boundary.signed_duration_since(now);
        if remaining <= TimeDelta::zero() {
            self.session_active = false;
            self.session_reconnecting = true;
            None
        } else {
            Some(remaining.to_std().unwrap_or(Duration::ZERO))
        }
    }

    /// Drains all currently queued worker events and detects a disconnected
    /// event channel (worker thread exited without a terminal event).
    pub fn drain_api_events(&mut self) {
        loop {
            match self.api_rx.try_recv() {
                Ok(ev) => self.handle_api_event(ev),
                Err(tokio::sync::mpsc::error::TryRecvError::Empty) => break,
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                    self.handle_worker_disconnected();
                    break;
                }
            }
        }
    }

    fn handle_worker_disconnected(&mut self) {
        // Library work can never be answered once the worker is gone, even
        // when no login reconnect is pending: settle spinners and mutations.
        self.settle_library_on_worker_disconnect();
        self.settle_search_on_worker_disconnect();
        self.settle_detail_on_worker_disconnect();
        self.settle_home_on_worker_disconnect();
        self.settle_playlists_on_worker_disconnect();
        self.settle_lyrics_on_worker_disconnect();
        if !self.session_reconnecting {
            return;
        }
        self.session_reconnecting = false;
        self.login_attempt = None;
        self.pending_login_save = None;
        self.login =
            LoginUiState::Failed(i18n::strings(self.lang).login_reconnect_failed.to_owned());
    }

    /// Settles library loads/mutations when the API worker disappears.
    /// Loading tabs become errors with Retry (preserving previously loaded
    /// content). Dispatched in-flight mutations are outcome-unknown (the
    /// server may have committed before the response was lost): their latest
    /// desired intent (including any queued newer choice) stays optimistic,
    /// no failure toast is shown, `in_flight` is cleared into
    /// `awaiting_reconcile`, and affected tabs surface the localized
    /// "unconfirmed" error so Retry can reload. Awaiting-reconcile intents
    /// stay pending; library pending entries are released.
    fn settle_library_on_worker_disconnect(&mut self) {
        let failed = i18n::strings(self.lang).library_load_failed.to_owned();
        let unconfirmed = i18n::strings(self.lang)
            .library_state_unconfirmed
            .to_owned();
        for index in 0..4 {
            if self.library.loading[index] {
                self.library.loading[index] = false;
                if self.library.errors[index].is_none() {
                    self.library.errors[index] = Some(failed.clone());
                }
            }
        }
        let in_flight: Vec<(FavoriteEntity, FavoriteMutation)> = self
            .favorite_mutations
            .iter()
            .filter(|(_, state)| state.in_flight.is_some())
            .map(|(entity, state)| (*entity, *state))
            .collect();
        for (entity, state) in in_flight {
            let latest = state
                .queued
                .or_else(|| state.in_flight.map(|(_, desired)| desired))
                .unwrap_or(state.confirmed);
            self.favorite_mutations.insert(
                entity,
                FavoriteMutation {
                    confirmed: state.confirmed,
                    in_flight: None,
                    queued: Some(latest),
                    awaiting_reconcile: true,
                    reconcile_attempts: state.reconcile_attempts,
                },
            );
            entity.set_favorite(&mut self.library, latest);
            self.bump_library_mutation_rev(entity.tab());
        }
        let mut awaiting_tabs: Vec<LibraryTab> = self
            .favorite_mutations
            .iter()
            .filter(|(_, state)| state.awaiting_reconcile)
            .map(|(entity, _)| entity.tab())
            .collect();
        awaiting_tabs.sort_by_key(|tab| tab.index());
        awaiting_tabs.dedup();
        for tab in awaiting_tabs {
            let index = tab.index();
            self.library.loading[index] = false;
            self.library.errors[index] = Some(unconfirmed.clone());
        }
        let mut reload_tabs: Vec<LibraryTab> = Vec::new();
        for index in 0..4 {
            if self.library_reload_after[index] {
                reload_tabs.push(LibraryTab::ALL[index]);
            }
        }
        for tab in reload_tabs {
            let index = tab.index();
            self.library.loading[index] = false;
            if self.library.errors[index].is_none() {
                self.library.errors[index] = Some(failed.clone());
            }
        }
        self.library_reload_after = [false; 4];
        self.pending.retain(|_, kind| {
            !matches!(
                kind,
                PendingKind::FavoriteTracks
                    | PendingKind::FavoriteAlbums
                    | PendingKind::FavoriteArtists
                    | PendingKind::UserPlaylists
                    | PendingKind::OwnedPlaylistIds
                    | PendingKind::SetFavoriteTrack { .. }
                    | PendingKind::SetFavoriteAlbum { .. }
                    | PendingKind::SetFollowArtist { .. }
            )
        });
    }

    fn redact_detail_for_log(config: &Config, detail: &str) -> String {
        let client_secret = crate::auth::client_secret(config).to_owned();
        let secrets: Vec<&str> = [
            config.access_token.as_deref(),
            config.refresh_token.as_deref(),
            Some(client_secret.as_str()),
        ]
        .into_iter()
        .flatten()
        .collect();
        crate::auth::redact_sensitive_detail(detail, &secrets)
    }

    /// A usable session needs both tokens, no uncommitted (staged) login save,
    /// and no unresolved device-login form hiding behind a recovered session.
    pub fn signed_in(&self) -> bool {
        let has_tokens = self.config.access_token.is_some() && self.config.refresh_token.is_some();
        let login_form_unresolved = self.login_attempt.is_some()
            && matches!(
                self.login,
                LoginUiState::Requesting | LoginUiState::Waiting { .. } | LoginUiState::Cancelling
            );
        has_tokens && self.pending_login_save.is_none() && !login_form_unresolved
    }

    /// Confirmed session usability for the shell: signed in AND the session was
    /// validated/renewed (stored token still fresh, fresh login saved, or
    /// background renewal succeeded). While offline, a cached token that has
    /// crossed the 60 s refresh margin/expiry is no longer usable (Login +
    /// Descargas/Ajustes) until background recovery succeeds.
    pub fn session_usable(&self) -> bool {
        self.signed_in()
            && self.session_active
            && !(self.offline
                && self.session_generation.is_some()
                && !self.config.token_valid_at(self.now()))
    }

    /// True while a session-owned write/clear is in flight (the persistence
    /// banner stays visible but Retry is disabled until its outcome resolves).
    pub fn session_write_pending(&self) -> bool {
        self.session_write.is_some()
    }

    /// Allocates a request id, records what the response is for and sends the
    /// request to the API worker.
    #[allow(dead_code)] // First used by the view tasks that send pending requests.
    pub fn send(&mut self, req: ApiRequest, kind: PendingKind) -> RequestId {
        let id = self.next_request_id;
        self.next_request_id = self.next_request_id.wrapping_add(1);
        self.pending.insert(id, kind);
        let _ = self.api.request(id, req);
        id
    }

    /// Like [`App::send`], but returns `None` (without registering a pending
    /// entry) when the worker command channel is gone so callers can surface
    /// a dispatch failure instead of waiting forever for a response.
    fn try_send(&mut self, req: ApiRequest, kind: PendingKind) -> Option<RequestId> {
        let id = self.next_request_id;
        self.next_request_id = self.next_request_id.wrapping_add(1);
        if self.api.request(id, req) {
            self.pending.insert(id, kind);
            Some(id)
        } else {
            None
        }
    }

    /// Navigates to `view`, remembering the previous view for [`App::back`].
    pub fn open_view(&mut self, view: View) {
        if self.view != view {
            let previous = std::mem::replace(&mut self.view, view);
            self.nav_stack.push(previous);
        }
        self.on_view_entered();
    }

    /// Pops the previous view from the navigation history, if any.
    pub fn back(&mut self) {
        if let Some(previous) = self.nav_stack.pop() {
            self.view = previous;
            self.on_view_entered();
        }
    }

    /// Replaces the current view and clears history (used after login).
    fn replace_view(&mut self, view: View) {
        self.nav_stack.clear();
        self.view = view;
        self.on_view_entered();
    }

    /// Hook where view-specific loads and focus flags are updated on entry.
    fn on_view_entered(&mut self) {
        match self.view.clone() {
            View::Home => self.load_home(),
            View::Library(tab) => {
                self.library.tab = tab;
                self.load_library_tab(tab);
            }
            View::Search => {
                // Entering Search (nav click, Ctrl+F or Back) requests input
                // focus; the Search view consumes the flag once requested.
                self.search.focused = true;
                // Row toggles need the favorite/follow baseline, and playlist
                // navigation needs ownership ids, even when Library was never
                // opened. Both use guarded dispatchers (no duplicates).
                self.load_search_memberships();
                self.retry_search_ownership();
            }
            View::Album(id) => {
                // Detail state belongs to a single album: returning via Back
                // to an album that was replaced by another one reloads it.
                if self.album_detail_id != id {
                    self.load_album(id);
                }
            }
            View::Artist { id, name } => {
                if self.artist_detail.id != id {
                    self.load_artist(id, name);
                }
            }
            View::Playlists => self.load_library_tab(LibraryTab::Playlists),
            View::Playlist { uuid, kind, title } => {
                // Entering through `open_view` (Home cards, Library rows,
                // Search activation, Back, direct view replacement) starts the
                // detail load unless this retained detail already belongs to
                // the same playlist (loaded or failed: Retry reloads it).
                if self.playlist_detail.uuid != uuid {
                    self.begin_playlist_detail(uuid, kind, title);
                }
            }
            _ => {}
        }
        if !matches!(self.view, View::Search) {
            self.search.focused = false;
        }
    }

    // -----------------------------------------------------------------
    // Home (daily, discovery and new-release mixes)
    // -----------------------------------------------------------------

    /// Borrows the load state of one Home section.
    pub fn home_section(&self, section: HomeSection) -> &LoadState<Vec<Playlist>> {
        match section {
            HomeSection::Daily => &self.home.daily,
            HomeSection::Discovery => &self.home.discovery,
            HomeSection::NewReleases => &self.home.new_releases,
        }
    }

    fn home_section_mut(&mut self, section: HomeSection) -> &mut LoadState<Vec<Playlist>> {
        match section {
            HomeSection::Daily => &mut self.home.daily,
            HomeSection::Discovery => &mut self.home.discovery,
            HomeSection::NewReleases => &mut self.home.new_releases,
        }
    }

    /// Loads every Home section that has neither data nor an in-flight
    /// request. Already loaded sections are skipped; sections that failed
    /// earlier are retried on Home entry/login. Never duplicates requests.
    pub fn load_home(&mut self) {
        if !self.session_usable() {
            return;
        }
        for section in HomeSection::ALL {
            let state = self.home_section(section);
            if state.loading || state.is_loaded() {
                continue;
            }
            self.dispatch_home_section(section);
        }
    }

    /// Render-time guard: starts loads for sections never requested yet
    /// (startup with a stored session, recovery from reconnect). Failed
    /// sections wait for an explicit Retry or a new Home entry so rendering
    /// never re-requests every frame.
    pub(crate) fn ensure_home_loaded(&mut self) {
        if !self.session_usable() {
            return;
        }
        for section in HomeSection::ALL {
            let state = self.home_section(section);
            if state.loading || state.is_loaded() || state.error.is_some() {
                continue;
            }
            self.dispatch_home_section(section);
        }
    }

    /// Forces a fresh request for one Home section (Retry), preserving any
    /// cached data while the reload is in flight. No-op while that section is
    /// already loading or the session is not usable.
    pub fn reload_home_section(&mut self, section: HomeSection) {
        if !self.session_usable() || self.home_section(section).loading {
            return;
        }
        self.dispatch_home_section(section);
    }

    fn dispatch_home_section(&mut self, section: HomeSection) {
        let (req, kind) = match section {
            HomeSection::Daily => (ApiRequest::DailyMixes, PendingKind::DailyMixes),
            HomeSection::Discovery => (ApiRequest::DiscoveryMixes, PendingKind::DiscoveryMixes),
            HomeSection::NewReleases => (ApiRequest::NewReleaseMixes, PendingKind::NewReleaseMixes),
        };
        {
            let state = self.home_section_mut(section);
            state.loading = true;
            state.error = None;
        }
        let index = section.index();
        match self.try_send(req, kind) {
            Some(request_id) => self.home_active[index] = Some(request_id),
            None => {
                // Closed worker channel: settle instead of spinning forever,
                // preserving any cached data for the inline error/Retry.
                self.home_active[index] = None;
                let message = i18n::strings(self.lang).home_load_failed.to_owned();
                let state = self.home_section_mut(section);
                state.loading = false;
                state.error = Some(message);
            }
        }
    }

    fn handle_home_response(
        &mut self,
        section: HomeSection,
        request_id: RequestId,
        result: Result<ApiPayload, ApiError>,
    ) {
        let index = section.index();
        if self.home_active[index] != Some(request_id) {
            // Superseded/abandoned response: never touch state or connectivity.
            return;
        }
        self.home_active[index] = None;
        let message = i18n::strings(self.lang).home_load_failed.to_owned();
        let state = self.home_section_mut(section);
        state.loading = false;
        match result {
            Ok(ApiPayload::Playlists(playlists)) => {
                state.data = Some(playlists);
                state.error = None;
            }
            Ok(_) | Err(_) => {
                // Errors (and an unexpected payload shape) keep any previously
                // cached list and attach a retryable error for the section.
                state.error = Some(message);
            }
        }
    }

    /// Settles in-flight work whose response was dropped by the session gate
    /// (stale session generation, or an unresolved device-login form making
    /// `signed_in()` false while a request is still in flight). Playback/radio
    /// markers are released through [`App::abandon_playback_request`].
    ///
    /// A matching Home section clears its active request and stops loading,
    /// always keeping any cached data:
    /// - with cached data (`data.is_some()`), `load_home` and
    ///   `ensure_home_loaded` skip the section, so a localized error is
    ///   recorded to keep the inline Retry path reachable for refreshing it;
    /// - without data, the error is left unset so the next `load_home` (Home
    ///   entry/login) or `ensure_home_loaded` render guard automatically
    ///   re-dispatches the section once the session is usable again.
    fn abandon_dropped_response(&mut self, id: RequestId, kind: &Option<PendingKind>) {
        self.abandon_playback_request(id);
        self.abandon_playlist_request(id, kind);
        if let Some(PendingKind::Lyrics { track_id }) = kind
            && self.lyrics_request == Some((id, *track_id))
        {
            // The accepted session/generation can no longer deliver this
            // response: release the in-flight marker and leave Loading with a
            // short localized error (never a stale Loading spinner).
            self.lyrics_request = None;
            if matches!(self.lyrics, LyricsState::Loading { track_id: loading } if loading == *track_id)
            {
                let message = i18n::strings(self.lang).lyrics_error.to_owned();
                self.lyrics = LyricsState::Error {
                    track_id: *track_id,
                    message,
                };
            }
        }
        let section = match kind {
            Some(PendingKind::DailyMixes) => HomeSection::Daily,
            Some(PendingKind::DiscoveryMixes) => HomeSection::Discovery,
            Some(PendingKind::NewReleaseMixes) => HomeSection::NewReleases,
            _ => return,
        };
        let index = section.index();
        if self.home_active[index] != Some(id) {
            return;
        }
        self.home_active[index] = None;
        let message = i18n::strings(self.lang).home_load_failed.to_owned();
        let state = self.home_section_mut(section);
        state.loading = false;
        state.error = state.data.is_some().then_some(message);
    }

    /// Resets Home mixes and pending entries (sign-out, session expiry, fresh
    /// login adoption, failed login).
    fn clear_home_state(&mut self) {
        self.home = HomeState::default();
        self.home_active = [None; 3];
        self.pending.retain(|_, kind| {
            !matches!(
                kind,
                PendingKind::DailyMixes
                    | PendingKind::DiscoveryMixes
                    | PendingKind::NewReleaseMixes
            )
        });
    }

    /// Settles in-flight Home section loads when the API worker disappears:
    /// loading sections surface a retryable error (preserving cached data)
    /// and pending home entries are released.
    fn settle_home_on_worker_disconnect(&mut self) {
        let message = i18n::strings(self.lang).home_load_failed.to_owned();
        for section in HomeSection::ALL {
            let index = section.index();
            let state = self.home_section_mut(section);
            if state.loading {
                state.loading = false;
                if state.error.is_none() {
                    state.error = Some(message.clone());
                }
            }
            self.home_active[index] = None;
        }
        self.pending.retain(|_, kind| {
            !matches!(
                kind,
                PendingKind::DailyMixes
                    | PendingKind::DiscoveryMixes
                    | PendingKind::NewReleaseMixes
            )
        });
    }

    // -----------------------------------------------------------------
    // Detail views (album / artist) and radio
    // -----------------------------------------------------------------

    /// Loads a membership tab only when it is neither loaded, loading, nor
    /// failed: failures wait for an explicit Retry (Library/Search/detail
    /// banners) so rendering never re-requests every frame.
    pub fn ensure_membership_loaded(&mut self, tab: LibraryTab) {
        let index = tab.index();
        if !self.library.loaded[index]
            && !self.library.loading[index]
            && self.library.errors[index].is_none()
        {
            self.load_library_tab(tab);
        }
    }

    /// True when `album_detail` holds the state loaded for `id`.
    pub fn album_detail_matches(&self, id: u64) -> bool {
        self.album_detail_id == id
    }

    /// True when `artist_detail` holds the state loaded for `id`.
    pub fn artist_detail_matches(&self, id: u64) -> bool {
        self.artist_detail.id == id
    }

    /// Opens `View::Album(id)` and dispatches the album header + tracks
    /// requests, resetting the detail state. Opening the album already shown
    /// reloads it.
    pub fn open_album(&mut self, id: u64) {
        if self.view == View::Album(id) {
            self.load_album(id);
        } else {
            self.open_view(View::Album(id));
        }
    }

    /// Reloads only the tracks of the currently open album after a
    /// `tracks_error` (header/error state is left untouched).
    pub fn retry_album_tracks(&mut self, album_id: u64) {
        if self.view != View::Album(album_id) || self.album_detail_id != album_id {
            return;
        }
        let strings = i18n::strings(self.lang);
        self.album_detail.tracks_error = None;
        match self.try_send(
            ApiRequest::AlbumTracks { id: album_id },
            PendingKind::AlbumTracks(album_id),
        ) {
            Some(request_id) => {
                let reqs = self.album_requests.get_or_insert(AlbumRequests {
                    album_id,
                    album: None,
                    tracks: None,
                });
                if reqs.album_id != album_id {
                    *reqs = AlbumRequests {
                        album_id,
                        album: None,
                        tracks: None,
                    };
                }
                reqs.tracks = Some(request_id);
                self.album_detail.loading = true;
            }
            None => {
                self.album_detail.tracks_error = Some(strings.album_tracks_load_failed.to_owned());
                self.refresh_album_loading(album_id);
            }
        }
    }

    fn load_album(&mut self, id: u64) {
        // Memberships back the header heart and the track-row hearts; guarded
        // so a failed membership lookup is not retried on every open.
        self.ensure_membership_loaded(LibraryTab::Albums);
        self.ensure_membership_loaded(LibraryTab::Tracks);
        let strings = i18n::strings(self.lang);
        self.album_detail = AlbumDetailState {
            loading: true,
            ..AlbumDetailState::default()
        };
        self.album_detail_id = id;
        let mut reqs = AlbumRequests {
            album_id: id,
            album: None,
            tracks: None,
        };
        match self.try_send(ApiRequest::Album { id }, PendingKind::AlbumDetail(id)) {
            Some(request_id) => reqs.album = Some(request_id),
            None => self.album_detail.error = Some(strings.album_load_failed.to_owned()),
        }
        match self.try_send(ApiRequest::AlbumTracks { id }, PendingKind::AlbumTracks(id)) {
            Some(request_id) => reqs.tracks = Some(request_id),
            None => {
                self.album_detail.tracks_error = Some(strings.album_tracks_load_failed.to_owned());
            }
        }
        if reqs.is_done() {
            self.album_detail.loading = false;
            self.album_requests = None;
        } else {
            self.album_detail.loading = true;
            self.album_requests = Some(reqs);
        }
    }

    fn refresh_album_loading(&mut self, album_id: u64) {
        let pending = self
            .album_requests
            .is_some_and(|reqs| reqs.album_id == album_id && !reqs.is_done());
        if self.album_detail_id == album_id {
            self.album_detail.loading = pending;
        }
    }

    fn finish_album_request(&mut self, album_id: u64) {
        let done = self
            .album_requests
            .is_some_and(|reqs| reqs.album_id == album_id && reqs.is_done());
        if done {
            self.album_requests = None;
        }
        let pending = self
            .album_requests
            .is_some_and(|reqs| reqs.album_id == album_id && !reqs.is_done());
        if self.album_detail_id == album_id {
            self.album_detail.loading = pending;
        }
    }

    fn handle_album_detail_response(
        &mut self,
        request_id: RequestId,
        album_id: u64,
        result: Result<ApiPayload, ApiError>,
    ) {
        let Some(reqs) = (|| {
            let reqs = self.album_requests.as_mut()?;
            if reqs.album_id != album_id || reqs.album != Some(request_id) {
                return None;
            }
            reqs.album = None;
            Some(*reqs)
        })() else {
            return;
        };
        // The request table matched, so this response belongs to the retained
        // detail target. Apply it even while another view is on screen (e.g.
        // the user navigated away while requests were in flight) so returning
        // via Back or re-opening the album shows the settled data/error; only
        // connectivity (see `response_updates_connectivity`) is view-gated.
        if self.album_detail_id != album_id {
            if reqs.is_done()
                && self
                    .album_requests
                    .is_some_and(|active| active.album_id == album_id)
            {
                self.album_requests = None;
            }
            return;
        }
        let failed = i18n::strings(self.lang).album_load_failed.to_owned();
        match result {
            Ok(ApiPayload::AlbumDetail { album, cover }) => {
                self.album_detail.cover = cover.or_else(|| album.cover.clone());
                self.album_detail.album = Some(album);
                self.album_detail.error = None;
            }
            Ok(_) => {
                tracing::warn!("respuesta inesperada al cargar el detalle del álbum");
                self.album_detail.error = Some(failed);
            }
            Err(err) => {
                tracing::warn!(reason = %err, "no se pudo cargar el detalle del álbum");
                self.album_detail.error = Some(failed);
            }
        }
        self.finish_album_request(album_id);
    }

    fn handle_album_tracks_response(
        &mut self,
        request_id: RequestId,
        album_id: u64,
        result: Result<ApiPayload, ApiError>,
    ) {
        let Some(reqs) = (|| {
            let reqs = self.album_requests.as_mut()?;
            if reqs.album_id != album_id || reqs.tracks != Some(request_id) {
                return None;
            }
            reqs.tracks = None;
            Some(*reqs)
        })() else {
            return;
        };
        // See `handle_album_detail_response`: retained-target responses settle
        // the detail state even when the album view is not currently shown.
        if self.album_detail_id != album_id {
            if reqs.is_done()
                && self
                    .album_requests
                    .is_some_and(|active| active.album_id == album_id)
            {
                self.album_requests = None;
            }
            return;
        }
        let failed = i18n::strings(self.lang).album_tracks_load_failed.to_owned();
        match result {
            Ok(ApiPayload::Tracks(tracks)) => {
                self.album_detail.tracks = tracks;
                self.album_detail.tracks_error = None;
            }
            Ok(_) => {
                tracing::warn!("respuesta inesperada al cargar las pistas del álbum");
                self.album_detail.tracks_error = Some(failed);
            }
            Err(err) => {
                tracing::warn!(reason = %err, "no se pudieron cargar las pistas del álbum");
                self.album_detail.tracks_error = Some(failed);
            }
        }
        self.finish_album_request(album_id);
    }

    /// Opens `View::Artist { id, name }` and dispatches profile, top tracks,
    /// all three album buckets and the biography, resetting detail state.
    /// Opening the artist already shown reloads it.
    pub fn open_artist(&mut self, id: u64, name: String) {
        if matches!(&self.view, View::Artist { id: current, .. } if *current == id) {
            self.load_artist(id, name);
        } else {
            self.open_view(View::Artist { id, name });
        }
    }

    /// Retries the whole artist detail fetch for the artist currently shown.
    pub fn retry_artist(&mut self) {
        let id = self.artist_detail.id;
        if id == 0 {
            return;
        }
        let name = self.artist_detail.name.clone();
        self.open_artist(id, name);
    }

    fn load_artist(&mut self, id: u64, name: String) {
        self.ensure_membership_loaded(LibraryTab::Artists);
        self.ensure_membership_loaded(LibraryTab::Tracks);
        let strings = i18n::strings(self.lang);
        let following = self.is_artist_followed(id);
        self.artist_detail = ArtistDetailState {
            id,
            name: name.clone(),
            loading: true,
            following,
            ..ArtistDetailState::default()
        };
        if matches!(&self.view, View::Artist { id: current, .. } if *current == id) {
            // Keep the view title in sync with the canonical artist name.
            self.view = View::Artist { id, name };
        }
        let mut reqs = ArtistRequests {
            artist_id: id,
            profile: None,
            top_tracks: None,
            albums: [None; 3],
            bio: None,
        };
        let mut dispatch_failed = false;
        let mut send = |slot: &mut Option<RequestId>, req: ApiRequest, kind: PendingKind| {
            let request_id = self.try_send(req, kind);
            if request_id.is_none() {
                dispatch_failed = true;
            }
            *slot = request_id;
        };
        send(
            &mut reqs.profile,
            ApiRequest::Artist { id },
            PendingKind::ArtistProfile(id),
        );
        send(
            &mut reqs.top_tracks,
            ApiRequest::ArtistTopTracks { id },
            PendingKind::ArtistTopTracks(id),
        );
        for (index, kind) in [AlbumKind::Albums, AlbumKind::Eps, AlbumKind::Singles]
            .into_iter()
            .enumerate()
        {
            send(
                &mut reqs.albums[index],
                ApiRequest::ArtistAlbums { id, kind },
                PendingKind::ArtistAlbums {
                    artist_id: id,
                    kind,
                },
            );
        }
        send(
            &mut reqs.bio,
            ApiRequest::ArtistBio { id },
            PendingKind::ArtistBio(id),
        );
        // Mirror `load_album`: any sub-request that could not be dispatched is
        // surfaced through the page-level error so its section never silently
        // stays empty. The dispatch `send` closure ends here so `self` is free.
        if dispatch_failed {
            self.artist_detail.error = Some(strings.artist_load_failed.to_owned());
        }
        if reqs.is_done() {
            self.artist_detail.loading = false;
            self.artist_requests = None;
        } else {
            self.artist_detail.loading = true;
            self.artist_requests = Some(reqs);
        }
    }

    fn artist_detail_current(&self, artist_id: u64) -> bool {
        matches!(&self.view, View::Artist { id, .. } if *id == artist_id)
            && self.artist_detail.id == artist_id
    }

    fn match_artist_request(
        &mut self,
        artist_id: u64,
        request_id: RequestId,
        select: impl FnOnce(&mut ArtistRequests) -> &mut Option<RequestId>,
    ) -> Option<ArtistRequests> {
        let reqs = self.artist_requests.as_mut()?;
        if reqs.artist_id != artist_id {
            return None;
        }
        let slot = select(reqs);
        if *slot != Some(request_id) {
            return None;
        }
        *slot = None;
        Some(*reqs)
    }

    fn finish_artist_request(&mut self, artist_id: u64, reqs: ArtistRequests) {
        if reqs.is_done() {
            if self
                .artist_requests
                .is_some_and(|active| active.artist_id == artist_id)
            {
                self.artist_requests = None;
            }
            if self.artist_detail.id == artist_id {
                self.artist_detail.loading = false;
            }
        }
    }

    fn set_artist_error(&mut self, artist_id: u64) {
        if self.artist_detail.id == artist_id && self.artist_detail.error.is_none() {
            self.artist_detail.error = Some(i18n::strings(self.lang).artist_load_failed.to_owned());
        }
    }

    /// Drops bookkeeping for a matched request whose retained artist detail
    /// state no longer belongs to `artist_id` (defensive mismatch). Returns
    /// true when the response must not be applied. Note the current *view* is
    /// deliberately not checked: responses for the retained detail target are
    /// applied even while another view is on screen so returning via Back or
    /// re-opening the artist shows settled data/errors instead of a spinner.
    fn drop_mismatched_artist_request(&mut self, artist_id: u64, reqs: ArtistRequests) -> bool {
        if self.artist_detail.id != artist_id {
            if reqs.is_done()
                && self
                    .artist_requests
                    .is_some_and(|active| active.artist_id == artist_id)
            {
                self.artist_requests = None;
            }
            return true;
        }
        false
    }

    fn handle_artist_profile_response(
        &mut self,
        request_id: RequestId,
        artist_id: u64,
        result: Result<ApiPayload, ApiError>,
    ) {
        let Some(reqs) = self.match_artist_request(artist_id, request_id, |r| &mut r.profile)
        else {
            return;
        };
        if self.drop_mismatched_artist_request(artist_id, reqs) {
            return;
        }
        match result {
            Ok(ApiPayload::ArtistProfile(ArtistProfile { name, picture, .. })) => {
                if !name.trim().is_empty() {
                    self.artist_detail.name = name.clone();
                    if let View::Artist {
                        id,
                        name: view_name,
                    } = &mut self.view
                        && *id == artist_id
                    {
                        *view_name = name;
                    }
                }
                if picture.is_some() {
                    self.artist_detail.picture = picture;
                }
            }
            Ok(_) => {
                tracing::warn!("respuesta inesperada al cargar el perfil del artista");
                self.set_artist_error(artist_id);
            }
            Err(err) => {
                tracing::warn!(reason = %err, "no se pudo cargar el perfil del artista");
                self.set_artist_error(artist_id);
            }
        }
        self.finish_artist_request(artist_id, reqs);
    }

    fn handle_artist_top_tracks_response(
        &mut self,
        request_id: RequestId,
        artist_id: u64,
        result: Result<ApiPayload, ApiError>,
    ) {
        let Some(reqs) = self.match_artist_request(artist_id, request_id, |r| &mut r.top_tracks)
        else {
            return;
        };
        if self.drop_mismatched_artist_request(artist_id, reqs) {
            return;
        }
        match result {
            Ok(ApiPayload::Tracks(tracks)) => self.artist_detail.top_tracks = tracks,
            Ok(_) => {
                tracing::warn!("respuesta inesperada al cargar las pistas del artista");
                self.set_artist_error(artist_id);
            }
            Err(err) => {
                tracing::warn!(reason = %err, "no se pudieron cargar las pistas del artista");
                self.set_artist_error(artist_id);
            }
        }
        self.finish_artist_request(artist_id, reqs);
    }

    fn handle_artist_albums_response(
        &mut self,
        request_id: RequestId,
        artist_id: u64,
        kind: AlbumKind,
        result: Result<ApiPayload, ApiError>,
    ) {
        let index = album_kind_index(kind);
        let Some(reqs) = self.match_artist_request(artist_id, request_id, |r| &mut r.albums[index])
        else {
            return;
        };
        if self.drop_mismatched_artist_request(artist_id, reqs) {
            return;
        }
        match result {
            Ok(ApiPayload::Albums(albums)) => {
                self.artist_detail.set_albums_for_kind(kind, albums);
            }
            Ok(_) => {
                tracing::warn!("respuesta inesperada al cargar los álbumes del artista");
                self.set_artist_error(artist_id);
            }
            Err(err) => {
                tracing::warn!(reason = %err, "no se pudieron cargar los álbumes del artista");
                self.set_artist_error(artist_id);
            }
        }
        self.finish_artist_request(artist_id, reqs);
    }

    fn handle_artist_bio_response(
        &mut self,
        request_id: RequestId,
        artist_id: u64,
        result: Result<ApiPayload, ApiError>,
    ) {
        let Some(reqs) = self.match_artist_request(artist_id, request_id, |r| &mut r.bio) else {
            return;
        };
        if self.drop_mismatched_artist_request(artist_id, reqs) {
            return;
        }
        // The biography is optional decoration: a failure never blocks the
        // artist page with the page-level error banner.
        match result {
            Ok(ApiPayload::Bio(text)) => {
                self.artist_detail.bio = (!text.trim().is_empty()).then_some(text);
            }
            Ok(_) => tracing::warn!("respuesta inesperada al cargar la biografía del artista"),
            Err(err) => {
                tracing::debug!(reason = %err, "no se pudo cargar la biografía del artista");
            }
        }
        self.finish_artist_request(artist_id, reqs);
    }

    /// Starts a track radio station (`RadioTrack` -> `PendingKind::RadioTracks`).
    /// A newer radio request supersedes any earlier pending one.
    pub fn start_radio_track(&mut self, track_id: u64) {
        self.radio_intent = None;
        // A new radio request supersedes the previous station's pending
        // confirmation (existing playback keeps going; only the stale success
        // notification is cancelled).
        self.radio_confirm_attempt = None;
        match self.try_send(
            ApiRequest::RadioTrack { track_id },
            PendingKind::RadioTracks,
        ) {
            Some(request_id) => self.radio_intent = Some(request_id),
            None => self.radio_dispatch_failed(),
        }
    }

    /// Starts an artist radio station (`RadioArtist` -> `PendingKind::RadioTracks`).
    /// A newer radio request supersedes any earlier pending one.
    pub fn start_radio_artist(&mut self, artist_id: u64) {
        self.radio_intent = None;
        // See `start_radio_track`: cancel any obsolete pending confirmation.
        self.radio_confirm_attempt = None;
        match self.try_send(
            ApiRequest::RadioArtist { artist_id },
            PendingKind::RadioTracks,
        ) {
            Some(request_id) => self.radio_intent = Some(request_id),
            None => self.radio_dispatch_failed(),
        }
    }

    fn radio_dispatch_failed(&mut self) {
        tracing::warn!("no se pudo enviar la solicitud de radio: worker no disponible");
        let message = i18n::strings(self.lang).radio_error.to_owned();
        self.toast(ToastLevel::Error, message);
    }

    fn handle_radio_tracks_response(
        &mut self,
        request_id: RequestId,
        result: Result<ApiPayload, ApiError>,
    ) {
        // Only the newest radio intent may commit. A delayed response for an
        // earlier radio request (or one superseded by user playback/queue
        // changes) is ignored entirely: no queue change, no shuffle persist,
        // no toast.
        if self.radio_intent != Some(request_id) {
            return;
        }
        self.radio_intent = None;
        let strings = i18n::strings(self.lang);
        match result {
            Ok(ApiPayload::Tracks(tracks)) if !tracks.is_empty() => {
                // `play_now` clears any previous radio confirmation and starts
                // a fresh playback attempt; the success toast is deferred until
                // mpv confirms that attempt with `Started`.
                self.play_now(&tracks, 0, false);
                if self.queue.current().is_some() {
                    self.radio_confirm_attempt = Some(self.playback.attempt);
                }
            }
            Ok(ApiPayload::Tracks(_)) => {
                self.toast(ToastLevel::Error, strings.radio_empty);
            }
            Ok(_) => {
                tracing::warn!("respuesta inesperada al iniciar la radio");
                self.toast(ToastLevel::Error, strings.radio_error);
            }
            Err(err) => {
                tracing::warn!(reason = %err, "no se pudo iniciar la radio");
                self.toast(ToastLevel::Error, strings.radio_error);
            }
        }
    }

    /// Keeps `artist_detail.following` coherent with the optimistic followed
    /// set maintained by the Task 12 favorite/follow coordinator.
    fn sync_artist_detail_following(&mut self) {
        if self.artist_detail.id != 0 {
            self.artist_detail.following = self
                .library
                .followed_artist_ids
                .contains(&self.artist_detail.id);
        }
    }

    /// Resets album/artist detail state, the pending add-to-playlist track and
    /// toasts (sign-out, session expiry, fresh login adoption, failed login).
    fn clear_detail_state(&mut self) {
        self.radio_intent = None;
        self.radio_confirm_attempt = None;
        self.album_detail = AlbumDetailState::default();
        self.artist_detail = ArtistDetailState::default();
        self.pending_add_to_playlist = None;
        self.clear_playlist_state();
        self.album_detail_id = 0;
        self.album_requests = None;
        self.artist_requests = None;
        self.toasts.clear();
        self.pending.retain(|_, kind| {
            !matches!(
                kind,
                PendingKind::AlbumDetail(_)
                    | PendingKind::AlbumTracks(_)
                    | PendingKind::ArtistProfile(_)
                    | PendingKind::ArtistTopTracks(_)
                    | PendingKind::ArtistAlbums { .. }
                    | PendingKind::ArtistBio(_)
                    | PendingKind::RadioTracks
            )
        });
    }

    /// Settles in-flight detail requests when the API worker disappears:
    /// loading details surface a retryable error and pending entries release.
    fn settle_detail_on_worker_disconnect(&mut self) {
        let strings = i18n::strings(self.lang);
        // A radio request still pending when the worker dies can never answer.
        self.radio_intent = None;
        if let Some(reqs) = self.album_requests.take() {
            if self.album_detail_id == reqs.album_id {
                if reqs.album.is_some() && self.album_detail.error.is_none() {
                    self.album_detail.error = Some(strings.album_load_failed.to_owned());
                }
                if reqs.tracks.is_some() && self.album_detail.tracks_error.is_none() {
                    self.album_detail.tracks_error =
                        Some(strings.album_tracks_load_failed.to_owned());
                }
            }
        }
        if self.album_detail.loading {
            self.album_detail.loading = false;
            if self.album_detail.error.is_none() && self.album_detail.tracks_error.is_none() {
                self.album_detail.error = Some(strings.album_load_failed.to_owned());
            }
        }
        // Artist detail: the biography is optional decoration. If every
        // required section (profile, top tracks, album buckets) already settled
        // and only the bio request was still pending, settle `loading` without
        // raising the page-level error (matching the bio response handler).
        let artist_requests = self.artist_requests.take();
        let required_pending = match artist_requests {
            Some(reqs) if self.artist_detail.id == reqs.artist_id => {
                reqs.profile.is_some()
                    || reqs.top_tracks.is_some()
                    || reqs.albums.iter().any(Option::is_some)
            }
            Some(_) => true,
            None => false,
        };
        if required_pending {
            if self.artist_detail.id != 0 && self.artist_detail.error.is_none() {
                self.artist_detail.error = Some(strings.artist_load_failed.to_owned());
            }
        } else if artist_requests.is_none()
            && self.artist_detail.loading
            && self.artist_detail.error.is_none()
        {
            // Defensive: loading without tracked requests is inconsistent;
            // leave a retryable error instead of an endless spinner.
            self.artist_detail.error = Some(strings.artist_load_failed.to_owned());
        }
        if self.artist_detail.loading {
            self.artist_detail.loading = false;
        }
        self.pending.retain(|_, kind| {
            !matches!(
                kind,
                PendingKind::AlbumDetail(_)
                    | PendingKind::AlbumTracks(_)
                    | PendingKind::ArtistProfile(_)
                    | PendingKind::ArtistTopTracks(_)
                    | PendingKind::ArtistAlbums { .. }
                    | PendingKind::ArtistBio(_)
                    | PendingKind::RadioTracks
            )
        });
    }

    // -----------------------------------------------------------------
    // Playlists (list, detail, editing and add-to-playlist picker)
    // -----------------------------------------------------------------

    /// Resets playlist detail, picker, dialogs and pending playlist request
    /// envelopes (sign-out, session expiry, fresh login adoption, failed login).
    fn clear_playlist_state(&mut self) {
        self.playlist_detail = PlaylistDetailState::default();
        self.playlist_picker = PlaylistPickerState::default();
        self.playlist_dialogs = PlaylistDialogs::default();
        self.pending_add_to_playlist = None;
        self.playlist_detail_request = None;
        self.playlist_tracks_request = None;
        self.playlist_move_request = None;
        self.playlist_picker_request = None;
        self.playlist_delete_unconfirmed.clear();
        self.playlist_meta_error = None;
        self.playlist_tracks_error = None;
        self.playlist_more_error = None;
        self.playlist_tracks_revs.clear();
        self.playlist_tracks_load_rev = 0;
        self.playlist_tracks_stale.clear();
        self.pending
            .retain(|_, kind| !is_playlist_pending_kind(kind));
    }

    /// True when the open playlist's retained tracks must not be consumed by
    /// playback/queue actions: a confirmed edit awaits its authoritative
    /// refresh, a track mutation is still in flight, or a refresh failed.
    pub fn playlist_tracks_is_stale(&self, uuid: &str) -> bool {
        self.playlist_tracks_stale.contains(uuid)
            || self.pending.values().any(|kind| match kind {
                PendingKind::MovePlaylistItem { uuid: pending, .. }
                | PendingKind::RemoveFromPlaylist { uuid: pending, .. }
                | PendingKind::AddToPlaylist { uuid: pending, .. } => pending == uuid,
                _ => false,
            })
    }

    /// Marks `uuid`'s retained tracks as pre-edit/stale until an authoritative
    /// first page succeeds.
    pub(crate) fn mark_playlist_tracks_stale(&mut self, uuid: &str) {
        self.playlist_tracks_stale.insert(uuid.to_owned());
    }

    /// Clears the stale block for `uuid` (authoritative refresh success or a
    /// reconciled still-existing playlist after an uncertain delete).
    pub(crate) fn clear_playlist_tracks_stale(&mut self, uuid: &str) {
        self.playlist_tracks_stale.remove(uuid);
    }

    /// Mirrors the per-source playlist detail errors into the public `error`
    /// field: metadata failure wins over tracks/load-more failures, and a
    /// success in one source can never clear another source's error.
    fn sync_playlist_detail_error(&mut self) {
        self.playlist_detail.error = self
            .playlist_meta_error
            .clone()
            .or_else(|| self.playlist_tracks_error.clone())
            .or_else(|| self.playlist_more_error.clone());
    }

    /// Current tracks mutation revision for `uuid` (per-playlist so a
    /// mutation on another playlist never invalidates this playlist's pages).
    fn playlist_tracks_rev(&self, uuid: &str) -> u64 {
        self.playlist_tracks_revs.get(uuid).copied().unwrap_or(0)
    }

    fn bump_playlist_tracks_rev(&mut self, uuid: &str) {
        let entry = self
            .playlist_tracks_revs
            .entry(uuid.to_owned())
            .or_insert(0);
        *entry = entry.wrapping_add(1);
    }

    /// Settles in-flight playlist loads/mutations and picker/dialog busy state
    /// when the API worker disappears: loading details surface a retryable
    /// error (preserving loaded tracks), pending entries are released and no
    /// spinner or picker busy flag can remain stuck.
    fn settle_playlists_on_worker_disconnect(&mut self) {
        let strings = i18n::strings(self.lang);
        // Pending deletes whose result was lost with the worker are
        // outcome-unknown: keep every UUID for authoritative reconciliation and
        // surface a retryable/uncertain state instead of silently dropping it.
        let pending_deletes: Vec<String> = self
            .pending
            .values()
            .filter_map(|kind| match kind {
                PendingKind::DeletePlaylist { uuid } => Some(uuid.clone()),
                _ => None,
            })
            .collect();
        for uuid in &pending_deletes {
            self.playlist_delete_unconfirmed.insert(uuid.clone());
            self.bump_playlist_tracks_rev(uuid);
            if self.playlist_detail.uuid == *uuid {
                self.mark_playlist_tracks_stale(uuid);
                if self.playlist_meta_error.is_none() {
                    self.playlist_meta_error = Some(strings.playlist_unconfirmed.to_owned());
                }
            }
        }
        if !pending_deletes.is_empty() {
            self.bump_playlist_mutation_rev();
            let index = LibraryTab::Playlists.index();
            if self.library.errors[index].is_none() {
                self.library.errors[index] = Some(strings.playlist_unconfirmed.to_owned());
            }
            self.toast(ToastLevel::Error, strings.playlist_unconfirmed);
        }
        // A pending move whose result was lost with the worker is also
        // outcome-unknown: keep the retained order blocked/stale with a
        // retryable error until a fresh authoritative page succeeds.
        if let Some((_, pending_uuid)) = self.playlist_move_request.take() {
            self.bump_playlist_tracks_rev(&pending_uuid);
            if self.playlist_detail.uuid == pending_uuid {
                self.mark_playlist_tracks_stale(&pending_uuid);
                if self.playlist_tracks_error.is_none() && self.playlist_more_error.is_none() {
                    self.playlist_tracks_error = Some(strings.playlist_unconfirmed.to_owned());
                }
            }
        }
        let had_detail_request = self.playlist_detail_request.is_some();
        let had_tracks_request = self.playlist_tracks_request.is_some();
        if had_detail_request && self.playlist_meta_error.is_none() {
            self.playlist_meta_error = Some(strings.playlist_load_failed.to_owned());
        }
        if self.playlist_detail.loading || had_tracks_request {
            self.playlist_detail.loading = false;
            self.playlist_detail.loading_more = false;
            if self.playlist_tracks_error.is_none() && self.playlist_more_error.is_none() {
                let message = if self.playlist_detail.tracks.is_empty() {
                    strings.playlist_load_failed
                } else {
                    strings.playlist_tracks_load_failed
                };
                self.playlist_tracks_error = Some(message.to_owned());
            }
        }
        self.sync_playlist_detail_error();
        self.playlist_detail_request = None;
        self.playlist_tracks_request = None;
        self.playlist_move_request = None;
        self.playlist_picker_request = None;
        self.playlist_picker.busy = false;
        self.pending
            .retain(|_, kind| !is_playlist_pending_kind(kind));
    }

    /// Settles a playlist response dropped by the session gate (stale
    /// generation or an unresolved login form): matching active request ids
    /// release their flags/errors so nothing spins forever.
    fn abandon_playlist_request(&mut self, id: RequestId, kind: &Option<PendingKind>) {
        let strings = i18n::strings(self.lang);
        match kind {
            Some(PendingKind::PlaylistDetail { uuid })
                if self.playlist_detail.uuid == *uuid
                    && self.playlist_detail_request == Some(id) =>
            {
                self.playlist_detail_request = None;
                if self.playlist_tracks_request.is_none() {
                    self.playlist_detail.loading = false;
                }
                if self.playlist_meta_error.is_none() {
                    self.playlist_meta_error = Some(strings.playlist_load_failed.to_owned());
                }
                self.sync_playlist_detail_error();
            }
            Some(PendingKind::PlaylistTracks { uuid, append })
                if self.playlist_detail.uuid == *uuid
                    && self.playlist_tracks_request == Some(id) =>
            {
                self.playlist_tracks_request = None;
                self.playlist_detail.loading = false;
                self.playlist_detail.loading_more = false;
                if *append {
                    if self.playlist_more_error.is_none() {
                        self.playlist_more_error =
                            Some(strings.playlist_tracks_load_failed.to_owned());
                    }
                } else if self.playlist_tracks_error.is_none() {
                    let message = if self.playlist_detail.tracks.is_empty() {
                        strings.playlist_load_failed
                    } else {
                        strings.playlist_tracks_load_failed
                    };
                    self.playlist_tracks_error = Some(message.to_owned());
                }
                self.sync_playlist_detail_error();
            }
            Some(PendingKind::MixTracks { mix_id, append })
                if self.playlist_detail.uuid == *mix_id
                    && self.playlist_tracks_request == Some(id) =>
            {
                self.playlist_tracks_request = None;
                self.playlist_detail.loading = false;
                self.playlist_detail.loading_more = false;
                if *append {
                    if self.playlist_more_error.is_none() {
                        self.playlist_more_error =
                            Some(strings.playlist_tracks_load_failed.to_owned());
                    }
                } else if self.playlist_tracks_error.is_none() {
                    self.playlist_tracks_error =
                        Some(strings.playlist_tracks_load_failed.to_owned());
                }
                self.sync_playlist_detail_error();
            }
            Some(PendingKind::MovePlaylistItem { uuid, .. })
                if self.playlist_move_request.as_ref().is_some_and(
                    |(pending_id, pending_uuid)| *pending_id == id && pending_uuid == uuid,
                ) =>
            {
                self.bump_playlist_tracks_rev(uuid);
                let detail_matches = self.playlist_detail.uuid == *uuid;
                self.playlist_move_request = None;
                if detail_matches {
                    self.mark_playlist_tracks_stale(uuid);
                    if self.playlist_tracks_error.is_none() && self.playlist_more_error.is_none() {
                        self.playlist_tracks_error = Some(strings.playlist_unconfirmed.to_owned());
                        self.sync_playlist_detail_error();
                    }
                }
            }
            Some(PendingKind::AddToPlaylist { .. })
            | Some(PendingKind::CreatePlaylist {
                then_add_track: Some(_),
                ..
            }) if self.playlist_picker_request == Some(id) => {
                self.playlist_picker_request = None;
                self.playlist_picker.busy = false;
            }
            _ => {}
        }
    }

    /// True once collection membership for `uuid` can be trusted (library
    /// Playlists tab loaded or a user-playlists snapshot arrived or the
    /// playlist is already present in the collection).
    pub fn playlist_saved_known(&self, uuid: &str) -> bool {
        self.playlists_collection_loaded
            || self.library.loaded[LibraryTab::Playlists.index()]
            || self.library.playlists.iter().any(|p| p.uuid == uuid)
    }

    /// True while a move/reorder or authoritative tracks refresh is in flight
    /// for the open playlist; owned track controls are disabled meanwhile.
    pub fn playlist_move_busy(&self) -> bool {
        self.playlist_move_request.is_some() || self.playlist_tracks_request.is_some()
    }

    /// Opens `View::Playlist` and starts loading its detail:
    /// - Mix: only `MixTracks { mix_id }` (no metadata, no membership lookup);
    /// - anything else: `Playlist { uuid }` + first `PlaylistTracks` page, plus
    ///   the library Playlists membership load (guarded, ordering-safe) so
    ///   `saved`/`owned` come from authoritative lists.
    ///
    /// Re-opening the playlist already on screen restarts the load (Retry).
    pub fn open_playlist(&mut self, uuid: String, kind: PlaylistKind, title: String) {
        self.begin_playlist_detail(uuid.clone(), kind, title.clone());
        let same_playlist_on_screen =
            matches!(&self.view, View::Playlist { uuid: current, .. } if *current == uuid);
        let view = View::Playlist { uuid, kind, title };
        if self.view == view {
            self.search.focused = false;
        } else if same_playlist_on_screen {
            // Retry/reopen of the playlist already on screen with a different
            // display title: replace the view in place, never push a duplicate.
            self.view = view;
            self.search.focused = false;
        } else {
            self.open_view(view);
        }
    }

    fn begin_playlist_detail(&mut self, uuid: String, kind: PlaylistKind, title: String) {
        let strings = i18n::strings(self.lang);
        self.playlist_detail_request = None;
        self.playlist_tracks_request = None;
        // `playlist_move_request` is intentionally preserved across reopens so
        // a move that settles later still bumps revisions and refreshes this
        // reopened detail.
        self.playlist_meta_error = None;
        self.playlist_tracks_error = None;
        self.playlist_more_error = None;
        self.playlist_tracks_load_rev = self.playlist_tracks_rev(&uuid);
        let owned = kind == PlaylistKind::Yours || self.library.owned_ids.contains(&uuid);
        let saved = self.library.playlists.iter().any(|p| p.uuid == uuid);
        self.playlist_detail = PlaylistDetailState {
            uuid: uuid.clone(),
            kind: Some(kind),
            title,
            owned,
            saved,
            loading: true,
            ..PlaylistDetailState::default()
        };
        if kind == PlaylistKind::Mix {
            let pending = PendingKind::MixTracks {
                mix_id: uuid.clone(),
                append: false,
            };
            match self.try_send(ApiRequest::MixTracks { mix_id: uuid }, pending) {
                Some(id) => self.playlist_tracks_request = Some(id),
                None => {
                    self.playlist_detail.loading = false;
                    self.playlist_tracks_error = Some(strings.playlist_load_failed.to_owned());
                    self.sync_playlist_detail_error();
                }
            }
            return;
        }
        match self.try_send(
            ApiRequest::Playlist { uuid: uuid.clone() },
            PendingKind::PlaylistDetail { uuid: uuid.clone() },
        ) {
            Some(id) => self.playlist_detail_request = Some(id),
            None => {
                self.playlist_meta_error = Some(strings.playlist_load_failed.to_owned());
                self.sync_playlist_detail_error();
            }
        }
        match self.try_send(
            ApiRequest::PlaylistTracks {
                uuid: uuid.clone(),
                next: None,
            },
            PendingKind::PlaylistTracks {
                uuid: uuid.clone(),
                append: false,
            },
        ) {
            Some(id) => self.playlist_tracks_request = Some(id),
            None => {
                self.playlist_detail.loading = false;
                self.playlist_tracks_error = Some(strings.playlist_load_failed.to_owned());
                self.sync_playlist_detail_error();
            }
        }
        self.ensure_membership_loaded(LibraryTab::Playlists);
    }

    /// Requests the next page (`next` from the last [`PlaylistPage`]) with
    /// `append: true`. Guarded against duplicate clicks and missing cursors.
    /// Mix continuations are unsupported by `ApiRequest::MixTracks` (no cursor
    /// field), so they are a no-op instead of duplicating the first page.
    pub fn load_more_playlist_tracks(&mut self) {
        if self.playlist_detail.uuid.is_empty()
            || self.playlist_detail.kind == Some(PlaylistKind::Mix)
        {
            return;
        }
        if self.playlist_detail.loading
            || self.playlist_detail.loading_more
            || self.playlist_tracks_request.is_some()
            || self.playlist_move_request.is_some()
        {
            return;
        }
        let Some(next) = self.playlist_detail.next.clone() else {
            return;
        };
        let uuid = self.playlist_detail.uuid.clone();
        if self.playlist_tracks_is_stale(&uuid) {
            return;
        }
        let load_rev = self.playlist_tracks_rev(&uuid);
        match self.try_send(
            ApiRequest::PlaylistTracks {
                uuid: uuid.clone(),
                next: Some(next),
            },
            PendingKind::PlaylistTracks { uuid, append: true },
        ) {
            Some(id) => {
                self.playlist_tracks_request = Some(id);
                self.playlist_tracks_load_rev = load_rev;
                self.playlist_detail.loading_more = true;
                self.playlist_more_error = None;
                self.sync_playlist_detail_error();
            }
            None => {
                self.playlist_detail.loading_more = false;
                self.playlist_more_error = Some(
                    i18n::strings(self.lang)
                        .playlist_tracks_load_failed
                        .to_owned(),
                );
                self.sync_playlist_detail_error();
            }
        }
    }

    /// Re-fetches the first page of the currently open playlist, superseding
    /// any in-flight page request. Loaded tracks stay visible until the
    /// authoritative page lands; this is required after moves (the API only
    /// confirms a relative placement) and after uncertain mutations.
    fn refresh_open_playlist_tracks(&mut self, uuid: &str) {
        if self.playlist_detail.uuid != uuid || self.playlist_detail.kind == Some(PlaylistKind::Mix)
        {
            return;
        }
        self.playlist_tracks_request = None;
        let strings = i18n::strings(self.lang);
        match self.try_send(
            ApiRequest::PlaylistTracks {
                uuid: uuid.to_owned(),
                next: None,
            },
            PendingKind::PlaylistTracks {
                uuid: uuid.to_owned(),
                append: false,
            },
        ) {
            Some(id) => {
                self.playlist_tracks_request = Some(id);
                self.playlist_tracks_load_rev = self.playlist_tracks_rev(uuid);
                if self.playlist_detail.tracks.is_empty() {
                    self.playlist_detail.loading = true;
                } else {
                    self.playlist_detail.loading_more = true;
                }
                // A full refresh restarts pagination; metadata failures stay.
                self.playlist_tracks_error = None;
                self.playlist_more_error = None;
                self.sync_playlist_detail_error();
            }
            None => {
                self.playlist_detail.loading = false;
                self.playlist_detail.loading_more = false;
                self.playlist_tracks_error = Some(strings.playlist_tracks_load_failed.to_owned());
                self.sync_playlist_detail_error();
            }
        }
    }

    /// Re-fetches metadata for the open playlist (used to reconcile a rename
    /// or delete whose outcome was unknown).
    fn reload_open_playlist_metadata(&mut self, uuid: &str) {
        if self.playlist_detail.uuid != uuid || self.playlist_detail.kind == Some(PlaylistKind::Mix)
        {
            return;
        }
        self.playlist_detail_request = None;
        let strings = i18n::strings(self.lang);
        match self.try_send(
            ApiRequest::Playlist {
                uuid: uuid.to_owned(),
            },
            PendingKind::PlaylistDetail {
                uuid: uuid.to_owned(),
            },
        ) {
            Some(id) => self.playlist_detail_request = Some(id),
            None => {
                self.playlist_meta_error = Some(strings.playlist_load_failed.to_owned());
                self.sync_playlist_detail_error();
            }
        }
    }

    fn handle_playlist_detail_response(
        &mut self,
        id: RequestId,
        uuid: String,
        result: Result<ApiPayload, ApiError>,
    ) {
        if self.playlist_detail_request != Some(id) || self.playlist_detail.uuid != uuid {
            return;
        }
        self.playlist_detail_request = None;
        let strings = i18n::strings(self.lang);
        match result {
            Ok(ApiPayload::Playlist(playlist)) => {
                self.playlist_meta_error = None;
                self.apply_playlist_metadata(&playlist);
            }
            Ok(_) => {
                self.playlist_meta_error = Some(strings.playlist_load_failed.to_owned());
            }
            Err(err) => {
                tracing::debug!(reason = %err, "no se pudo cargar la playlist");
                self.playlist_meta_error = Some(strings.playlist_load_failed.to_owned());
            }
        }
        self.sync_playlist_detail_error();
    }

    fn apply_playlist_metadata(&mut self, playlist: &Playlist) {
        let uuid = self.playlist_detail.uuid.clone();
        if !playlist.title.trim().is_empty() {
            self.playlist_detail.title = playlist.title.clone();
            self.update_playlist_view_title(&uuid, &playlist.title);
        }
        if playlist.description.is_some() {
            self.playlist_detail.description = playlist.description.clone();
        }
        if playlist.cover.is_some() {
            self.playlist_detail.cover = playlist.cover.clone();
        }
        if let Some(count) = playlist.number_of_tracks
            && self.playlist_detail.tracks.is_empty()
        {
            self.playlist_detail.total = count;
        }
    }

    fn handle_playlist_tracks_response(
        &mut self,
        id: RequestId,
        uuid: String,
        append: bool,
        result: Result<ApiPayload, ApiError>,
    ) {
        if self.playlist_tracks_request != Some(id) || self.playlist_detail.uuid != uuid {
            return;
        }
        self.playlist_tracks_request = None;
        if self.playlist_tracks_rev(&uuid) != self.playlist_tracks_load_rev {
            tracing::debug!(
                "respuesta de pistas de playlist obsoleta tras una mutación; se descarta y se recarga"
            );
            self.refresh_open_playlist_tracks(&uuid);
            return;
        }
        let strings = i18n::strings(self.lang);
        match result {
            Ok(ApiPayload::PlaylistPage(page)) => self.apply_playlist_page(page, append),
            Ok(_) => self.set_playlist_tracks_error(append, strings.playlist_tracks_load_failed),
            Err(err) => {
                tracing::debug!(reason = %err, "no se pudieron cargar las pistas de la playlist");
                self.set_playlist_tracks_error(append, strings.playlist_tracks_load_failed);
            }
        }
    }

    fn handle_mix_tracks_response(
        &mut self,
        id: RequestId,
        mix_id: String,
        append: bool,
        result: Result<ApiPayload, ApiError>,
    ) {
        if self.playlist_tracks_request != Some(id)
            || self.playlist_detail.uuid != mix_id
            || self.playlist_detail.kind != Some(PlaylistKind::Mix)
        {
            return;
        }
        self.playlist_tracks_request = None;
        if self.playlist_tracks_rev(&mix_id) != self.playlist_tracks_load_rev {
            tracing::debug!(
                "respuesta de pistas de mix obsoleta tras una mutación; se descarta y se recarga"
            );
            self.refresh_open_playlist_tracks(&mix_id);
            return;
        }
        let strings = i18n::strings(self.lang);
        match result {
            Ok(ApiPayload::PlaylistPage(page)) => self.apply_playlist_page(page, append),
            Ok(_) => self.set_playlist_tracks_error(append, strings.playlist_load_failed),
            Err(err) => {
                tracing::debug!(reason = %err, "no se pudieron cargar las pistas del mix");
                self.set_playlist_tracks_error(append, strings.playlist_load_failed);
            }
        }
    }

    fn apply_playlist_page(&mut self, page: PlaylistPage, append: bool) {
        let detail = &mut self.playlist_detail;
        if append {
            detail.tracks.extend(page.tracks);
            // Continuation pages may fall back to counting only that page's
            // items when the response omits the playlist total; never shrink
            // the known total because of that.
            detail.total = detail.total.max(page.total).max(detail.tracks.len() as u32);
        } else {
            detail.tracks = page.tracks;
            detail.total = page.total;
        }
        detail.next = page.next;
        if page.description.is_some() {
            detail.description = page.description;
        }
        if page.cover.is_some() {
            detail.cover = page.cover;
        }
        let detail_uuid = detail.uuid.clone();
        detail.loading = false;
        detail.loading_more = false;
        if append {
            // Loading a continuation page clears only the load-more error;
            // metadata/first-page failures keep their Retry path.
            self.playlist_more_error = None;
        } else {
            // A complete first page/refresh owns the tracks + pagination
            // errors and clears the stale post-edit block; a metadata failure
            // stays visible.
            self.playlist_tracks_error = None;
            self.playlist_more_error = None;
            self.clear_playlist_tracks_stale(&detail_uuid);
        }
        self.sync_playlist_detail_error();
    }

    fn set_playlist_tracks_error(&mut self, append: bool, message: &str) {
        let detail = &mut self.playlist_detail;
        detail.loading = false;
        detail.loading_more = false;
        if append {
            self.playlist_more_error = Some(message.to_owned());
        } else {
            self.playlist_tracks_error = Some(message.to_owned());
        }
        self.sync_playlist_detail_error();
    }

    /// Trims `name`; creates the playlist, refreshes user playlists + owned ids
    /// and then either adds `then_add_track` (picker flow, stays on the current
    /// view) or opens the new playlist. Empty names are rejected locally.
    pub fn create_playlist(&mut self, name: String, then_add_track: Option<u64>) {
        let strings = i18n::strings(self.lang);
        let name = name.trim().to_owned();
        if name.is_empty() {
            self.toast(ToastLevel::Error, strings.playlist_name_required);
            return;
        }
        let picker_flow = then_add_track.is_some();
        if picker_flow {
            self.playlist_picker.open = false;
            self.playlist_picker.busy = true;
            self.playlist_picker.new_name.clear();
            self.playlist_picker.track_id = None;
        }
        match self.try_send(
            ApiRequest::CreatePlaylist { name: name.clone() },
            PendingKind::CreatePlaylist {
                name,
                then_add_track,
            },
        ) {
            Some(id) => {
                if picker_flow {
                    self.playlist_picker_request = Some(id);
                }
                self.bump_playlist_mutation_rev();
            }
            None => {
                if picker_flow && self.playlist_picker_request.is_none() {
                    self.playlist_picker.busy = false;
                }
                self.toast(ToastLevel::Error, strings.playlist_create_failed);
            }
        }
    }

    fn clear_picker_busy_if(&mut self, id: RequestId) -> bool {
        if self.playlist_picker_request == Some(id) {
            self.playlist_picker_request = None;
            self.playlist_picker.busy = false;
            true
        } else {
            false
        }
    }

    fn handle_create_playlist_response(
        &mut self,
        id: RequestId,
        then_add_track: Option<u64>,
        result: Result<ApiPayload, ApiError>,
    ) {
        self.bump_playlist_mutation_rev();
        let strings = i18n::strings(self.lang);
        match result {
            Ok(ApiPayload::Playlist(playlist)) => {
                self.clear_picker_busy_if(id);
                self.toast(ToastLevel::Success, strings.playlist_created);
                self.retry_library_tab(LibraryTab::Playlists);
                match then_add_track {
                    Some(track_id) => {
                        // Picker flow: add the track to the new playlist and
                        // stay on the current view; the add result toasts.
                        // Only busy/request state belongs to this chain: a
                        // picker reopened meanwhile for another track keeps
                        // its open state, selected track and draft intact.
                        self.playlist_picker.busy = true;
                        self.dispatch_add_to_playlist(playlist.uuid, track_id, true);
                    }
                    None => {
                        self.open_playlist(playlist.uuid, PlaylistKind::Yours, playlist.title);
                    }
                }
            }
            Ok(_) => self.handle_create_playlist_unknown(id, then_add_track),
            Err(err) if mutation_outcome_unknown(&err) => {
                tracing::warn!(
                    reason = %err,
                    "resultado incierto al crear una playlist; recargando playlists"
                );
                self.handle_create_playlist_unknown(id, then_add_track);
            }
            Err(_) => {
                self.clear_picker_busy_if(id);
                self.toast(ToastLevel::Error, strings.playlist_create_failed);
            }
        }
    }

    fn handle_create_playlist_unknown(&mut self, id: RequestId, then_add_track: Option<u64>) {
        let _ = then_add_track;
        // Keep picker state untouched beyond busy: if the user reopened the
        // picker for another track while this creation was pending, that
        // selection/draft stays intact and becomes usable once busy clears.
        self.clear_picker_busy_if(id);
        self.toast(
            ToastLevel::Error,
            i18n::strings(self.lang).playlist_unconfirmed,
        );
        // Recover the authoritative playlists instead of retrying blindly.
        self.retry_library_tab(LibraryTab::Playlists);
    }

    /// Renames a playlist (trimmed; empty names are rejected locally). On
    /// success updates the collection, open detail and view title; on an
    /// uncertain outcome reloads playlists and refreshes the open detail.
    pub fn rename_playlist(&mut self, uuid: String, name: String) {
        let strings = i18n::strings(self.lang);
        let name = name.trim().to_owned();
        if name.is_empty() {
            self.toast(ToastLevel::Error, strings.playlist_name_required);
            return;
        }
        if self.playlist_is_mix(&uuid) || !self.playlist_owned_by_user(&uuid) {
            self.toast(ToastLevel::Error, strings.playlist_rename_failed);
            return;
        }
        match self.try_send(
            ApiRequest::RenamePlaylist {
                uuid: uuid.clone(),
                name: name.clone(),
            },
            PendingKind::RenamePlaylist { uuid, name },
        ) {
            Some(_) => self.bump_playlist_mutation_rev(),
            None => self.toast(ToastLevel::Error, strings.playlist_rename_failed),
        }
    }

    fn handle_rename_playlist_response(
        &mut self,
        uuid: String,
        name: String,
        result: Result<ApiPayload, ApiError>,
    ) {
        self.bump_playlist_mutation_rev();
        let strings = i18n::strings(self.lang);
        match result {
            Ok(ApiPayload::Unit) => {
                if let Some(playlist) = self
                    .library
                    .playlists
                    .iter_mut()
                    .find(|playlist| playlist.uuid == uuid)
                {
                    playlist.title = name.clone();
                }
                let detail_matches = self.playlist_detail.uuid == uuid;
                if detail_matches {
                    self.playlist_detail.title = name.clone();
                }
                self.update_playlist_view_title(&uuid, &name);
                if self
                    .playlist_dialogs
                    .rename
                    .as_ref()
                    .is_some_and(|dialog| dialog.uuid == uuid)
                {
                    self.playlist_dialogs.rename = None;
                }
                self.toast(ToastLevel::Success, strings.playlist_renamed);
                if detail_matches {
                    // Replace the pre-rename metadata request with a fresh one:
                    // the old response (old title, description, cover) is
                    // ignored while non-title fields are still fetched.
                    self.reload_open_playlist_metadata(&uuid);
                }
            }
            Ok(_) => self.handle_rename_playlist_unknown(&uuid),
            Err(err) if mutation_outcome_unknown(&err) => {
                tracing::warn!(
                    reason = %err,
                    "resultado incierto al renombrar una playlist; recargando"
                );
                self.handle_rename_playlist_unknown(&uuid);
            }
            Err(_) => {
                self.toast(ToastLevel::Error, strings.playlist_rename_failed);
            }
        }
    }

    fn handle_rename_playlist_unknown(&mut self, uuid: &str) {
        self.toast(
            ToastLevel::Error,
            i18n::strings(self.lang).playlist_unconfirmed,
        );
        self.retry_library_tab(LibraryTab::Playlists);
        self.reload_open_playlist_metadata(uuid);
    }

    /// Deletes a playlist. After success returns to the Playlists view, clears
    /// the detail if it matched, removes collection entries locally, toasts and
    /// reloads playlists/owned ids. Outcome-unknown errors schedule an
    /// authoritative reconciliation instead of assuming deletion.
    pub fn delete_playlist(&mut self, uuid: String) {
        let strings = i18n::strings(self.lang);
        if self.pending.values().any(
            |kind| matches!(kind, PendingKind::DeletePlaylist { uuid: pending } if *pending == uuid),
        ) {
            return;
        }
        if self.playlist_is_mix(&uuid) || !self.playlist_owned_by_user(&uuid) {
            self.toast(ToastLevel::Error, strings.playlist_delete_failed);
            return;
        }
        match self.try_send(
            ApiRequest::DeletePlaylist { uuid: uuid.clone() },
            PendingKind::DeletePlaylist { uuid },
        ) {
            Some(_) => self.bump_playlist_mutation_rev(),
            None => self.toast(ToastLevel::Error, strings.playlist_delete_failed),
        }
    }

    fn handle_delete_playlist_response(
        &mut self,
        uuid: String,
        result: Result<ApiPayload, ApiError>,
    ) {
        self.bump_playlist_mutation_rev();
        let strings = i18n::strings(self.lang);
        match result {
            Ok(ApiPayload::Unit) => {
                self.library.playlists.retain(|p| p.uuid != uuid);
                self.library.owned_ids.remove(&uuid);
                self.playlist_delete_unconfirmed.remove(&uuid);
                self.finish_confirmed_playlist_delete(&uuid);
                self.retry_library_tab(LibraryTab::Playlists);
                self.toast(ToastLevel::Success, strings.playlist_deleted);
            }
            Ok(_) => self.handle_delete_playlist_unknown(&uuid),
            Err(err) if mutation_outcome_unknown(&err) => {
                tracing::warn!(
                    reason = %err,
                    "resultado incierto al borrar una playlist; recargando"
                );
                self.handle_delete_playlist_unknown(&uuid);
            }
            Err(_) => {
                self.toast(ToastLevel::Error, strings.playlist_delete_failed);
            }
        }
    }

    fn handle_delete_playlist_unknown(&mut self, uuid: &str) {
        self.playlist_delete_unconfirmed.insert(uuid.to_owned());
        self.toast(
            ToastLevel::Error,
            i18n::strings(self.lang).playlist_unconfirmed,
        );
        // Reload authoritative playlists; also refresh the open detail so it
        // cannot keep showing a deleted playlist's stale tracks.
        self.retry_library_tab(LibraryTab::Playlists);
        self.reload_open_playlist_metadata(uuid);
        self.refresh_open_playlist_tracks(uuid);
    }

    /// Clears local detail/dialog/navigation references after a confirmed
    /// deletion and leaves the detail view for `View::Playlists`.
    fn finish_confirmed_playlist_delete(&mut self, uuid: &str) {
        if self.playlist_detail.uuid == uuid {
            self.playlist_detail = PlaylistDetailState::default();
            self.playlist_detail_request = None;
            self.playlist_tracks_request = None;
            self.playlist_meta_error = None;
            self.playlist_tracks_error = None;
            self.playlist_more_error = None;
            self.playlist_tracks_load_rev = 0;
        }
        if self
            .playlist_move_request
            .as_ref()
            .is_some_and(|(_, pending_uuid)| pending_uuid == uuid)
        {
            self.playlist_move_request = None;
        }
        self.playlist_tracks_revs.remove(uuid);
        self.playlist_tracks_stale.remove(uuid);
        if self
            .playlist_dialogs
            .delete
            .as_ref()
            .is_some_and(|dialog| dialog.uuid == uuid)
        {
            self.playlist_dialogs.delete = None;
        }
        if self
            .playlist_dialogs
            .rename
            .as_ref()
            .is_some_and(|dialog| dialog.uuid == uuid)
        {
            self.playlist_dialogs.rename = None;
        }
        self.remove_playlist_from_nav_stack(uuid);
        if matches!(&self.view, View::Playlist { uuid: current, .. } if current == uuid) {
            // Deleting the playlist being viewed returns to the Playlists list
            // while preserving unrelated navigation history: if Playlists is
            // already the previous entry, pop it instead of duplicating it;
            // otherwise keep the stack as-is so Back still reaches the view
            // the playlist was opened from (Home, Library, Search, ...).
            if self.nav_stack.last() == Some(&View::Playlists) {
                self.nav_stack.pop();
            }
            self.view = View::Playlists;
            self.on_view_entered();
        }
    }

    /// Reconciles outcome-unknown deletes once authoritative playlists and
    /// ownership ids are loaded again. Each uncertain playlist is settled
    /// independently: absence from both lists confirms deletion (cleanup,
    /// history removal, toast); presence clears only its uncertainty.
    fn reconcile_unconfirmed_delete(&mut self) {
        if self.playlist_delete_unconfirmed.is_empty() {
            return;
        }
        let index = LibraryTab::Playlists.index();
        if self.library.loading[index]
            || !self.library.loaded[index]
            || !self.library.owned_ids_loaded
        {
            return;
        }
        let uncertain: Vec<String> = self.playlist_delete_unconfirmed.iter().cloned().collect();
        let mut confirmed = Vec::new();
        let mut still_existing = Vec::new();
        for uuid in uncertain {
            self.playlist_delete_unconfirmed.remove(&uuid);
            let still_exists = self.library.playlists.iter().any(|p| p.uuid == uuid)
                || self.library.owned_ids.contains(&uuid);
            if still_exists {
                still_existing.push(uuid);
            } else {
                confirmed.push(uuid);
            }
        }
        if !confirmed.is_empty() {
            for uuid in &confirmed {
                self.library.playlists.retain(|p| p.uuid != *uuid);
                self.library.owned_ids.remove(uuid);
            }
            for uuid in &confirmed {
                self.finish_confirmed_playlist_delete(uuid);
            }
            self.toast(
                ToastLevel::Success,
                i18n::strings(self.lang).playlist_deleted,
            );
        }
        // A fresh authoritative snapshot still containing a UUID resolves its
        // uncertainty: clear the temporary warning/stale block so the retained
        // detail and list are usable again.
        if !still_existing.is_empty() {
            let unconfirmed = i18n::strings(self.lang).playlist_unconfirmed.to_owned();
            let index = LibraryTab::Playlists.index();
            if self.library.errors[index].as_deref() == Some(unconfirmed.as_str()) {
                self.library.errors[index] = None;
            }
            for uuid in &still_existing {
                if self.playlist_detail.uuid == *uuid {
                    if self.playlist_meta_error.as_deref() == Some(unconfirmed.as_str()) {
                        self.playlist_meta_error = None;
                        self.sync_playlist_detail_error();
                    }
                    self.clear_playlist_tracks_stale(uuid);
                }
            }
        }
    }

    fn remove_playlist_from_nav_stack(&mut self, uuid: &str) {
        self.nav_stack
            .retain(|view| !matches!(view, View::Playlist { uuid: id, .. } if id == uuid));
    }

    /// True when `uuid` is known to be owned by the signed-in user (owned ids
    /// snapshot, view kind, or open detail state). Used to guard App-boundary
    /// rename/delete/save calls against non-owned targets.
    fn playlist_owned_by_user(&self, uuid: &str) -> bool {
        self.library.owned_ids.contains(uuid)
            || matches!(
                &self.view,
                View::Playlist {
                    uuid: current,
                    kind: PlaylistKind::Yours,
                    ..
                } if current == uuid
            )
            || (self.playlist_detail.uuid == uuid
                && (self.playlist_detail.owned
                    || self.playlist_detail.kind == Some(PlaylistKind::Yours)))
    }

    /// True when `uuid` addresses a Mix (from the view, open detail or loaded
    /// collection entry). Mixes never accept rename/delete/save mutations.
    fn playlist_is_mix(&self, uuid: &str) -> bool {
        matches!(
            &self.view,
            View::Playlist {
                uuid: current,
                kind: PlaylistKind::Mix,
                ..
            } if current == uuid
        ) || (self.playlist_detail.uuid == uuid
            && self.playlist_detail.kind == Some(PlaylistKind::Mix))
            || self.library.playlists.iter().any(|playlist| {
                playlist.uuid == uuid && playlist.kind(&self.library.owned_ids) == PlaylistKind::Mix
            })
    }

    fn update_playlist_view_title(&mut self, uuid: &str, title: &str) {
        if let View::Playlist {
            uuid: current,
            title: current_title,
            ..
        } = &mut self.view
            && current == uuid
        {
            *current_title = title.to_owned();
        }
        for view in &mut self.nav_stack {
            if let View::Playlist {
                uuid: current,
                title: current_title,
                ..
            } = view
                && current == uuid
            {
                *current_title = title.to_owned();
            }
        }
    }

    /// Refreshes `saved`/`owned` (and renamed/authoritative title/cover when
    /// the collection is loaded) on the open non-mix detail from library state.
    fn sync_playlist_detail_membership(&mut self) {
        if self.playlist_detail.uuid.is_empty()
            || self.playlist_detail.kind == Some(PlaylistKind::Mix)
        {
            return;
        }
        let uuid = self.playlist_detail.uuid.clone();
        if self.library.owned_ids_loaded {
            self.playlist_detail.owned = self.playlist_detail.kind == Some(PlaylistKind::Yours)
                || self.library.owned_ids.contains(&uuid);
        }
        if self.playlists_collection_loaded || self.library.loaded[LibraryTab::Playlists.index()] {
            let found = self
                .library
                .playlists
                .iter()
                .find(|playlist| playlist.uuid == uuid)
                .cloned();
            self.playlist_detail.saved = found.is_some();
            if let Some(playlist) = found {
                if !playlist.title.trim().is_empty() {
                    self.playlist_detail.title = playlist.title.clone();
                    self.update_playlist_view_title(&uuid, &playlist.title);
                }
                if playlist.cover.is_some() {
                    self.playlist_detail.cover = playlist.cover.clone();
                }
                if self.playlist_detail.description.is_none() {
                    self.playlist_detail.description = playlist.description.clone();
                }
                if self.playlist_detail.tracks.is_empty()
                    && let Some(count) = playlist.number_of_tracks
                {
                    self.playlist_detail.total = count;
                }
            }
        }
    }

    /// Adds `track_id` to playlist `uuid`. When the picker triggered the call
    /// it closes immediately and `playlist_picker.busy` stays set until the
    /// outcome settles.
    pub fn add_track_to_playlist(&mut self, uuid: String, track_id: u64) {
        let picker_flow =
            self.playlist_picker.open && self.playlist_picker.track_id == Some(track_id);
        if picker_flow {
            self.playlist_picker.open = false;
            self.playlist_picker.busy = true;
            self.playlist_picker.new_name.clear();
            self.playlist_picker.track_id = None;
        }
        self.dispatch_add_to_playlist(uuid, track_id, picker_flow);
    }

    fn dispatch_add_to_playlist(&mut self, uuid: String, track_id: u64, picker_flow: bool) {
        let strings = i18n::strings(self.lang);
        let target_uuid = uuid.clone();
        match self.try_send(
            ApiRequest::AddToPlaylist {
                uuid: uuid.clone(),
                track_id,
            },
            PendingKind::AddToPlaylist { uuid, track_id },
        ) {
            Some(id) => {
                if picker_flow {
                    self.playlist_picker_request = Some(id);
                }
                self.bump_playlist_mutation_rev();
                self.bump_playlist_tracks_rev(&target_uuid);
            }
            None => {
                if picker_flow && self.playlist_picker_request.is_none() {
                    self.playlist_picker.busy = false;
                }
                self.toast(ToastLevel::Error, strings.playlist_add_failed);
            }
        }
    }

    fn handle_add_to_playlist_response(
        &mut self,
        id: RequestId,
        uuid: String,
        track_id: u64,
        result: Result<ApiPayload, ApiError>,
    ) {
        let _ = track_id;
        self.bump_playlist_mutation_rev();
        self.bump_playlist_tracks_rev(&uuid);
        let strings = i18n::strings(self.lang);
        self.clear_picker_busy_if(id);
        match result {
            Ok(ApiPayload::AddOutcome(AddOutcome::Added { .. })) => {
                self.toast(ToastLevel::Success, strings.playlist_added);
                if let Some(playlist) = self
                    .library
                    .playlists
                    .iter_mut()
                    .find(|playlist| playlist.uuid == uuid)
                    && let Some(count) = playlist.number_of_tracks.as_mut()
                {
                    *count = count.saturating_add(1);
                }
                if self.playlist_detail.uuid == uuid {
                    self.mark_playlist_tracks_stale(&uuid);
                    self.refresh_open_playlist_tracks(&uuid);
                }
            }
            Ok(ApiPayload::AddOutcome(AddOutcome::Skipped { reason })) => {
                let text = strings.playlist_skipped.replace("{reason}", &reason);
                self.toast(ToastLevel::Info, text);
            }
            Ok(_) => self.handle_add_to_playlist_unknown(&uuid),
            Err(err) if mutation_outcome_unknown(&err) => {
                tracing::warn!(
                    reason = %err,
                    "resultado incierto al añadir una pista; recargando"
                );
                self.handle_add_to_playlist_unknown(&uuid);
            }
            Err(_) => {
                self.toast(ToastLevel::Error, strings.playlist_add_failed);
            }
        }
    }

    fn handle_add_to_playlist_unknown(&mut self, uuid: &str) {
        self.toast(
            ToastLevel::Error,
            i18n::strings(self.lang).playlist_unconfirmed,
        );
        self.retry_library_tab(LibraryTab::Playlists);
        if self.playlist_detail.uuid == uuid {
            self.mark_playlist_tracks_stale(uuid);
        }
        self.refresh_open_playlist_tracks(uuid);
    }

    /// Removes `track` from playlist `uuid`. Requires `track.playlist_item_id`;
    /// a missing item id toasts a localized error and sends nothing. On success
    /// removes the matching occurrence from the open detail and decrements its
    /// total.
    pub fn remove_track_from_playlist(&mut self, uuid: String, track: &Track) {
        let strings = i18n::strings(self.lang);
        let Some(item_id) = track
            .playlist_item_id
            .clone()
            .filter(|item| !item.trim().is_empty())
        else {
            self.toast(ToastLevel::Error, strings.playlist_remove_missing_item);
            return;
        };
        let track_id = track.id;
        let target_uuid = uuid.clone();
        match self.try_send(
            ApiRequest::RemoveFromPlaylist {
                uuid: uuid.clone(),
                track_id,
                item_id: item_id.clone(),
            },
            PendingKind::RemoveFromPlaylist {
                uuid,
                track_id,
                item_id,
            },
        ) {
            Some(_) => {
                self.bump_playlist_mutation_rev();
                self.bump_playlist_tracks_rev(&target_uuid);
            }
            None => self.toast(ToastLevel::Error, strings.playlist_remove_failed),
        }
    }

    fn handle_remove_from_playlist_response(
        &mut self,
        uuid: String,
        _track_id: u64,
        item_id: String,
        result: Result<ApiPayload, ApiError>,
    ) {
        self.bump_playlist_mutation_rev();
        self.bump_playlist_tracks_rev(&uuid);
        let strings = i18n::strings(self.lang);
        match result {
            Ok(ApiPayload::Unit) => {
                if self.playlist_detail.uuid == uuid {
                    self.mark_playlist_tracks_stale(&uuid);
                    // Remove only the exact entry (item id), never another
                    // occurrence of the same track id. If the target row is
                    // absent the retained snapshot (and its total) stays
                    // consistent; the authoritative refresh reconciles it.
                    if let Some(position) = self.playlist_detail.tracks.iter().position(|track| {
                        track.playlist_item_id.as_deref() == Some(item_id.as_str())
                    }) {
                        self.playlist_detail.tracks.remove(position);
                        self.playlist_detail.total = self
                            .playlist_detail
                            .total
                            .saturating_sub(1)
                            .max(self.playlist_detail.tracks.len() as u32);
                    }
                }
                if let Some(playlist) = self
                    .library
                    .playlists
                    .iter_mut()
                    .find(|playlist| playlist.uuid == uuid)
                    && let Some(count) = playlist.number_of_tracks.as_mut()
                {
                    *count = count.saturating_sub(1);
                }
                self.toast(ToastLevel::Success, strings.playlist_track_removed);
                // Reconcile against the authoritative list (covers concurrent
                // edits and entries outside the loaded page).
                self.refresh_open_playlist_tracks(&uuid);
            }
            Ok(_) => self.handle_remove_from_playlist_unknown(&uuid),
            Err(err) if mutation_outcome_unknown(&err) => {
                tracing::warn!(
                    reason = %err,
                    "resultado incierto al quitar una pista; recargando"
                );
                self.handle_remove_from_playlist_unknown(&uuid);
            }
            Err(_) => {
                self.toast(ToastLevel::Error, strings.playlist_remove_failed);
                self.refresh_open_playlist_tracks(&uuid);
            }
        }
    }

    fn handle_remove_from_playlist_unknown(&mut self, uuid: &str) {
        self.toast(
            ToastLevel::Error,
            i18n::strings(self.lang).playlist_unconfirmed,
        );
        self.retry_library_tab(LibraryTab::Playlists);
        if self.playlist_detail.uuid == uuid {
            self.mark_playlist_tracks_stale(uuid);
        }
        self.refresh_open_playlist_tracks(uuid);
    }

    /// Moves the track at `index` one step using [`crate::ui::playlists::move_targets`].
    /// Only one move may be in flight, and no move starts while a tracks page
    /// is loading/refreshing. Success only confirms a relative placement, so
    /// the handler always re-fetches the authoritative order.
    pub fn move_playlist_track(&mut self, uuid: String, index: usize, up: bool) {
        if self.playlist_detail.uuid != uuid
            || self.playlist_move_busy()
            || self.playlist_tracks_is_stale(&uuid)
        {
            return;
        }
        let track_count = self.playlist_detail.tracks.len();
        let Some(track) = self.playlist_detail.tracks.get(index) else {
            return;
        };
        // With a continuation page pending the loaded tracks are only a prefix:
        // moving down from the second-to-last loaded row would map its missing
        // anchor to `None`, which Tidal interprets as the true playlist end.
        // Refuse that boundary move until the playlist is known complete.
        if !up && self.playlist_detail.next.is_some() && index + 2 >= track_count {
            return;
        }
        let track_id = track.id;
        let Some((item_id, before_item_id)) =
            crate::ui::playlists::move_targets(&self.playlist_detail.tracks, index, up)
        else {
            return;
        };
        let strings = i18n::strings(self.lang);
        let target_uuid = uuid.clone();
        match self.try_send(
            ApiRequest::MovePlaylistItem {
                uuid: uuid.clone(),
                track_id,
                item_id: item_id.clone(),
                before_item_id: before_item_id.clone(),
            },
            PendingKind::MovePlaylistItem {
                uuid,
                track_id,
                item_id,
                before_item_id,
            },
        ) {
            Some(id) => {
                self.playlist_move_request = Some((id, target_uuid.clone()));
                self.bump_playlist_mutation_rev();
                self.bump_playlist_tracks_rev(&target_uuid);
            }
            None => self.toast(ToastLevel::Error, strings.playlist_move_failed),
        }
    }

    fn handle_move_playlist_response(
        &mut self,
        id: RequestId,
        uuid: String,
        result: Result<ApiPayload, ApiError>,
    ) {
        let active = self
            .playlist_move_request
            .as_ref()
            .is_some_and(|(pending_id, pending_uuid)| *pending_id == id && pending_uuid == &uuid);
        if !active {
            return;
        }
        self.bump_playlist_mutation_rev();
        self.bump_playlist_tracks_rev(&uuid);
        self.playlist_move_request = None;
        if self.playlist_detail.uuid != uuid {
            return;
        }
        // The retained order is pre-edit until the authoritative refresh
        // succeeds: block playback/queue consumers meanwhile and across
        // refresh failures.
        self.mark_playlist_tracks_stale(&uuid);
        let strings = i18n::strings(self.lang);
        match result {
            Ok(ApiPayload::Unit) => {
                // Success confirms only the relative placement against Tidal's
                // current order: always re-fetch and display the authoritative
                // order instead of assuming the local snapshot was applied.
                self.refresh_open_playlist_tracks(&uuid);
            }
            Ok(_) => {
                self.toast(ToastLevel::Error, strings.playlist_unconfirmed);
                self.retry_library_tab(LibraryTab::Playlists);
                self.refresh_open_playlist_tracks(&uuid);
            }
            Err(err) if mutation_outcome_unknown(&err) => {
                tracing::warn!(
                    reason = %err,
                    "resultado incierto al mover una pista; recargando"
                );
                self.toast(ToastLevel::Error, strings.playlist_unconfirmed);
                self.retry_library_tab(LibraryTab::Playlists);
                self.refresh_open_playlist_tracks(&uuid);
            }
            Err(_) => {
                self.toast(ToastLevel::Error, strings.playlist_move_failed);
                self.refresh_open_playlist_tracks(&uuid);
            }
        }
    }

    /// Saves (`saved == true`) or unsaves a non-owned playlist in the user's
    /// collection. Success updates the open detail and reloads the library
    /// playlists; uncertain outcomes reload instead of blindly reverting.
    pub fn set_playlist_saved(&mut self, uuid: String, saved: bool) {
        let strings = i18n::strings(self.lang);
        if self.playlist_is_mix(&uuid) || self.playlist_owned_by_user(&uuid) {
            self.toast(ToastLevel::Error, strings.playlist_save_failed);
            return;
        }
        // One save/unsave per playlist at a time: a second request could be
        // committed out of order (e.g., DELETE then POST) by the worker.
        if self.pending.values().any(
            |kind| matches!(kind, PendingKind::SetPlaylistSaved { uuid: pending, .. } if *pending == uuid),
        ) {
            return;
        }
        match self.try_send(
            ApiRequest::SetPlaylistSaved {
                uuid: uuid.clone(),
                saved,
            },
            PendingKind::SetPlaylistSaved { uuid, saved },
        ) {
            Some(_) => self.bump_playlist_mutation_rev(),
            None => self.toast(ToastLevel::Error, strings.playlist_save_failed),
        }
    }

    fn handle_set_playlist_saved_response(
        &mut self,
        uuid: String,
        saved: bool,
        result: Result<ApiPayload, ApiError>,
    ) {
        self.bump_playlist_mutation_rev();
        let strings = i18n::strings(self.lang);
        match result {
            Ok(ApiPayload::Unit) => {
                if self.playlist_detail.uuid == uuid {
                    self.playlist_detail.saved = saved;
                }
                if saved {
                    self.toast(ToastLevel::Success, strings.playlist_saved_toast);
                } else {
                    self.library
                        .playlists
                        .retain(|playlist| playlist.uuid != uuid);
                    self.toast(ToastLevel::Success, strings.playlist_unsaved_toast);
                }
                self.retry_library_tab(LibraryTab::Playlists);
            }
            Ok(_) => self.handle_set_playlist_saved_unknown(&uuid),
            Err(err) if mutation_outcome_unknown(&err) => {
                tracing::warn!(
                    reason = %err,
                    "resultado incierto al guardar una playlist; recargando"
                );
                self.handle_set_playlist_saved_unknown(&uuid);
            }
            Err(_) => {
                self.toast(ToastLevel::Error, strings.playlist_save_failed);
            }
        }
    }

    fn handle_set_playlist_saved_unknown(&mut self, uuid: &str) {
        let _ = uuid;
        self.toast(
            ToastLevel::Error,
            i18n::strings(self.lang).playlist_unconfirmed,
        );
        // Do not assume either outcome; the authoritative collection reload
        // drives `saved` through `sync_playlist_detail_membership`.
        self.retry_library_tab(LibraryTab::Playlists);
    }

    /// Consumes `pending_add_to_playlist` once per frame (called at frame
    /// start): opens the picker for that track and clears the pending slot.
    pub fn consume_pending_add_to_playlist(&mut self) {
        if let Some(track_id) = self.pending_add_to_playlist.take() {
            self.playlist_picker.open = true;
            self.playlist_picker.track_id = Some(track_id);
            self.playlist_picker.new_name.clear();
            self.playlist_picker.busy = self.playlist_picker_request.is_some();
        }
    }

    /// Closes the picker without dispatching anything (Cancel/Esc/backdrop).
    /// Closing always hides the modal and clears its draft/track, even while a
    /// previous picker request is still in flight; `busy` stays bound to that
    /// request until its response settles.
    pub fn close_playlist_picker(&mut self) {
        self.playlist_picker.open = false;
        self.playlist_picker.new_name.clear();
        self.playlist_picker.track_id = None;
        if self.playlist_picker_request.is_none() {
            self.playlist_picker.busy = false;
        }
    }

    pub fn open_create_playlist_dialog(&mut self) {
        self.playlist_dialogs.create_open = true;
        self.playlist_dialogs.create_name.clear();
        self.playlist_dialogs.create_focus = true;
    }

    pub fn close_create_playlist_dialog(&mut self) {
        self.playlist_dialogs.create_open = false;
        self.playlist_dialogs.create_name.clear();
        self.playlist_dialogs.create_focus = false;
    }

    pub fn open_rename_playlist_dialog(&mut self, uuid: &str, title: &str) {
        self.playlist_dialogs.rename = Some(PlaylistRenameDialog {
            uuid: uuid.to_owned(),
            name: title.to_owned(),
        });
    }

    pub fn close_rename_playlist_dialog(&mut self) {
        self.playlist_dialogs.rename = None;
    }

    pub fn open_delete_playlist_dialog(&mut self, uuid: &str, title: &str) {
        self.playlist_dialogs.delete = Some(PlaylistDeleteDialog {
            uuid: uuid.to_owned(),
            title: title.to_owned(),
        });
    }

    pub fn close_delete_playlist_dialog(&mut self) {
        self.playlist_dialogs.delete = None;
    }

    // -----------------------------------------------------------------
    // Library (favorites/follows)
    // -----------------------------------------------------------------

    /// Switches the shell to the Library view on `tab` and triggers any
    /// missing loads. Switching between Library tabs replaces the view without
    /// growing the back stack; entering Library from another view pushes it.
    pub fn open_library_tab(&mut self, tab: LibraryTab) {
        self.library.tab = tab;
        if matches!(self.view, View::Library(_)) {
            self.view = View::Library(tab);
            self.on_view_entered();
        } else {
            self.open_view(View::Library(tab));
        }
    }

    /// Sends the tab's request(s) if its data is neither loaded nor loading.
    pub fn load_library_tab(&mut self, tab: LibraryTab) {
        self.start_library_load(tab, false);
    }

    /// Explicit Retry: re-issues the tab's request(s) even after a failure.
    pub fn retry_library_tab(&mut self, tab: LibraryTab) {
        self.start_library_load(tab, true);
    }

    /// Returns the persisted sort key for `tab`.
    pub fn library_sort(&self, tab: LibraryTab) -> SortKey {
        match tab {
            LibraryTab::Tracks => self.config.prefs.sorts.tracks,
            LibraryTab::Albums => self.config.prefs.sorts.albums,
            LibraryTab::Artists => self.config.prefs.sorts.artists,
            LibraryTab::Playlists => self.config.prefs.sorts.playlists,
        }
    }

    /// Updates the tab's sort preference and persists it through the ordered,
    /// conditional preference writer (never overwrites a newer stored login).
    pub fn set_library_sort(&mut self, tab: LibraryTab, key: SortKey) {
        let slot = match tab {
            LibraryTab::Tracks => &mut self.config.prefs.sorts.tracks,
            LibraryTab::Albums => &mut self.config.prefs.sorts.albums,
            LibraryTab::Artists => &mut self.config.prefs.sorts.artists,
            LibraryTab::Playlists => &mut self.config.prefs.sorts.playlists,
        };
        if *slot != key {
            *slot = key;
            self.persist_prefs();
        }
    }

    pub fn is_track_favorite(&self, id: u64) -> bool {
        self.library.favorite_track_ids.contains(&id)
    }

    pub fn is_album_favorite(&self, id: u64) -> bool {
        self.library.favorite_album_ids.contains(&id)
    }

    pub fn is_artist_followed(&self, id: u64) -> bool {
        self.library.followed_artist_ids.contains(&id)
    }

    /// Optimistically updates the track favorite set and sends/queues the
    /// mutation through the per-entity coordinator.
    pub fn set_track_favorite(&mut self, track_id: u64, favorite: bool) {
        self.set_favorite_intent(FavoriteEntity::Track(track_id), favorite);
    }

    /// Optimistically updates the album favorite set and sends/queues the
    /// mutation through the per-entity coordinator.
    pub fn set_album_favorite(&mut self, album_id: u64, favorite: bool) {
        self.set_favorite_intent(FavoriteEntity::Album(album_id), favorite);
    }

    /// Optimistically updates the followed-artist set and sends/queues the
    /// mutation through the per-entity coordinator.
    pub fn set_artist_follow(&mut self, artist_id: u64, follow: bool) {
        self.set_favorite_intent(FavoriteEntity::Artist(artist_id), follow);
    }

    /// Applies the optimistic state immediately. When a request for the same
    /// entity is in flight or awaiting reconciliation, only the latest desired
    /// intent (`queued`) is updated; otherwise the request is dispatched with
    /// the previous optimistic value as the confirmed baseline.
    fn set_favorite_intent(&mut self, entity: FavoriteEntity, desired: bool) {
        let previous = entity.is_favorite(&self.library);
        entity.set_favorite(&mut self.library, desired);
        self.sync_artist_detail_following();
        if let Some(state) = self.favorite_mutations.get(&entity).copied() {
            if state.in_flight.is_some() || state.awaiting_reconcile {
                if let Some(mutation) = self.favorite_mutations.get_mut(&entity) {
                    mutation.queued = Some(desired);
                    // A user-initiated click starts a fresh bounded attempt budget.
                    mutation.reconcile_attempts = 0;
                }
                self.bump_library_mutation_rev(entity.tab());
                return;
            }
            self.favorite_mutations.remove(&entity);
        }
        self.dispatch_favorite_mutation(entity, desired, previous);
        self.maybe_start_deferred_reload(entity.tab());
    }

    /// True when the coordinator holds a pending optimistic addition for
    /// `entity` (in-flight, queued or awaiting reconciliation whose latest
    /// desired intent is `true`).
    fn has_pending_optimistic_true(&self, entity: FavoriteEntity) -> bool {
        self.favorite_mutations
            .get(&entity)
            .is_some_and(|state| state.latest_desired())
    }

    /// Dispatches one favorite/follow request. When the worker channel is
    /// closed the request is an unsent definite failure: settle against the
    /// `confirmed` baseline, toast, reconcile rows and leave no in-flight
    /// entry behind.
    fn dispatch_favorite_mutation(
        &mut self,
        entity: FavoriteEntity,
        desired: bool,
        confirmed: bool,
    ) {
        self.dispatch_favorite_mutation_with_attempts(entity, desired, confirmed, 0);
    }

    fn dispatch_favorite_mutation_with_attempts(
        &mut self,
        entity: FavoriteEntity,
        desired: bool,
        confirmed: bool,
        reconcile_attempts: u8,
    ) {
        let (request, kind) = entity.request(desired);
        let tab = entity.tab();
        if let Some(request_id) = self.try_send(request, kind) {
            self.favorite_mutations.insert(
                entity,
                FavoriteMutation {
                    confirmed,
                    in_flight: Some((request_id, desired)),
                    queued: None,
                    awaiting_reconcile: false,
                    reconcile_attempts,
                },
            );
            self.bump_library_mutation_rev(tab);
        } else {
            self.favorite_mutations.remove(&entity);
            entity.set_favorite(&mut self.library, confirmed);
            self.sync_artist_detail_following();
            self.bump_library_mutation_rev(tab);
            self.push_favorite_failure_toast(entity);
            self.reconcile_settled_entity_rows(entity);
        }
    }

    fn push_favorite_failure_toast(&mut self, entity: FavoriteEntity) {
        let strings = i18n::strings(self.lang);
        let message = match entity {
            FavoriteEntity::Artist(_) => strings.toast_follow_failed,
            FavoriteEntity::Track(_) | FavoriteEntity::Album(_) => strings.toast_favorite_failed,
        };
        self.toast(ToastLevel::Error, message.to_owned());
    }

    fn library_row_exists(&self, entity: FavoriteEntity) -> bool {
        match entity {
            FavoriteEntity::Track(id) => self.library.tracks.iter().any(|track| track.id == id),
            FavoriteEntity::Album(id) => self.library.albums.iter().any(|album| album.id == id),
            FavoriteEntity::Artist(id) => self.library.artists.iter().any(|artist| artist.id == id),
        }
    }

    /// Reconciles collection rows after an entity's final mutation intent
    /// settles (no pending entry left): confirmed removals prune the row so it
    /// leaves loaded views and playback lists immediately; confirmed additions
    /// whose row is missing schedule a forced reload to fetch it. Differing
    /// queued intents keep their pending entry and therefore preserve rows.
    fn reconcile_settled_entity_rows(&mut self, entity: FavoriteEntity) {
        if self.favorite_mutations.contains_key(&entity) {
            return;
        }
        let tab = entity.tab();
        if entity.is_favorite(&self.library) {
            if self.library.loaded[tab.index()] && !self.library_row_exists(entity) {
                self.library_reload_after[tab.index()] = true;
            }
        } else {
            match entity {
                FavoriteEntity::Track(id) => self.library.tracks.retain(|track| track.id != id),
                FavoriteEntity::Album(id) => self.library.albums.retain(|album| album.id != id),
                FavoriteEntity::Artist(id) => self.library.artists.retain(|artist| artist.id != id),
            }
        }
    }

    /// Resets all library/favorites state and pending mutation coordination
    /// (sign-out, session expiry, fresh login adoption, failed login).
    fn clear_library_state(&mut self) {
        self.library = LibraryState::default();
        self.favorite_mutations.clear();
        self.library_reload_after = [false; 4];
        self.library_mutation_rev = [0; 4];
        self.library_load_rev = [0; 4];
        self.owned_ids_request = None;
        self.playlists_collection_loaded = false;
        self.playlists_meta_request = None;
        self.playlists_load_discarded = false;
        self.owned_ids_load_rev = 0;
    }

    /// Bumps the Playlists mutation revision: any `UserPlaylists` /
    /// `OwnedPlaylistIds` snapshot issued before this point is discarded when
    /// it arrives (and a fresh reload is scheduled after mutations settle).
    fn bump_playlist_mutation_rev(&mut self) {
        self.bump_library_mutation_rev(LibraryTab::Playlists);
    }

    /// Bumps the tab's mutation revision so any favorites GET issued earlier
    /// is recognized as causally stale when its snapshot arrives.
    fn bump_library_mutation_rev(&mut self, tab: LibraryTab) {
        let slot = &mut self.library_mutation_rev[tab.index()];
        *slot = slot.wrapping_add(1);
    }

    /// True while any entity of `tab` has an actual mutation request in
    /// flight (awaiting-reconcile entities without an in-flight request do not
    /// block authoritative reloads; they are waiting for the snapshot).
    fn has_active_favorite_mutation(&self, tab: LibraryTab) -> bool {
        self.favorite_mutations
            .iter()
            .any(|(entity, state)| entity.tab() == tab && state.in_flight.is_some())
    }

    /// A favorites snapshot is stale when any mutation transition happened
    /// since its GET was issued or a mutation for the tab is still in flight.
    fn favorites_snapshot_is_stale(&self, tab: LibraryTab) -> bool {
        let index = tab.index();
        self.library_mutation_rev[index] != self.library_load_rev[index]
            || self.has_active_favorite_mutation(tab)
    }

    /// Starts a pending forced reload once the tab is idle and every mutation
    /// for it settled, so reload GETs never race favorite/follow writes.
    fn maybe_start_deferred_reload(&mut self, tab: LibraryTab) {
        let index = tab.index();
        if self.library_reload_after[index]
            && !self.library.loading[index]
            && !self.has_active_favorite_mutation(tab)
        {
            self.library_reload_after[index] = false;
            self.start_library_load(tab, true);
        }
    }

    fn start_library_load(&mut self, tab: LibraryTab, force: bool) {
        let index = tab.index();
        if self.library.loading[index] {
            if force {
                // Never drop a forced reconciliation: maybe_start_deferred_reload
                // issues another reload once the in-flight one settles and all
                // active mutations for the tab drain.
                self.library_reload_after[index] = true;
            }
            return;
        }
        if !force && self.library.loaded[index] {
            return;
        }
        self.library.errors[index] = None;
        self.library.loading[index] = true;
        self.library_reload_after[index] = false;
        self.library_load_rev[index] = self.library_mutation_rev[index];
        let dispatched = match tab {
            LibraryTab::Tracks => self
                .try_send(ApiRequest::FavoriteTracks, PendingKind::FavoriteTracks)
                .is_some(),
            LibraryTab::Albums => self
                .try_send(ApiRequest::FavoriteAlbums, PendingKind::FavoriteAlbums)
                .is_some(),
            LibraryTab::Artists => self
                .try_send(ApiRequest::FavoriteArtists, PendingKind::FavoriteArtists)
                .is_some(),
            LibraryTab::Playlists => {
                // The two requests of one Playlists load share the same
                // `library_load_rev` snapshot; either response is discarded if
                // a playlist mutation moved `library_mutation_rev` meanwhile.
                self.playlists_load_discarded = false;
                self.playlists_meta_request = None;
                let playlists =
                    match self.try_send(ApiRequest::UserPlaylists, PendingKind::UserPlaylists) {
                        Some(request_id) => {
                            self.playlists_meta_request = Some(request_id);
                            true
                        }
                        None => false,
                    };
                let owned =
                    self.try_send(ApiRequest::OwnedPlaylistIds, PendingKind::OwnedPlaylistIds);
                if let Some(request_id) = owned {
                    // Every ownership dispatch records the newest request id;
                    // older/library-vs-search completions cannot publish.
                    self.owned_ids_request = Some(request_id);
                    self.owned_ids_load_rev = self.library_load_rev[index];
                }
                playlists && owned.is_some()
            }
        };
        if !dispatched {
            self.library.loading[index] = false;
            // Preserve previous loaded/content: a loaded tab keeps showing
            // cached rows with the inline error banner + Retry.
            self.library.errors[index] =
                Some(i18n::strings(self.lang).library_load_failed.to_owned());
            self.library_reload_after[index] = false;
            if tab == LibraryTab::Playlists {
                self.playlists_load_discarded = false;
                self.playlists_meta_request = None;
            }
        }
    }

    /// Settles a single-collection load and starts a deferred reload if one is
    /// pending and no mutation for the tab is still in flight.
    fn finish_library_load(&mut self, tab: LibraryTab) {
        let index = tab.index();
        self.library.loading[index] = false;
        self.maybe_start_deferred_reload(tab);
    }

    /// Reconciles an authoritative favorites/follows snapshot with pending
    /// per-entity mutations:
    /// - entities awaiting reconciliation adopt the snapshot as confirmed and
    ///   either clear (latest desired == snapshot) or send one follow-up
    ///   request (latest desired != snapshot) while keeping the desired UI,
    ///   bounded by [`MAX_FAVORITE_RECONCILE_ATTEMPTS`] consecutive automatic
    ///   retries — beyond the cap the entity settles to the snapshot and a
    ///   terminal error is returned and toasted;
    /// - entities with an in-flight request keep their confirmed baseline,
    ///   in-flight/queued state and optimistic overlay;
    /// - all other entities adopt the snapshot membership.
    fn apply_favorite_snapshot(
        &mut self,
        tab: LibraryTab,
        snapshot: &HashSet<u64>,
    ) -> Option<String> {
        let mut optimistic = snapshot.clone();
        let mut follow_ups: Vec<(FavoriteEntity, bool, bool, u8)> = Vec::new();
        let mut terminal: Option<String> = None;
        let pending_entities: Vec<FavoriteEntity> = self
            .favorite_mutations
            .keys()
            .copied()
            .filter(|entity| entity.tab() == tab)
            .collect();
        for entity in pending_entities {
            let Some(state) = self.favorite_mutations.get(&entity).copied() else {
                continue;
            };
            let id = entity.id();
            if state.awaiting_reconcile {
                let snapshot_value = snapshot.contains(&id);
                let latest = state.queued.unwrap_or(snapshot_value);
                self.favorite_mutations.remove(&entity);
                if latest != snapshot_value {
                    if state.reconcile_attempts >= MAX_FAVORITE_RECONCILE_ATTEMPTS {
                        // Bounded reconciliation exhausted: settle to the
                        // authoritative snapshot (optimistic already holds it)
                        // and surface a terminal error instead of another write.
                        terminal = Some(
                            i18n::strings(self.lang)
                                .library_favorite_unconfirmed
                                .to_owned(),
                        );
                    } else {
                        if latest {
                            optimistic.insert(id);
                        } else {
                            optimistic.remove(&id);
                        }
                        follow_ups.push((
                            entity,
                            latest,
                            snapshot_value,
                            state.reconcile_attempts.saturating_add(1),
                        ));
                    }
                }
            } else if state.in_flight.is_some() {
                let latest = state.latest_desired();
                if latest {
                    optimistic.insert(id);
                } else {
                    optimistic.remove(&id);
                }
            } else {
                self.favorite_mutations.remove(&entity);
            }
        }
        match tab {
            LibraryTab::Tracks => self.library.favorite_track_ids = optimistic,
            LibraryTab::Albums => self.library.favorite_album_ids = optimistic,
            LibraryTab::Artists => {
                self.library.followed_artist_ids = optimistic;
                self.sync_artist_detail_following();
            }
            LibraryTab::Playlists => {}
        }
        if let Some(message) = terminal.clone() {
            self.toast(ToastLevel::Error, message);
        }
        for (entity, desired, confirmed, attempts) in follow_ups {
            self.dispatch_favorite_mutation_with_attempts(entity, desired, confirmed, attempts);
        }
        terminal
    }

    /// Preserves existing rows for relationship members whose included object
    /// was missing/unparseable in a fresh snapshot, or for entities with a
    /// pending optimistic addition intent (in-flight/queued/awaiting) whose
    /// row would otherwise vanish before the addition settles. Settled
    /// nonmembers without pending intent are dropped.
    fn merge_favorite_track_rows(&self, rows: &mut Vec<Track>, member_ids: &HashSet<u64>) {
        let mut seen: HashSet<u64> = rows.iter().map(|track| track.id).collect();
        for track in &self.library.tracks {
            let keep = member_ids.contains(&track.id)
                || self.has_pending_optimistic_true(FavoriteEntity::Track(track.id));
            if keep && !seen.contains(&track.id) {
                seen.insert(track.id);
                rows.push(track.clone());
            }
        }
    }

    fn merge_favorite_album_rows(&self, rows: &mut Vec<Album>, member_ids: &HashSet<u64>) {
        let mut seen: HashSet<u64> = rows.iter().map(|album| album.id).collect();
        for album in &self.library.albums {
            let keep = member_ids.contains(&album.id)
                || self.has_pending_optimistic_true(FavoriteEntity::Album(album.id));
            if keep && !seen.contains(&album.id) {
                seen.insert(album.id);
                rows.push(album.clone());
            }
        }
    }

    fn merge_favorite_artist_rows(&self, rows: &mut Vec<Artist>, member_ids: &HashSet<u64>) {
        let mut seen: HashSet<u64> = rows.iter().map(|artist| artist.id).collect();
        for artist in &self.library.artists {
            let keep = member_ids.contains(&artist.id)
                || self.has_pending_optimistic_true(FavoriteEntity::Artist(artist.id));
            if keep && !seen.contains(&artist.id) {
                seen.insert(artist.id);
                rows.push(artist.clone());
            }
        }
    }

    fn handle_favorite_tracks_response(&mut self, result: Result<ApiPayload, ApiError>) {
        let index = LibraryTab::Tracks.index();
        match result {
            Ok(ApiPayload::FavoriteTracks(FavoriteTracks { tracks, member_ids })) => {
                if self.favorites_snapshot_is_stale(LibraryTab::Tracks) {
                    tracing::debug!(
                        "instantánea de pistas favoritas obsoleta; se descarta y se recarga"
                    );
                    self.library_reload_after[index] = true;
                } else {
                    let terminal = self.apply_favorite_snapshot(LibraryTab::Tracks, &member_ids);
                    let mut rows = tracks;
                    self.merge_favorite_track_rows(&mut rows, &member_ids);
                    self.library.tracks = rows;
                    self.library.loaded[index] = true;
                    self.library.errors[index] = terminal;
                }
            }
            Ok(_) => {
                tracing::warn!("respuesta inesperada al cargar pistas favoritas");
                self.library.errors[index] =
                    Some(i18n::strings(self.lang).library_load_failed.to_owned());
            }
            Err(err) => {
                tracing::warn!(reason = %err, "no se pudieron cargar las pistas favoritas");
                self.library.errors[index] =
                    Some(i18n::strings(self.lang).library_load_failed.to_owned());
            }
        }
        self.finish_library_load(LibraryTab::Tracks);
    }

    fn handle_favorite_albums_response(&mut self, result: Result<ApiPayload, ApiError>) {
        let index = LibraryTab::Albums.index();
        match result {
            Ok(ApiPayload::FavoriteAlbums(FavoriteAlbums { albums, member_ids })) => {
                if self.favorites_snapshot_is_stale(LibraryTab::Albums) {
                    tracing::debug!(
                        "instantánea de álbumes favoritos obsoleta; se descarta y se recarga"
                    );
                    self.library_reload_after[index] = true;
                } else {
                    let terminal = self.apply_favorite_snapshot(LibraryTab::Albums, &member_ids);
                    let mut rows = albums;
                    self.merge_favorite_album_rows(&mut rows, &member_ids);
                    self.library.albums = rows;
                    self.library.loaded[index] = true;
                    self.library.errors[index] = terminal;
                }
            }
            Ok(_) => {
                tracing::warn!("respuesta inesperada al cargar álbumes favoritos");
                self.library.errors[index] =
                    Some(i18n::strings(self.lang).library_load_failed.to_owned());
            }
            Err(err) => {
                tracing::warn!(reason = %err, "no se pudieron cargar los álbumes favoritos");
                self.library.errors[index] =
                    Some(i18n::strings(self.lang).library_load_failed.to_owned());
            }
        }
        self.finish_library_load(LibraryTab::Albums);
    }

    fn handle_favorite_artists_response(&mut self, result: Result<ApiPayload, ApiError>) {
        let index = LibraryTab::Artists.index();
        match result {
            Ok(ApiPayload::FavoriteArtists(FavoriteArtists {
                artists,
                member_ids,
            })) => {
                if self.favorites_snapshot_is_stale(LibraryTab::Artists) {
                    tracing::debug!(
                        "instantánea de artistas seguidos obsoleta; se descarta y se recarga"
                    );
                    self.library_reload_after[index] = true;
                } else {
                    let terminal = self.apply_favorite_snapshot(LibraryTab::Artists, &member_ids);
                    let mut rows = artists;
                    self.merge_favorite_artist_rows(&mut rows, &member_ids);
                    self.library.artists = rows;
                    self.library.loaded[index] = true;
                    self.library.errors[index] = terminal;
                }
            }
            Ok(_) => {
                tracing::warn!("respuesta inesperada al cargar artistas seguidos");
                self.library.errors[index] =
                    Some(i18n::strings(self.lang).library_load_failed.to_owned());
            }
            Err(err) => {
                tracing::warn!(reason = %err, "no se pudieron cargar los artistas seguidos");
                self.library.errors[index] =
                    Some(i18n::strings(self.lang).library_load_failed.to_owned());
            }
        }
        self.finish_library_load(LibraryTab::Artists);
    }

    fn handle_user_playlists_response(
        &mut self,
        id: RequestId,
        result: Result<ApiPayload, ApiError>,
    ) {
        // Only the active library UserPlaylists request may publish.
        if self.playlists_meta_request != Some(id) {
            return;
        }
        self.playlists_meta_request = None;
        let index = LibraryTab::Playlists.index();
        let stale_rev = self.library_mutation_rev[index] != self.library_load_rev[index];
        match result {
            Ok(ApiPayload::Playlists(_)) if stale_rev => {
                tracing::debug!(
                    "instantánea de playlists obsoleta tras una mutación; se descarta y se recarga"
                );
                self.playlists_load_discarded = true;
                self.library_reload_after[index] = true;
            }
            Ok(ApiPayload::Playlists(playlists)) => {
                self.library.playlists = playlists;
                self.playlists_collection_loaded = true;
            }
            Ok(_) if stale_rev => {
                tracing::debug!(
                    "respuesta inesperada de playlists obsoleta; se descarta y se recarga"
                );
                self.playlists_load_discarded = true;
                self.library_reload_after[index] = true;
            }
            Ok(_) => {
                tracing::warn!("respuesta inesperada al cargar playlists");
                if self.library.errors[index].is_none() {
                    self.library.errors[index] =
                        Some(i18n::strings(self.lang).library_load_failed.to_owned());
                }
            }
            Err(err) if stale_rev => {
                tracing::debug!(
                    reason = %err,
                    "error obsoleto al cargar playlists; se descarta y se recarga"
                );
                self.playlists_load_discarded = true;
                self.library_reload_after[index] = true;
            }
            Err(err) => {
                tracing::warn!(reason = %err, "no se pudieron cargar las playlists");
                if self.library.errors[index].is_none() {
                    self.library.errors[index] =
                        Some(i18n::strings(self.lang).library_load_failed.to_owned());
                }
            }
        }
        self.finish_playlists_load();
    }

    fn handle_owned_playlist_ids_response(
        &mut self,
        id: RequestId,
        result: Result<ApiPayload, ApiError>,
    ) {
        let index = LibraryTab::Playlists.index();
        // Only the newest ownership request may publish the snapshot or its
        // error; stale completions still settle the Playlists load below.
        let is_latest = self.owned_ids_request == Some(id);
        if !is_latest {
            // Superseded request: discard its snapshot/error and never settle
            // the library load with mixed data; a fresh reload follows.
            tracing::debug!(
                "respuesta de propiedad de playlists superada; se descarta y se recarga"
            );
            self.playlists_load_discarded = true;
            self.library_reload_after[index] = true;
            self.finish_playlists_load();
            return;
        }
        let stale_rev = self.library_mutation_rev[index] != self.owned_ids_load_rev;
        if stale_rev {
            tracing::debug!(
                "instantánea de playlists propias obsoleta tras una mutación; se descarta y se recarga"
            );
            self.playlists_load_discarded = true;
            self.library_reload_after[index] = true;
            self.finish_playlists_load();
            return;
        }
        match result {
            Ok(ApiPayload::OwnedPlaylistIds(ids)) => {
                self.library.owned_ids = ids;
                self.library.owned_ids_loaded = true;
            }
            Ok(_) => {
                tracing::warn!("respuesta inesperada al cargar playlists propias");
                if self.library.errors[index].is_none() {
                    self.library.errors[index] =
                        Some(i18n::strings(self.lang).library_load_failed.to_owned());
                }
            }
            Err(err) => {
                tracing::warn!(reason = %err, "no se pudieron cargar las playlists propias");
                if self.library.errors[index].is_none() {
                    self.library.errors[index] =
                        Some(i18n::strings(self.lang).library_load_failed.to_owned());
                }
            }
        }
        self.finish_playlists_load();
    }

    /// The Playlists tab issues two requests (`UserPlaylists` +
    /// `OwnedPlaylistIds`); it only settles once neither remains in flight.
    /// A load that discarded a stale/superseded snapshot never syncs or
    /// reconciles from mixed state: it keeps prior loaded/error flags and
    /// immediately starts a fresh authoritative reload.
    fn finish_playlists_load(&mut self) {
        let index = LibraryTab::Playlists.index();
        let still_pending = self.pending.values().any(|kind| {
            matches!(
                kind,
                PendingKind::UserPlaylists | PendingKind::OwnedPlaylistIds
            )
        });
        if still_pending {
            return;
        }
        self.library.loading[index] = false;
        if self.playlists_load_discarded {
            self.library_reload_after[index] = true;
            self.maybe_start_deferred_reload(LibraryTab::Playlists);
            return;
        }
        self.library.loaded[index] = self.library.errors[index].is_none();
        self.sync_playlist_detail_membership();
        self.reconcile_unconfirmed_delete();
        self.maybe_start_deferred_reload(LibraryTab::Playlists);
    }

    fn handle_favorite_mutation_result(
        &mut self,
        request_id: RequestId,
        entity: FavoriteEntity,
        desired: bool,
        result: Result<ApiPayload, ApiError>,
    ) {
        // Only the entity's current in-flight request may settle it; any other
        // response is stale.
        let Some(state) = self.favorite_mutations.get(&entity).copied() else {
            return;
        };
        if state.in_flight != Some((request_id, desired)) {
            return;
        }
        match result {
            Ok(ApiPayload::Unit) => self.on_favorite_mutation_success(entity, desired),
            Ok(_) => {
                tracing::warn!("respuesta inesperada al actualizar un favorito");
                self.on_favorite_mutation_unknown(entity, desired);
            }
            Err(err) if mutation_outcome_unknown(&err) => {
                tracing::warn!(
                    reason = %err,
                    "resultado incierto al actualizar un favorito; recargando la colección"
                );
                self.on_favorite_mutation_unknown(entity, desired);
            }
            Err(_) => self.on_favorite_mutation_rejected(entity),
        }
    }

    fn on_favorite_mutation_success(&mut self, entity: FavoriteEntity, desired: bool) {
        let Some(state) = self.favorite_mutations.get(&entity).copied() else {
            return;
        };
        let tab = entity.tab();
        self.bump_library_mutation_rev(tab);
        let confirmed = desired;
        match state.queued {
            Some(queued) if queued != confirmed => {
                entity.set_favorite(&mut self.library, queued);
                self.dispatch_favorite_mutation(entity, queued, confirmed);
            }
            Some(queued) => {
                // Latest intent equals the confirmed value: no extra request.
                self.favorite_mutations.remove(&entity);
                entity.set_favorite(&mut self.library, queued);
            }
            None => {
                self.favorite_mutations.remove(&entity);
                entity.set_favorite(&mut self.library, confirmed);
            }
        }
        self.sync_artist_detail_following();
        self.reconcile_settled_entity_rows(entity);
        self.maybe_start_deferred_reload(tab);
    }

    fn on_favorite_mutation_rejected(&mut self, entity: FavoriteEntity) {
        let Some(state) = self.favorite_mutations.get(&entity).copied() else {
            return;
        };
        let tab = entity.tab();
        self.bump_library_mutation_rev(tab);
        let confirmed = state.confirmed;
        match state.queued {
            Some(queued) if queued != confirmed => {
                // Latest intent differs from the confirmed baseline: send it
                // immediately against that baseline (optimistic already set).
                entity.set_favorite(&mut self.library, queued);
                self.dispatch_favorite_mutation(entity, queued, confirmed);
            }
            Some(queued) => {
                // Net effect equals the confirmed baseline: drop silently.
                self.favorite_mutations.remove(&entity);
                entity.set_favorite(&mut self.library, queued);
            }
            None => {
                self.favorite_mutations.remove(&entity);
                entity.set_favorite(&mut self.library, confirmed);
                self.push_favorite_failure_toast(entity);
            }
        }
        self.sync_artist_detail_following();
        self.reconcile_settled_entity_rows(entity);
        self.maybe_start_deferred_reload(tab);
    }

    /// Outcome unknown: keep the latest desired intent optimistically and
    /// request an authoritative reload. The reload is deferred while any other
    /// mutation for the same tab is still in flight so its GET cannot race
    /// those writes.
    fn on_favorite_mutation_unknown(&mut self, entity: FavoriteEntity, desired: bool) {
        let Some(state) = self.favorite_mutations.get(&entity).copied() else {
            return;
        };
        let tab = entity.tab();
        let latest = state.queued.unwrap_or(desired);
        self.favorite_mutations.insert(
            entity,
            FavoriteMutation {
                confirmed: state.confirmed,
                in_flight: None,
                queued: Some(latest),
                awaiting_reconcile: true,
                reconcile_attempts: state.reconcile_attempts,
            },
        );
        entity.set_favorite(&mut self.library, latest);
        self.sync_artist_detail_following();
        self.bump_library_mutation_rev(tab);
        self.library_reload_after[tab.index()] = true;
        self.maybe_start_deferred_reload(tab);
    }

    // -----------------------------------------------------------------
    // Search
    // -----------------------------------------------------------------

    /// Resets all search state and releases search pending entries (sign-out,
    /// session expiry, fresh login adoption, failed login).
    fn clear_search_state(&mut self) {
        self.search = SearchState::default();
        self.search_active = [None; 4];
        self.search_owned_ids_loading = false;
        self.search_owned_ids_failed = false;
        self.pending.retain(|_, kind| {
            !matches!(
                kind,
                PendingKind::Search { .. } | PendingKind::SearchOwnedPlaylistIds
            )
        });
    }

    /// Clears results for the current query while keeping the typed text,
    /// active tab and focus flag. In-flight search responses become stale
    /// because every active request id is invalidated.
    pub fn clear_search_results(&mut self) {
        self.search.clear_results();
        self.search_active = [None; 4];
    }

    /// Loads the favorite/follow membership sets Search row toggles depend on
    /// through the guarded Library loaders, so entering Search (before Library
    /// was ever opened) never shows unknown toggles as inactive and avoids
    /// duplicate requests.
    fn load_search_memberships(&mut self) {
        if !self.session_usable() {
            return;
        }
        self.load_library_tab(LibraryTab::Tracks);
        self.load_library_tab(LibraryTab::Albums);
        self.load_library_tab(LibraryTab::Artists);
    }

    /// True while Search's playlist ownership lookup is in flight.
    pub fn search_ownership_loading(&self) -> bool {
        self.search_owned_ids_loading && !self.library.owned_ids_loaded
    }

    /// True when Search's playlist ownership lookup failed and can be
    /// retried.
    pub fn search_ownership_failed(&self) -> bool {
        self.search_owned_ids_failed && !self.library.owned_ids_loaded
    }

    /// Ensures playlist ownership ids are available for Search classification.
    /// Dispatches at most one dedicated, guarded request; a failure waits for
    /// explicit Retry instead of re-requesting every frame.
    pub fn ensure_search_ownership(&mut self) {
        if !self.session_usable()
            || self.library.owned_ids_loaded
            || self.search_owned_ids_loading
            || self.search_owned_ids_failed
        {
            return;
        }
        self.dispatch_search_ownership();
    }

    /// Explicit Retry (or Search re-entry) for a failed ownership lookup.
    pub fn retry_search_ownership(&mut self) {
        if !self.session_usable() || self.library.owned_ids_loaded || self.search_owned_ids_loading
        {
            return;
        }
        self.search_owned_ids_failed = false;
        self.dispatch_search_ownership();
    }

    fn dispatch_search_ownership(&mut self) {
        if self.library.owned_ids_loaded || self.search_owned_ids_loading {
            return;
        }
        // A Library Playlists load already fetches ownership ids; avoid a
        // duplicate request and let its response populate the shared state.
        if self
            .pending
            .values()
            .any(|kind| matches!(kind, PendingKind::OwnedPlaylistIds))
        {
            return;
        }
        match self.try_send(
            ApiRequest::OwnedPlaylistIds,
            PendingKind::SearchOwnedPlaylistIds,
        ) {
            Some(id) => {
                // Record the newest ownership request id across both dispatch
                // paths; older completions cannot publish over this one.
                self.owned_ids_request = Some(id);
                self.owned_ids_load_rev = self.library_mutation_rev[LibraryTab::Playlists.index()];
                self.search_owned_ids_loading = true;
                self.search_owned_ids_failed = false;
            }
            None => {
                self.search_owned_ids_loading = false;
                self.search_owned_ids_failed = true;
            }
        }
    }

    fn handle_search_owned_playlist_ids_response(
        &mut self,
        id: RequestId,
        result: Result<ApiPayload, ApiError>,
    ) {
        self.search_owned_ids_loading = false;
        // Stale ownership completions must not overwrite a newer snapshot or
        // its failure status; they only clear this request's loading flag.
        if self.owned_ids_request != Some(id) {
            return;
        }
        let index = LibraryTab::Playlists.index();
        if self.library_mutation_rev[index] != self.owned_ids_load_rev {
            // A playlist mutation happened after this ownership request was
            // issued: discard the snapshot/error and refresh authoritatively.
            tracing::debug!(
                "instantánea de propiedad de playlists obsoleta tras una mutación; se descarta y se recarga"
            );
            if !self.library.owned_ids_loaded {
                self.search_owned_ids_failed = true;
            }
            self.library_reload_after[index] = true;
            self.maybe_start_deferred_reload(LibraryTab::Playlists);
            return;
        }
        match result {
            Ok(ApiPayload::OwnedPlaylistIds(ids)) => {
                self.library.owned_ids = ids;
                self.library.owned_ids_loaded = true;
                self.search_owned_ids_failed = false;
            }
            _ => {
                self.search_owned_ids_failed = true;
            }
        }
    }

    /// Opens a searched playlist only once ownership ids are authoritative;
    /// returns false without navigating while classification is unknown so a
    /// wrong `View::Playlist { kind }` can never be committed.
    pub fn open_search_playlist(&mut self, playlist: &Playlist) -> bool {
        if !self.library.owned_ids_loaded {
            return false;
        }
        let kind = playlist.kind(&self.library.owned_ids);
        self.open_view(View::Playlist {
            uuid: playlist.uuid.clone(),
            kind,
            title: playlist.title.clone(),
        });
        true
    }

    /// Handles Ctrl+F: only a usable signed-in session can open Search; opens
    /// the view when needed and requests focus on the search field.
    pub fn handle_search_shortcut(&mut self, pressed: bool) -> bool {
        if !pressed || !self.session_usable() {
            return false;
        }
        if self.view != View::Search {
            self.open_view(View::Search);
        }
        self.search.focused = true;
        true
    }

    /// Starts a fresh search for `query`: resets the four tab states, records
    /// `last_searched`, clears any pending debounce clock and requests the
    /// first page of the active tab. Other tabs load lazily when selected.
    pub fn start_search(&mut self, query: String) {
        let query = query.trim().to_owned();
        if query.chars().count() < SEARCH_MIN_CHARS {
            return;
        }
        self.search.tracks = TabState::default();
        self.search.albums = TabState::default();
        self.search.artists = TabState::default();
        self.search.playlists = TabState::default();
        self.search_active = [None; 4];
        self.search.last_searched = Some(query.clone());
        self.search.last_edit = None;
        let kind = self.search.tab;
        self.dispatch_search(kind, query, None, false);
    }

    /// Switches the active search tab. Abandons only the previous tab's
    /// in-flight request (invalidating its request id and clearing loading);
    /// completed rows, `loaded`, `total` and `next` are preserved for all
    /// tabs, so returning can show the rows and resume pagination. Entering an
    /// unloaded tab for the current searched query requests its first page
    /// lazily.
    pub fn select_search_tab(&mut self, kind: SearchKind) {
        if self.search.tab == kind {
            return;
        }
        let previous = self.search.tab;
        if self.search_tab_loading(previous) {
            self.abandon_search_tab(previous);
        }
        self.search.tab = kind;
        let Some(query) = self.search.last_searched.clone() else {
            return;
        };
        if self.search_tab_needs_initial(kind) {
            self.dispatch_search(kind, query, None, false);
        }
    }

    /// Abandons a tab's in-flight request without discarding completed pages:
    /// the active request id is invalidated so any late response is ignored,
    /// and loading is cleared. Rows, `loaded`, `total` and `next` stay intact.
    fn abandon_search_tab(&mut self, kind: SearchKind) {
        self.search_active[search_kind_index(kind)] = None;
        self.set_search_tab_loading(kind, false);
    }

    /// Requests the next page of the active tab's current results.
    pub fn load_more_search(&mut self, kind: SearchKind) {
        if kind != self.search.tab {
            return;
        }
        let Some(query) = self.search.last_searched.clone() else {
            return;
        };
        let (loading, loaded, next) = self.search_tab_progress(kind);
        if loading || !loaded {
            return;
        }
        let Some(next) = next else {
            return;
        };
        self.dispatch_search(kind, query, Some(next), true);
    }

    /// Explicit Retry for the active tab: a failed first page is requested
    /// again from scratch; a failed continuation keeps the loaded rows and
    /// retries the saved `next` link.
    pub fn retry_search_tab(&mut self, kind: SearchKind) {
        if kind != self.search.tab {
            return;
        }
        let Some(query) = self.search.last_searched.clone() else {
            return;
        };
        let (loading, loaded, next) = self.search_tab_progress(kind);
        if loading {
            return;
        }
        if loaded {
            if let Some(next) = next {
                self.dispatch_search(kind, query, Some(next), true);
            }
        } else {
            self.reset_search_tab(kind);
            self.dispatch_search(kind, query, None, false);
        }
    }

    fn dispatch_search(
        &mut self,
        kind: SearchKind,
        query: String,
        next: Option<String>,
        append: bool,
    ) {
        self.set_search_tab_loading(kind, true);
        let index = search_kind_index(kind);
        self.search_active[index] = None;
        let request = ApiRequest::Search {
            kind,
            query: query.clone(),
            next,
        };
        let pending = PendingKind::Search {
            kind,
            query,
            append,
        };
        match self.try_send(request, pending) {
            Some(id) => self.search_active[index] = Some(id),
            None => self.fail_search_tab(kind),
        }
    }

    fn fail_search_tab(&mut self, kind: SearchKind) {
        let message = i18n::strings(self.lang).search_load_failed.to_owned();
        self.set_search_tab_error(kind, message);
    }

    fn set_search_tab_loading(&mut self, kind: SearchKind, loading: bool) {
        match kind {
            SearchKind::Tracks => {
                self.search.tracks.loading = loading;
                if loading {
                    self.search.tracks.error = None;
                }
            }
            SearchKind::Albums => {
                self.search.albums.loading = loading;
                if loading {
                    self.search.albums.error = None;
                }
            }
            SearchKind::Artists => {
                self.search.artists.loading = loading;
                if loading {
                    self.search.artists.error = None;
                }
            }
            SearchKind::Playlists => {
                self.search.playlists.loading = loading;
                if loading {
                    self.search.playlists.error = None;
                }
            }
        }
    }

    fn set_search_tab_error(&mut self, kind: SearchKind, message: String) {
        match kind {
            SearchKind::Tracks => {
                self.search.tracks.loading = false;
                self.search.tracks.error = Some(message);
            }
            SearchKind::Albums => {
                self.search.albums.loading = false;
                self.search.albums.error = Some(message);
            }
            SearchKind::Artists => {
                self.search.artists.loading = false;
                self.search.artists.error = Some(message);
            }
            SearchKind::Playlists => {
                self.search.playlists.loading = false;
                self.search.playlists.error = Some(message);
            }
        }
    }

    fn reset_search_tab(&mut self, kind: SearchKind) {
        self.search_active[search_kind_index(kind)] = None;
        match kind {
            SearchKind::Tracks => self.search.tracks = TabState::default(),
            SearchKind::Albums => self.search.albums = TabState::default(),
            SearchKind::Artists => self.search.artists = TabState::default(),
            SearchKind::Playlists => self.search.playlists = TabState::default(),
        }
    }

    fn search_tab_loading(&self, kind: SearchKind) -> bool {
        match kind {
            SearchKind::Tracks => self.search.tracks.loading,
            SearchKind::Albums => self.search.albums.loading,
            SearchKind::Artists => self.search.artists.loading,
            SearchKind::Playlists => self.search.playlists.loading,
        }
    }

    /// True when the tab has no results, no request in flight and no error:
    /// selecting it should lazily request its first page for `last_searched`.
    fn search_tab_needs_initial(&self, kind: SearchKind) -> bool {
        match kind {
            SearchKind::Tracks => {
                let tab = &self.search.tracks;
                !tab.loaded && !tab.loading && tab.error.is_none()
            }
            SearchKind::Albums => {
                let tab = &self.search.albums;
                !tab.loaded && !tab.loading && tab.error.is_none()
            }
            SearchKind::Artists => {
                let tab = &self.search.artists;
                !tab.loaded && !tab.loading && tab.error.is_none()
            }
            SearchKind::Playlists => {
                let tab = &self.search.playlists;
                !tab.loaded && !tab.loading && tab.error.is_none()
            }
        }
    }

    /// Returns `(loading, loaded, next)` for the tab's pagination bookkeeping.
    fn search_tab_progress(&self, kind: SearchKind) -> (bool, bool, Option<String>) {
        match kind {
            SearchKind::Tracks => (
                self.search.tracks.loading,
                self.search.tracks.loaded,
                self.search.tracks.next.clone(),
            ),
            SearchKind::Albums => (
                self.search.albums.loading,
                self.search.albums.loaded,
                self.search.albums.next.clone(),
            ),
            SearchKind::Artists => (
                self.search.artists.loading,
                self.search.artists.loaded,
                self.search.artists.next.clone(),
            ),
            SearchKind::Playlists => (
                self.search.playlists.loading,
                self.search.playlists.loaded,
                self.search.playlists.next.clone(),
            ),
        }
    }

    /// True when a Search response no longer belongs to the tab's current
    /// active request (query, active tab, request id and loading state must
    /// all match).
    fn search_response_superseded(
        &self,
        id: RequestId,
        kind: SearchKind,
        query: &str,
        append: bool,
    ) -> bool {
        let index = search_kind_index(kind);
        if self.search.last_searched.as_deref() != Some(query)
            || kind != self.search.tab
            || self.search_active[index] != Some(id)
        {
            return true;
        }
        let (loading, loaded, _) = self.search_tab_progress(kind);
        !loading || (append && !loaded)
    }

    /// True when the response may update the shared `offline` flag. Stale or
    /// superseded completions (Search request ids, favorite mutation ids,
    /// playback request ids, ownership snapshot ordering) must not flip
    /// connectivity: an abandoned failure must not mark the shell offline and
    /// an abandoned success must not clear a genuine offline state. Home mix
    /// completions are section-local and never update connectivity.
    fn response_updates_connectivity(&self, id: RequestId, kind: &Option<PendingKind>) -> bool {
        match kind {
            // Home mix failures stay section-local: a mix timeout must neither
            // mark the shell offline nor push a token at its refresh margin
            // into reconnect-pending, and Home successes must not clear a
            // genuine offline state. Neither active nor superseded Home
            // responses update session-wide connectivity.
            Some(PendingKind::DailyMixes)
            | Some(PendingKind::DiscoveryMixes)
            | Some(PendingKind::NewReleaseMixes) => false,
            Some(PendingKind::Search {
                kind,
                query,
                append,
            }) => !self.search_response_superseded(id, *kind, query, *append),
            Some(PendingKind::SetFavoriteTrack { track_id, favorite }) => {
                self.favorite_mutation_in_flight(FavoriteEntity::Track(*track_id))
                    == Some((id, *favorite))
            }
            Some(PendingKind::SetFavoriteAlbum { album_id, favorite }) => {
                self.favorite_mutation_in_flight(FavoriteEntity::Album(*album_id))
                    == Some((id, *favorite))
            }
            Some(PendingKind::SetFollowArtist { artist_id, follow }) => {
                self.favorite_mutation_in_flight(FavoriteEntity::Artist(*artist_id))
                    == Some((id, *follow))
            }
            Some(PendingKind::PlayNow { track_id }) => {
                self.playback.play_request == Some((id, *track_id))
            }
            Some(PendingKind::PrefetchNext { track_id }) => {
                self.playback.prefetch_request == Some((id, *track_id))
                    && self.playback.prefetch_attempt == self.playback.attempt
            }
            // Only the active lyrics request for the still-current track
            // reflects connectivity; stale track/request responses must not
            // flip or clear the offline state.
            Some(PendingKind::Lyrics { track_id }) => {
                self.lyrics_request == Some((id, *track_id))
                    && self.current_playback_track_id() == Some(*track_id)
            }
            Some(PendingKind::UserPlaylists) => {
                self.playlists_meta_request == Some(id)
                    && self.library_mutation_rev[LibraryTab::Playlists.index()]
                        == self.library_load_rev[LibraryTab::Playlists.index()]
            }
            Some(PendingKind::OwnedPlaylistIds) | Some(PendingKind::SearchOwnedPlaylistIds) => {
                self.owned_ids_request == Some(id)
                    && self.library_mutation_rev[LibraryTab::Playlists.index()]
                        == self.owned_ids_load_rev
            }
            // Detail responses only reflect connectivity while they are the
            // active request for the detail view still on screen; abandoned
            // album/artist/generation responses must not flip `offline`.
            Some(PendingKind::AlbumDetail(album_id)) => {
                self.view == View::Album(*album_id)
                    && self
                        .album_requests
                        .is_some_and(|reqs| reqs.album_id == *album_id && reqs.album == Some(id))
            }
            Some(PendingKind::AlbumTracks(album_id)) => {
                self.view == View::Album(*album_id)
                    && self
                        .album_requests
                        .is_some_and(|reqs| reqs.album_id == *album_id && reqs.tracks == Some(id))
            }
            Some(PendingKind::ArtistProfile(artist_id)) => {
                self.artist_detail_current(*artist_id)
                    && self.artist_requests.is_some_and(|reqs| {
                        reqs.artist_id == *artist_id && reqs.profile == Some(id)
                    })
            }
            Some(PendingKind::ArtistTopTracks(artist_id)) => {
                self.artist_detail_current(*artist_id)
                    && self.artist_requests.is_some_and(|reqs| {
                        reqs.artist_id == *artist_id && reqs.top_tracks == Some(id)
                    })
            }
            Some(PendingKind::ArtistAlbums { artist_id, kind }) => {
                let index = album_kind_index(*kind);
                self.artist_detail_current(*artist_id)
                    && self.artist_requests.is_some_and(|reqs| {
                        reqs.artist_id == *artist_id && reqs.albums[index] == Some(id)
                    })
            }
            Some(PendingKind::ArtistBio(artist_id)) => {
                self.artist_detail_current(*artist_id)
                    && self
                        .artist_requests
                        .is_some_and(|reqs| reqs.artist_id == *artist_id && reqs.bio == Some(id))
            }
            // Radio connectivity only reflects the newest radio request still
            // allowed to commit; superseded radio failures/successes must not
            // flip or clear the app's offline state.
            Some(PendingKind::RadioTracks) => self.radio_intent == Some(id),
            Some(PendingKind::PlaylistDetail { uuid }) => {
                self.playlist_detail.uuid == *uuid && self.playlist_detail_request == Some(id)
            }
            Some(PendingKind::PlaylistTracks { uuid, .. }) => {
                self.playlist_detail.uuid == *uuid && self.playlist_tracks_request == Some(id)
            }
            Some(PendingKind::MixTracks { mix_id, .. }) => {
                self.playlist_detail.uuid == *mix_id
                    && self.playlist_detail.kind == Some(PlaylistKind::Mix)
                    && self.playlist_tracks_request == Some(id)
            }
            Some(PendingKind::MovePlaylistItem { uuid, .. }) => {
                self.playlist_move_request
                    .as_ref()
                    .is_some_and(|(pending_id, _)| *pending_id == id)
                    && self.playlist_detail.uuid == *uuid
            }
            _ => true,
        }
    }

    fn favorite_mutation_in_flight(&self, entity: FavoriteEntity) -> Option<(RequestId, bool)> {
        self.favorite_mutations
            .get(&entity)
            .and_then(|state| state.in_flight)
    }

    /// Applies a search response only when it belongs to the latest searched
    /// query, the active tab, the tab's current active request id, and only
    /// while that tab is awaiting it. Superseded responses are rejected before
    /// touching items/next/total/error/loading.
    fn handle_search_response(
        &mut self,
        id: RequestId,
        kind: SearchKind,
        query: String,
        append: bool,
        result: Result<ApiPayload, ApiError>,
    ) {
        if self.search_response_superseded(id, kind, &query, append) {
            return;
        }
        let index = search_kind_index(kind);
        self.search_active[index] = None;
        let message = i18n::strings(self.lang).search_load_failed.to_owned();
        let Ok(payload) = result else {
            self.set_search_tab_error(kind, message);
            return;
        };
        let applied = match kind {
            SearchKind::Tracks => match payload {
                ApiPayload::SearchTracks(page) => {
                    self.search.tracks.apply_page(page, append);
                    true
                }
                _ => false,
            },
            SearchKind::Albums => match payload {
                ApiPayload::SearchAlbums(page) => {
                    self.search.albums.apply_page(page, append);
                    true
                }
                _ => false,
            },
            SearchKind::Artists => match payload {
                ApiPayload::SearchArtists(page) => {
                    self.search.artists.apply_page(page, append);
                    true
                }
                _ => false,
            },
            SearchKind::Playlists => match payload {
                ApiPayload::SearchPlaylists(page) => {
                    self.search.playlists.apply_page(page, append);
                    true
                }
                _ => false,
            },
        };
        if !applied {
            self.set_search_tab_error(kind, message);
        }
    }

    /// Settles in-flight search tabs when the API worker disappears: loading
    /// tabs become retryable errors (preserving already loaded rows) and
    /// search pending entries are released.
    fn settle_search_on_worker_disconnect(&mut self) {
        let message = i18n::strings(self.lang).search_load_failed.to_owned();
        settle_tab_on_failure(&mut self.search.tracks, &message);
        settle_tab_on_failure(&mut self.search.albums, &message);
        settle_tab_on_failure(&mut self.search.artists, &message);
        settle_tab_on_failure(&mut self.search.playlists, &message);
        self.search_active = [None; 4];
        if self.search_owned_ids_loading {
            self.search_owned_ids_loading = false;
            self.search_owned_ids_failed = true;
        }
        self.pending.retain(|_, kind| {
            !matches!(
                kind,
                PendingKind::Search { .. } | PendingKind::SearchOwnedPlaylistIds
            )
        });
    }

    /// Persists the current configuration synchronously under the per-profile
    /// lock, logging (never panicking) on error. Background flows use the
    /// ordered [`ConfigWriter`].
    #[allow(dead_code)] // Kept for explicit settings actions in later tasks.
    pub fn save_config(&mut self) {
        if let Err(err) = config::save_config(&self.paths, &self.config) {
            tracing::error!("no se pudo guardar la configuración: {err}");
        }
    }

    /// Barrier for processing queued config commands and reporting I/O/parse
    /// errors accumulated by the writer. It does NOT prove every conditional
    /// command wrote to disk (binding-mismatch skips are nonfatal). Drains
    /// pending acknowledgements into App state and processes any follow-up
    /// session write queued by their outcomes.
    #[allow(dead_code)] // Public barrier kept for tests and explicit settings actions.
    pub fn flush_config(&mut self) -> Result<(), String> {
        let mut first_error: Option<String> = None;
        for _ in 0..8 {
            let result = self.config_writer.flush();
            if let Err(err) = result
                && first_error.is_none()
            {
                first_error = Some(err);
            }
            self.poll_persistence();
            self.poll_login_persistence();
            let login_ack_pending = self
                .pending_login_save
                .as_ref()
                .is_some_and(|pending| pending.ack.is_some());
            if self.session_write.is_none() && !login_ack_pending {
                break;
            }
        }
        match first_error {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    /// Applies a language preference live and persists it through the ordered
    /// writer using a conditional save of the LATEST session state against the
    /// last persisted binding.
    #[allow(dead_code)] // Wired to the settings view in a later task.
    pub fn set_language(&mut self, pref: LanguagePref) {
        self.config.prefs.language = pref;
        self.lang = i18n::resolve_language(pref, sys_locale::get_locale().as_deref());
        self.renewal_desired = true;
        self.sync_session_disk();
    }

    /// Starts a new device-flow login attempt with a fresh attempt id.
    pub fn begin_login(&mut self) {
        let attempt_id = self.next_login_attempt_id.max(1);
        self.next_login_attempt_id = attempt_id.wrapping_add(1).max(1);
        self.login_attempt = Some(attempt_id);
        self.pending_login_save = None;
        self.session_reconnecting = false;
        match self.api.start_login(attempt_id) {
            Ok(()) => self.login = LoginUiState::Requesting,
            Err(_) => {
                self.login_attempt = None;
                self.login = LoginUiState::Failed(
                    i18n::strings(self.lang).login_worker_unavailable.to_owned(),
                );
            }
        }
    }

    /// Asks the worker to cancel the current attempt. The UI waits for the
    /// worker's terminal event instead of declaring cancellation locally.
    pub fn cancel_login(&mut self) {
        if !matches!(
            self.login,
            LoginUiState::Requesting | LoginUiState::Waiting { .. }
        ) {
            return;
        }
        let Some(attempt_id) = self.login_attempt else {
            return;
        };
        match self.api.cancel_login(attempt_id) {
            Ok(()) => self.login = LoginUiState::Cancelling,
            Err(_) => {
                self.login_attempt = None;
                self.login = LoginUiState::Failed(
                    i18n::strings(self.lang).login_worker_unavailable.to_owned(),
                );
            }
        }
    }

    /// Signs out locally and in the worker: credentials are cleared, the
    /// active session generation is invalidated (so queued token updates from
    /// the old session are ignored) and a conditional disk clear against the
    /// last persisted binding is queued on the ordered writer. The persistence
    /// outcome is recorded in [`App::sign_out_result`] (`Ok(Applied)` only when
    /// credentials were actually removed from disk; a newer login on disk
    /// yields `Ok(SkippedBindingMismatch)`), and failures also surface through
    /// [`App::persistence_error`].
    #[allow(dead_code)] // Wired to the settings view in a later task.
    pub fn sign_out(&mut self) {
        self.config.clear_auth();
        self.session_generation = None;
        self.session_active = false;
        self.session_reconnecting = false;
        self.login = LoginUiState::Idle;
        self.login_attempt = None;
        self.pending_login_save = None;
        self.pending.clear();
        self.clear_home_state();
        self.clear_library_state();
        self.clear_search_state();
        self.clear_detail_state();
        self.withdraw_playback_for_session_end();
        self.offline = false;
        self.sign_out_result = None;
        self.retry_requested = false;
        self.renewal_desired = false;
        self.staged_clear_binding = None;
        self.clear_desired = Some(ClearPurpose::SignOut);
        if let Err(err) = self.api.sign_out() {
            tracing::warn!("worker de API no disponible al cerrar sesión: {err}");
        }
        self.sync_session_disk();
        self.replace_view(View::Home);
    }

    // -----------------------------------------------------------------
    // Playback controller
    // -----------------------------------------------------------------

    /// Sends a command to the player worker, logging (never panicking) when
    /// the worker channel is gone. Returns false if the channel is closed.
    fn send_player(&self, cmd: PlayerCmd) -> bool {
        match self.player.cmds.send(cmd) {
            Ok(()) => true,
            Err(_) => {
                tracing::warn!("el worker de reproducción no está disponible");
                false
            }
        }
    }

    /// Enters the pending-start state for the current attempt (a Play command
    /// was accepted by the player channel, or a gapless prefetch was adopted).
    /// `watchdog_retried` is intentionally preserved: normal attempts reset it
    /// in `begin_track`, while a watchdog recovery keeps it set.
    fn mark_awaiting_start(&mut self, gapless: bool) {
        self.playback.awaiting_start = true;
        self.playback.awaiting_gapless = gapless;
        self.playback.awaiting_since = Some(Instant::now());
    }

    /// Leaves the pending-start state (confirmation, stop, failure, new track).
    fn clear_awaiting_start(&mut self) {
        self.playback.awaiting_start = false;
        self.playback.awaiting_gapless = false;
        self.playback.awaiting_since = None;
        self.playback.watchdog_retried = false;
    }

    /// Dispatches `Play` and only enters the pending-start state when the
    /// player channel accepted the command. On a closed channel the failure is
    /// surfaced as a localized `Error` + toast instead of leaving `Loading`.
    fn dispatch_play(&mut self, track_id: u64, source: PlaySource) -> bool {
        // The playback attempt is the token echoed back on `Started`; a stale
        // acknowledgment from an older attempt carries a different token.
        let token = self.playback.attempt;
        if self.send_player(PlayerCmd::Play {
            track_id,
            source,
            token,
        }) {
            self.mark_awaiting_start(false);
            true
        } else {
            self.fail_player_dispatch();
            false
        }
    }

    fn fail_player_dispatch(&mut self) {
        self.radio_confirm_attempt = None;
        self.clear_awaiting_start();
        self.playback.play_request = None;
        self.playback.quality = None;
        self.playback.current_source = None;
        self.playback.position_at = None;
        self.clear_prefetch();
        let message = i18n::strings(self.lang).playback_error.to_owned();
        self.toast(ToastLevel::Error, message.clone());
        self.playback.status = PlaybackStatus::Error(message);
        self.mark_session_dirty();
    }

    /// Local-download playback hook (downloads land in Task 19): returns the
    /// downloaded file for `track_id` when available.
    fn downloads_lookup(&self, _track_id: u64) -> Option<std::path::PathBuf> {
        None
    }

    /// Marks the session snapshot dirty only when there is something to persist
    /// for a signed-in owner (never for signed-out profiles or foreign users).
    fn mark_session_dirty(&mut self) {
        if session_owner(&self.config).is_some()
            && (!self.queue.is_empty() || self.playback.track.is_some())
        {
            self.session_dirty = true;
        }
    }

    /// Drops all prefetch bookkeeping (queued next entry and in-flight resolve).
    fn clear_prefetch(&mut self) {
        self.playback.prefetched = None;
        self.playback.prefetch_request = None;
        self.playback.prefetch_attempt = 0;
        self.playback.prefetched_attempt = 0;
    }

    /// Revokes playback authority when the session ends (sign-out / expiry):
    /// stops mpv, drops any queued next entry, clears the queue and now-playing
    /// state, revokes accepted cover downloads (queued/in-flight old-generation
    /// work can neither contact its origin nor publish) and discards cached
    /// sources so nothing can be replayed. The old owner's `session.json` is
    /// left untouched (signed out again).
    fn withdraw_playback_for_session_end(&mut self) {
        self.radio_intent = None;
        self.radio_confirm_attempt = None;
        self.covers.cancel_pending();
        self.send_player(PlayerCmd::Stop);
        self.send_player(PlayerCmd::ClearNext);
        let volume = self.playback.volume;
        let attempt = self.playback.attempt.wrapping_add(1);
        self.clear_lyrics_state();
        self.pending
            .retain(|_, kind| !matches!(kind, PendingKind::Lyrics { .. }));
        self.queue = Queue::new(self.config.prefs.shuffle, self.config.prefs.repeat);
        self.playback = PlaybackUi {
            volume,
            attempt,
            ..PlaybackUi::default()
        };
        self.session_dirty = false;
        self.last_session_save = Instant::now();
        self.session_restore_retry_at = None;
        self.session_restore_awaiting_owner = false;
    }

    /// Re-scopes session playback after a fresh login: adopts `session.json`
    /// only when it belongs to the newly signed-in user, otherwise starts clean.
    /// A contended load schedules a retry; a login that still lacks `user_id`
    /// waits for same-generation metadata to identify the owner.
    fn rescope_session_after_login(&mut self) {
        self.withdraw_playback_for_session_end();
        self.session_restore_retry_at = None;
        self.session_restore_awaiting_owner = false;
        if session_owner(&self.config).is_none() {
            self.session_restore_awaiting_owner = session_tokens_present(&self.config);
            self.session_dirty = false;
            self.last_session_save = Instant::now();
            return;
        }
        self.try_restore_session_snapshot();
        self.session_dirty = false;
        self.last_session_save = Instant::now();
    }

    /// Playback has not been touched by the user since the clean login/startup
    /// state: late session snapshots may still be adopted.
    fn playback_untouched(&self) -> bool {
        self.queue.is_empty()
            && self.playback.track.is_none()
            && self.playback.status == PlaybackStatus::Stopped
            && self.playback.current_source.is_none()
    }

    /// Attempts an owner-scoped restore (startup Busy retry / fresh-login
    /// re-scope / delayed account metadata). Applies the snapshot only while
    /// the signed-in owner is current and playback is still untouched.
    fn try_restore_session_snapshot(&mut self) {
        if session_owner(&self.config).is_none() {
            // Still waiting for account metadata; keep the awaiting flag.
            return;
        }
        self.session_restore_awaiting_owner = false;
        if !self.playback_untouched() {
            self.session_restore_retry_at = None;
            return;
        }
        match session::load_session_outcome(&self.paths) {
            session::LoadOutcome::Loaded(saved) => {
                self.session_restore_retry_at = None;
                let volume = self.playback.volume;
                if let Some((queue, mut playback)) =
                    restore_session_for_owner(saved, &mut self.config)
                {
                    playback.volume = volume;
                    self.queue = queue;
                    self.playback = playback;
                    self.session_dirty = false;
                    self.last_session_save = Instant::now();
                    self.request_lyrics_for_current();
                }
            }
            session::LoadOutcome::Busy => {
                self.session_restore_retry_at =
                    Some(Instant::now() + SESSION_RESTORE_RETRY_INTERVAL);
            }
            session::LoadOutcome::Missing | session::LoadOutcome::Corrupt => {
                self.session_restore_retry_at = None;
            }
        }
    }

    /// Queues a transient localized toast for the bottom-left overlay.
    pub fn toast(&mut self, level: ToastLevel, text: impl Into<String>) {
        self.toasts.push(level, text);
    }

    /// Current playback position in seconds: `position_base` plus elapsed time
    /// while playing, clamped to `[0, duration]` and frozen otherwise.
    pub fn current_position(&self) -> f64 {
        let p = &self.playback;
        let playing = p.status == PlaybackStatus::Playing;
        let elapsed = if playing {
            p.position_at
                .map(|at| at.elapsed().as_secs_f64())
                .unwrap_or(0.0)
        } else {
            0.0
        };
        crate::ui::now_playing::interpolated_position(p.position_base, elapsed, playing, p.duration)
    }

    /// Track id currently shown by the playback bar (falling back to the queue
    /// cursor before the first resolve is dispatched).
    fn current_playback_track_id(&self) -> Option<u64> {
        self.playback
            .track
            .as_ref()
            .map(|track| track.id)
            .or_else(|| self.queue.current().map(|track| track.id))
    }

    /// Requests lyrics for the current queue entry when its state is not
    /// already known for that track id. No current entry clears the lyrics
    /// state. A closed worker channel settles immediately into a localized
    /// error instead of leaving the panel Loading forever.
    pub fn request_lyrics_for_current(&mut self) {
        let Some(track_id) = self.queue.current().map(|track| track.id) else {
            self.clear_lyrics_state();
            return;
        };
        if self.lyrics.track_id() == Some(track_id) {
            return;
        }
        self.lyrics = LyricsState::Loading { track_id };
        match self.try_send(
            ApiRequest::Lyrics { track_id },
            PendingKind::Lyrics { track_id },
        ) {
            Some(request_id) => self.lyrics_request = Some((request_id, track_id)),
            None => {
                self.lyrics_request = None;
                let message = i18n::strings(self.lang).lyrics_error.to_owned();
                self.lyrics = LyricsState::Error { track_id, message };
            }
        }
    }

    /// Applies a `Lyrics` response only when it belongs to the active request
    /// and the still-current track. Empty synced+plain payloads become
    /// `NotFound`; failures and unexpected payloads become a localized short
    /// error (no toast, no token logging).
    fn handle_lyrics_response(
        &mut self,
        id: RequestId,
        track_id: u64,
        result: Result<ApiPayload, ApiError>,
    ) {
        if self.lyrics_request != Some((id, track_id)) {
            return;
        }
        self.lyrics_request = None;
        if self.current_playback_track_id() != Some(track_id)
            || !matches!(self.lyrics, LyricsState::Loading { track_id: loading } if loading == track_id)
        {
            return;
        }
        match result {
            Ok(ApiPayload::Lyrics(resp)) => {
                let parsed = lyrics::parse_lyrics(&resp);
                if parsed.synced.is_empty() && parsed.plain.is_none() {
                    self.lyrics = LyricsState::NotFound { track_id };
                } else {
                    self.lyrics = LyricsState::Loaded {
                        track_id,
                        lyrics: parsed,
                    };
                }
            }
            Ok(_) => {
                tracing::warn!("respuesta inesperada al cargar las letras");
                let message = i18n::strings(self.lang).lyrics_error.to_owned();
                self.lyrics = LyricsState::Error { track_id, message };
            }
            Err(_) => {
                tracing::warn!("no se pudieron cargar las letras");
                let message = i18n::strings(self.lang).lyrics_error.to_owned();
                self.lyrics = LyricsState::Error { track_id, message };
            }
        }
    }

    /// Drops lyrics state and in-flight tracking (queue stopped/session end).
    fn clear_lyrics_state(&mut self) {
        self.lyrics = LyricsState::Empty;
        self.lyrics_request = None;
    }

    /// Worker disappeared: settle a pending lyrics load into the short error
    /// state and release its pending entry.
    fn settle_lyrics_on_worker_disconnect(&mut self) {
        if let LyricsState::Loading { track_id } = self.lyrics {
            let message = i18n::strings(self.lang).lyrics_error.to_owned();
            self.lyrics = LyricsState::Error { track_id, message };
        }
        self.lyrics_request = None;
        self.pending
            .retain(|_, kind| !matches!(kind, PendingKind::Lyrics { .. }));
    }

    /// Resolves the stream for `track` (or reuses a downloaded local file) and
    /// starts it: retires the current mpv lifecycle, sets `Loading` and waits
    /// for the new attempt's `Started`.
    pub fn start_track(&mut self, track: QueueTrack) {
        self.begin_track(track, true);
    }

    /// Natural-EOF advance: mpv already ended the previous entry and is waiting
    /// for the next `Play` (or transitioning itself), so no `Stop` is sent.
    fn start_track_natural(&mut self, track: QueueTrack) {
        self.begin_track(track, false);
    }

    fn begin_track(&mut self, track: QueueTrack, retire_current: bool) {
        // A new attempt always invalidates any pending radio confirmation.
        self.radio_confirm_attempt = None;
        self.playback.attempt = self.playback.attempt.wrapping_add(1);
        self.clear_awaiting_start();
        if retire_current {
            // Manual selection replacement: retire the previous mpv lifecycle
            // immediately so its EOF/polls cannot advance or corrupt the new
            // selection while its stream is still resolving.
            self.send_player(PlayerCmd::Stop);
            self.send_player(PlayerCmd::ClearNext);
        }
        self.playback.play_request = None;
        self.clear_prefetch();
        self.playback.track = Some(track.clone());
        self.mark_session_dirty();
        self.playback.status = PlaybackStatus::Loading;
        self.playback.quality = None;
        self.playback.current_source = None;
        self.playback.position_base = 0.0;
        self.playback.position_at = None;
        self.playback.resume_at = None;
        self.playback.duration = track.duration as f64;

        // Downloaded tracks play from disk immediately (Task 19 hook).
        if let Some(path) = self.downloads_lookup(track.id) {
            self.playback.current_source = Some(PlaySource::Local(path.clone()));
            self.dispatch_play(track.id, PlaySource::Local(path));
            self.request_lyrics_for_current();
            return;
        }

        let req = self.send(
            ApiRequest::ResolveStream {
                track_id: track.id,
                quality: self.config.prefs.quality_pref,
            },
            PendingKind::PlayNow { track_id: track.id },
        );
        self.playback.play_request = Some((req, track.id));
        self.request_lyrics_for_current();
    }

    /// Replaces the queue with `tracks`, selects `start` and begins playback.
    /// `shuffle` is applied before `play_now` so `start` stays first.
    #[allow(dead_code)] // Wired by the view tasks (albums, playlists, search).
    pub fn play_now(&mut self, tracks: &[Track], start: usize, shuffle: bool) {
        // An explicit playback selection supersedes any pending radio intent
        // and cancels an unconfirmed radio start. (The radio response handler
        // re-arms `radio_confirm_attempt` for its own fresh attempt.)
        self.radio_intent = None;
        self.radio_confirm_attempt = None;
        let queue_tracks: Vec<QueueTrack> = tracks.iter().map(QueueTrack::from).collect();
        if shuffle != self.queue.shuffle_enabled() {
            self.queue.toggle_shuffle();
            self.config.prefs.shuffle = self.queue.shuffle_enabled();
            self.persist_prefs();
        }
        let current = self.queue.play_now(&queue_tracks, start);
        match current {
            Some(track) => self.start_track(track),
            None => self.stop_playback_internal(),
        }
    }

    /// Appends tracks to the queue and refreshes the prefetched next entry.
    #[allow(dead_code)] // Wired by the view tasks (add to queue).
    pub fn enqueue_tracks(&mut self, tracks: &[Track]) {
        // The user changed the queue: a pending radio response must no longer
        // replace it.
        self.radio_intent = None;
        let queue_tracks: Vec<QueueTrack> = tracks.iter().map(QueueTrack::from).collect();
        self.queue.enqueue(&queue_tracks);
        self.mark_session_dirty();
        self.update_prefetch();
    }

    /// Inserts `track` right after the current entry and refreshes the prefetch.
    #[allow(dead_code)] // Wired by the view tasks ("play next").
    pub fn play_next_track(&mut self, track: &Track) {
        // Inserting a track changes the queue: supersede pending radio intent.
        self.radio_intent = None;
        self.queue.play_next(QueueTrack::from(track));
        self.mark_session_dirty();
        self.update_prefetch();
    }

    /// Moves the entry at `order_pos` one slot earlier in playback order.
    /// Out-of-range and first-position moves are no-ops.
    pub fn queue_move_up(&mut self, order_pos: usize) {
        if order_pos == 0 || order_pos >= self.queue.len() {
            return;
        }
        self.queue.move_order(order_pos, order_pos - 1);
        self.update_prefetch();
        self.mark_session_dirty();
    }

    /// Moves the entry at `order_pos` one slot later in playback order.
    /// Out-of-range and last-position moves are no-ops.
    pub fn queue_move_down(&mut self, order_pos: usize) {
        if order_pos >= self.queue.len() || order_pos + 1 >= self.queue.len() {
            return;
        }
        self.queue.move_order(order_pos, order_pos + 1);
        self.update_prefetch();
        self.mark_session_dirty();
    }

    /// Removes the entry at `order_pos`. Removing the current entry starts the
    /// next one (`CurrentAdvanced`) or stops playback cleanly (`CurrentStopped`,
    /// clearing the bar and lyrics). Out-of-range positions are no-ops.
    pub fn queue_remove(&mut self, order_pos: usize) {
        if order_pos >= self.queue.len() {
            return;
        }
        match self.queue.remove_at(order_pos) {
            RemoveResult::Removed => {
                self.update_prefetch();
                self.mark_session_dirty();
            }
            RemoveResult::CurrentAdvanced(track) => {
                // start_track retires the old lifecycle, resolves the new
                // current stream and requests its lyrics.
                self.start_track(track);
            }
            RemoveResult::CurrentStopped => {
                // Empties the now-playing state, sends Stop + ClearNext and
                // clears lyrics because the queue has no current entry.
                self.stop_playback_internal();
                self.update_prefetch();
                if session_owner(&self.config).is_some() {
                    // Persist the emptied queue even though `mark_session_dirty`
                    // guards on non-empty queue/playback content.
                    self.session_dirty = true;
                }
            }
        }
    }

    /// Makes the entry at `order_pos` current and starts it; out-of-range
    /// positions are a no-op.
    pub fn queue_jump(&mut self, order_pos: usize) {
        if let Some(track) = self.queue.jump_to(order_pos) {
            self.start_track(track);
        }
    }

    /// Drops every upcoming entry while keeping history and the current track
    /// playing; refreshes the prefetch (which clears mpv's queued next entry).
    /// No-op when there is nothing upcoming.
    pub fn queue_clear_upcoming(&mut self) {
        if self.queue.upcoming().is_empty() {
            return;
        }
        self.queue.clear_upcoming();
        self.update_prefetch();
        self.mark_session_dirty();
    }

    /// Toggles pause on the active mpv session. On a restored (paused, not yet
    /// resolved) or stopped/failed track it resolves and starts the current
    /// entry, preserving a restored resume position.
    pub fn toggle_play_pause(&mut self) {
        match self.playback.status {
            PlaybackStatus::Playing | PlaybackStatus::Paused => {
                if self.playback.current_source.is_some() {
                    self.send_player(PlayerCmd::TogglePause);
                } else if let Some(track) = self.queue.current().cloned() {
                    self.radio_intent = None;
                    self.radio_confirm_attempt = None;
                    let resume = self.playback.resume_at;
                    self.start_track(track);
                    self.playback.resume_at = resume;
                }
            }
            PlaybackStatus::Loading => {}
            PlaybackStatus::Stopped | PlaybackStatus::Error(_) => {
                if let Some(track) = self.queue.current().cloned() {
                    self.radio_intent = None;
                    self.radio_confirm_attempt = None;
                    let resume = self.playback.resume_at;
                    self.start_track(track);
                    self.playback.resume_at = resume;
                }
            }
        }
    }

    /// Manual next: advances the queue (never replays under repeat-track) and
    /// either retires the current lifecycle and starts the next entry, or stops
    /// at the end of the queue.
    pub fn next_manual(&mut self) {
        self.radio_intent = None;
        self.radio_confirm_attempt = None;
        match self.queue.advance(false) {
            NextAction::Play(track) => self.start_track(track),
            NextAction::ReplayCurrent => self.replay_current_inner(true),
            NextAction::Stop => self.stop_playback_internal(),
        }
    }

    /// Previous button: restarts the current track after 3 s (or at the start
    /// of the order), otherwise moves back one entry.
    pub fn previous_manual(&mut self) {
        self.radio_intent = None;
        self.radio_confirm_attempt = None;
        let position = self.current_position();
        match self.queue.previous(position) {
            NextAction::Play(track) => self.start_track(track),
            NextAction::ReplayCurrent => self.replay_current_inner(true),
            NextAction::Stop => self.stop_playback_internal(),
        }
    }

    /// Seeks to `secs` clamped to `[0, duration]`. With an active mpv source it
    /// sends `Seek`; on a restored/loading track it updates the resume point.
    pub fn seek_to(&mut self, secs: f64) {
        if !secs.is_finite() || self.playback.track.is_none() {
            return;
        }
        let duration = self.playback.duration.max(0.0);
        let target = secs.clamp(0.0, duration);
        self.playback.position_base = target;
        self.playback.position_at = if self.playback.status == PlaybackStatus::Playing {
            Some(Instant::now())
        } else {
            None
        };
        match self.playback.status {
            PlaybackStatus::Playing | PlaybackStatus::Paused
                if self.playback.current_source.is_some() =>
            {
                self.send_player(PlayerCmd::Seek(target));
                self.playback.resume_at = None;
            }
            PlaybackStatus::Loading => {
                // mpv will start soon: seek once `Started` arrives.
                self.playback.resume_at = (target > 1.0).then_some(target);
            }
            PlaybackStatus::Playing | PlaybackStatus::Paused => {
                // Restored track without an mpv source yet: remember resume.
                self.playback.resume_at = (target > 1.0).then_some(target);
            }
            PlaybackStatus::Stopped | PlaybackStatus::Error(_) => {}
        }
        self.mark_session_dirty();
    }

    /// Toggles shuffle, persists the preference and refreshes the prefetch
    /// (mpv's queued next entry is replaced/dropped by `update_prefetch`).
    pub fn toggle_shuffle_pref(&mut self) {
        self.queue.toggle_shuffle();
        self.config.prefs.shuffle = self.queue.shuffle_enabled();
        self.persist_prefs();
        self.update_prefetch();
        self.mark_session_dirty();
    }

    /// Cycles repeat Off -> Queue -> Track -> Off, persists and refreshes the
    /// prefetch.
    pub fn cycle_repeat_pref(&mut self) {
        let next = match self.queue.repeat_mode() {
            RepeatMode::Off => RepeatMode::Queue,
            RepeatMode::Queue => RepeatMode::Track,
            RepeatMode::Track => RepeatMode::Off,
        };
        self.queue.set_repeat(next);
        self.config.prefs.repeat = next;
        self.persist_prefs();
        self.update_prefetch();
        self.mark_session_dirty();
    }

    /// Keeps mpv's queued next entry in sync with `queue.peek_next(true)`:
    /// a matching prefetch is a no-op, a different target drops the previous
    /// `SetNext` and resolves the new next track, and ReplayCurrent/Stop clear
    /// the queued next entry.
    pub fn update_prefetch(&mut self) {
        if matches!(
            self.playback.status,
            PlaybackStatus::Stopped | PlaybackStatus::Error(_)
        ) {
            // Nothing is playing in mpv: drop stale prefetch state without
            // issuing a network request.
            if self.playback.prefetched.is_some() || self.playback.prefetch_request.is_some() {
                self.send_player(PlayerCmd::ClearNext);
                self.clear_prefetch();
            }
            return;
        }
        match self.queue.peek_next(true) {
            PeekNext::Track(track) => {
                if self.playback.prefetched_attempt == self.playback.attempt
                    && matches!(&self.playback.prefetched, Some((id, _)) if *id == track.id)
                {
                    return;
                }
                if self.playback.prefetch_attempt == self.playback.attempt
                    && matches!(self.playback.prefetch_request, Some((_, id)) if id == track.id)
                {
                    return;
                }
                // Desired next differs from what mpv may hold (or a previous
                // resolve is in flight for another track): drop it first.
                self.send_player(PlayerCmd::ClearNext);
                self.clear_prefetch();
                let req = self.send(
                    ApiRequest::ResolveStream {
                        track_id: track.id,
                        quality: self.config.prefs.quality_pref,
                    },
                    PendingKind::PrefetchNext { track_id: track.id },
                );
                self.playback.prefetch_request = Some((req, track.id));
                self.playback.prefetch_attempt = self.playback.attempt;
            }
            PeekNext::ReplayCurrent | PeekNext::Stop => {
                self.send_player(PlayerCmd::ClearNext);
                self.clear_prefetch();
            }
        }
    }

    /// Updates volume (0-100) in prefs and mpv, remembering the last non-zero
    /// level for mute/unmute. Volume is a preference, not session playback
    /// state, so it never dirties `session.json`.
    pub fn set_volume(&mut self, volume: u8) {
        let volume = volume.min(100);
        self.playback.volume = volume;
        self.config.prefs.volume = volume;
        if volume > 0 {
            self.volume_before_mute = volume;
        }
        self.send_player(PlayerCmd::SetVolume(volume));
    }

    /// Mute button: toggles between 0 and the previous non-zero volume.
    pub fn toggle_mute(&mut self) {
        let target = if self.playback.volume == 0 {
            self.volume_before_mute.max(1)
        } else {
            self.volume_before_mute = self.playback.volume;
            0
        };
        self.set_volume(target);
        self.persist_prefs();
    }

    /// Persists the latest configuration through the ordered conditional
    /// writer (same path as language changes).
    pub fn persist_prefs(&mut self) {
        self.renewal_desired = true;
        self.sync_session_disk();
    }

    /// Queue button in the now-playing bar: opens the queue tab, or closes the
    /// panel when it is already showing the queue.
    pub fn toggle_queue_panel(&mut self) {
        let prefs = &mut self.config.prefs;
        if prefs.queue_panel_open && prefs.right_panel_tab == RightPanelTab::Queue {
            prefs.queue_panel_open = false;
        } else {
            prefs.queue_panel_open = true;
            prefs.right_panel_tab = RightPanelTab::Queue;
        }
        self.persist_prefs();
    }

    /// Lyrics button in the now-playing bar: opens the lyrics tab, or closes
    /// the panel when it is already showing lyrics.
    pub fn toggle_lyrics_panel(&mut self) {
        let prefs = &mut self.config.prefs;
        if prefs.queue_panel_open && prefs.right_panel_tab == RightPanelTab::Lyrics {
            prefs.queue_panel_open = false;
        } else {
            prefs.queue_panel_open = true;
            prefs.right_panel_tab = RightPanelTab::Lyrics;
        }
        self.persist_prefs();
    }

    /// Position persisted in `session.json`: a pending resume point (restored
    /// session or seek while loading) wins over the zeroed `position_base`
    /// while `Loading`; after `Started` clears `resume_at` the live position is
    /// used.
    pub fn session_position(&self) -> f64 {
        self.playback
            .resume_at
            .unwrap_or_else(|| self.current_position())
    }

    /// Nonblocking session save (autosave/UI path): writes the current queue
    /// snapshot and position scoped to the signed-in owner. A held session lock
    /// or a foreign on-disk profile keeps the dirty flag set for a later retry;
    /// signed-out profiles and empty queues never write.
    pub fn save_session_now(&mut self) {
        self.persist_session(false);
    }

    /// Blocking session save (explicit/exit path, Task 21): waits for the
    /// session lock and applies the same owner/empty guards.
    #[allow(dead_code)] // Wired by the Task 21 exit path.
    pub fn save_session_blocking(&mut self) {
        self.persist_session(true);
    }

    fn persist_session(&mut self, blocking: bool) {
        let Some(owner) = session_owner(&self.config) else {
            self.session_dirty = false;
            self.last_session_save = Instant::now();
            return;
        };
        if self.queue.is_empty() && self.playback.track.is_none() {
            self.session_dirty = false;
            self.last_session_save = Instant::now();
            return;
        }
        let session = SessionFile {
            queue: self.queue.snapshot(),
            position_secs: self.session_position(),
            owner_user_id: Some(owner),
        };
        let outcome = if blocking {
            session::save_session(&self.paths, &session)
        } else {
            session::try_save_session(&self.paths, &session)
        };
        match outcome {
            Ok(session::SaveOutcome::Saved) => self.session_dirty = false,
            Ok(session::SaveOutcome::SkippedBusy) => {
                // Keep dirty: the next autosave interval retries.
                tracing::debug!("session.lock ocupado; se reintentará el autosave");
            }
            Ok(session::SaveOutcome::SkippedOwnerMismatch) => {
                // config.json on disk belongs to another account: never overwrite.
                tracing::info!(
                    "session.json no se guarda: config.json en disco pertenece a otra cuenta"
                );
            }
            Err(err) => tracing::warn!("no se pudo guardar la sesión: {err}"),
        }
        self.last_session_save = Instant::now();
    }

    /// Blocking, deadline-bounded owner-checked session flush for application
    /// exit (wired into `graceful_shutdown`). Skips clean/signed-out/empty
    /// sessions and never exceeds the shutdown budget.
    fn save_session_on_exit(&mut self, deadline: Instant) {
        if !self.session_dirty {
            return;
        }
        let Some(owner) = session_owner(&self.config) else {
            self.session_dirty = false;
            return;
        };
        if self.queue.is_empty() && self.playback.track.is_none() {
            self.session_dirty = false;
            return;
        }
        let session = SessionFile {
            queue: self.queue.snapshot(),
            position_secs: self.session_position(),
            owner_user_id: Some(owner),
        };
        match session::save_session_until(&self.paths, &session, deadline) {
            Ok(session::SaveOutcome::Saved) => self.session_dirty = false,
            Ok(session::SaveOutcome::SkippedOwnerMismatch) => {
                tracing::info!(
                    "session.json no se guarda al salir: config.json en disco pertenece a otra cuenta"
                );
            }
            Ok(session::SaveOutcome::SkippedBusy) => {
                tracing::warn!("session.lock ocupado al salir; sesión sin guardar");
            }
            Err(err) => {
                tracing::error!(reason = %err, "no se pudo guardar la sesión al salir");
            }
        }
        self.last_session_save = Instant::now();
    }

    /// Time until the next session autosave wakeup, or `None` when there is
    /// nothing dirty to persist. A failed save keeps the session dirty, so the
    /// retry is scheduled one normal interval after the failed attempt.
    pub fn session_autosave_delay(&self, elapsed_since_last_save: Duration) -> Option<Duration> {
        if !self.session_dirty {
            return None;
        }
        Some(
            SESSION_AUTOSAVE_INTERVAL
                .saturating_sub(elapsed_since_last_save)
                .max(Duration::from_millis(1)),
        )
    }

    fn autosave_session_if_due(&mut self) {
        if self.session_dirty && self.last_session_save.elapsed() >= SESSION_AUTOSAVE_INTERVAL {
            self.save_session_now();
        }
    }

    /// Watchdog for a pending `Started` confirmation: once the bounded timeout
    /// elapses, falls back to one explicit `start_track` for the current track.
    pub fn poll_playback_watchdog(&mut self) -> bool {
        self.poll_playback_watchdog_at(Instant::now())
    }

    fn poll_playback_watchdog_at(&mut self, now: Instant) -> bool {
        if !self.playback.awaiting_start {
            return false;
        }
        let Some(since) = self.playback.awaiting_since else {
            return false;
        };
        if !awaiting_start_expired(now, since) {
            return false;
        }
        if !self.playback.watchdog_retried {
            // One explicit recovery per awaited lifecycle: the flag survives
            // the recovery Play dispatch until its own Started confirms (or the
            // user selects another track), so a silent player cannot loop the
            // watchdog. Preserve a pending resume point across the retry so its
            // Started still seeks to the saved position.
            self.playback.watchdog_retried = true;
            tracing::warn!("Started no confirmado a tiempo; reintentando Play explícito");
            let resume = self.playback.resume_at;
            if let Some(track) = self
                .playback
                .track
                .clone()
                .or_else(|| self.queue.current().cloned())
            {
                self.start_track(track);
                self.playback.resume_at = resume;
                self.playback.watchdog_retried = true;
            } else {
                self.stop_playback_internal();
            }
            return true;
        }
        // The single explicit retry was already used and its accepted Play
        // still produced neither confirmation nor an error: leave Loading for
        // a terminal, manually retryable Error instead of looping forever.
        self.fail_awaiting_start_watchdog();
        true
    }

    /// Terminal watchdog exhaustion: stop mpv, clear unconfirmed playback
    /// state and surface a localized Error so Play/Pause can manually retry
    /// the selected track. Keeps a pending resume point (and frozen position)
    /// for that retry.
    fn fail_awaiting_start_watchdog(&mut self) {
        tracing::warn!("watchdog de Started agotado; se requiere reintento manual");
        self.radio_confirm_attempt = None;
        self.send_player(PlayerCmd::Stop);
        self.send_player(PlayerCmd::ClearNext);
        self.playback.attempt = self.playback.attempt.wrapping_add(1);
        let resume = self.playback.resume_at;
        let frozen = resume.unwrap_or_else(|| self.current_position());
        self.clear_awaiting_start();
        self.playback.play_request = None;
        self.clear_prefetch();
        self.playback.current_source = None;
        self.playback.quality = None;
        self.playback.position_base = frozen;
        self.playback.position_at = None;
        self.playback.resume_at = resume;
        let message = i18n::strings(self.lang).playback_error.to_owned();
        self.toast(ToastLevel::Error, message.clone());
        self.playback.status = PlaybackStatus::Error(message);
        self.mark_session_dirty();
    }

    /// Retries a session load that previously hit lock contention when due.
    /// Returns true if a load was attempted.
    pub fn poll_session_restore(&mut self) -> bool {
        let Some(retry_at) = self.session_restore_retry_at else {
            return false;
        };
        if Instant::now() < retry_at {
            return false;
        }
        self.session_restore_retry_at = None;
        self.try_restore_session_snapshot();
        true
    }

    /// Drains every queued player-worker event in order.
    pub fn drain_player_events(&mut self) {
        loop {
            match self.player_rx.try_recv() {
                Ok(ev) => self.handle_player_event(ev),
                Err(tokio::sync::mpsc::error::TryRecvError::Empty) => break,
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => break,
            }
        }
    }

    /// Telemetry (`Paused`/`Position`/`Duration`) from mpv is only trusted for
    /// the confirmed live lifecycle, never while `Started` is pending or for a
    /// restored/stopped track.
    fn live_mpv_events_accepted(&self) -> bool {
        !self.playback.awaiting_start && self.playback.current_source.is_some()
    }

    /// `Error`/`Unavailable` only matter while a dispatched `Play` awaits its
    /// `Started` (including retries after an error) or while a live mpv session
    /// owns the current track.
    fn playback_lifecycle_active(&self) -> bool {
        self.playback.awaiting_start
            || (self.playback.current_source.is_some()
                && matches!(
                    self.playback.status,
                    PlaybackStatus::Playing | PlaybackStatus::Paused | PlaybackStatus::Error(_)
                ))
    }

    /// Central handler for player-worker events (`mpv` lifecycle + state).
    pub fn handle_player_event(&mut self, ev: PlayerEvent) {
        match ev {
            PlayerEvent::Started { token } => self.handle_player_started(token),
            PlayerEvent::TrackEnded => self.handle_track_ended(),
            PlayerEvent::Paused(paused) => {
                // Ignore stale pause replies while Loading/awaiting start or
                // for a stopped/restored track without a live mpv session.
                if self.playback.track.is_none()
                    || !self.live_mpv_events_accepted()
                    || !matches!(
                        self.playback.status,
                        PlaybackStatus::Playing | PlaybackStatus::Paused
                    )
                {
                    return;
                }
                // Freeze/continue interpolation from the live position.
                let current = self.current_position();
                self.playback.position_base = current;
                self.playback.position_at = Some(Instant::now());
                self.playback.status = if paused {
                    PlaybackStatus::Paused
                } else {
                    PlaybackStatus::Playing
                };
                self.mark_session_dirty();
            }
            PlayerEvent::Position(p) => {
                // Stale polls from a previous/superseded entry must not move a
                // track that is loading, awaiting start or already stopped.
                if self.live_mpv_events_accepted()
                    && matches!(
                        self.playback.status,
                        PlaybackStatus::Playing | PlaybackStatus::Paused
                    )
                    && p.is_finite()
                    && p >= 0.0
                {
                    self.playback.position_base = p;
                    self.playback.position_at = Some(Instant::now());
                    self.mark_session_dirty();
                }
            }
            PlayerEvent::Duration(d) => {
                if self.live_mpv_events_accepted()
                    && matches!(
                        self.playback.status,
                        PlaybackStatus::Playing | PlaybackStatus::Paused
                    )
                    && d.is_finite()
                    && d >= 0.0
                {
                    self.playback.duration = d;
                }
            }
            PlayerEvent::Volume(volume) => {
                self.playback.volume = volume.min(100);
                self.config.prefs.volume = self.playback.volume;
                if volume > 0 {
                    self.volume_before_mute = volume;
                }
            }
            PlayerEvent::SampleRate(_) | PlayerEvent::Codec(_) => {}
            PlayerEvent::Error(msg) => {
                // Reject errors from a superseded/stopped lifecycle.
                if !self.playback_lifecycle_active() {
                    return;
                }
                tracing::warn!("mpv informó un error de reproducción");
                self.radio_confirm_attempt = None;
                let current = self.current_position();
                self.playback.position_base = current;
                self.playback.position_at = None;
                self.playback.status = PlaybackStatus::Error(msg);
                let message = i18n::strings(self.lang).playback_error.to_owned();
                self.toast(ToastLevel::Error, message);
                self.mark_session_dirty();
            }
            PlayerEvent::Unavailable(msg) => {
                if !self.playback_lifecycle_active() {
                    return;
                }
                tracing::warn!("mpv no está disponible");
                self.radio_confirm_attempt = None;
                let current = self.current_position();
                self.playback.position_base = current;
                self.playback.position_at = None;
                self.playback.status = PlaybackStatus::Error(msg);
                let s = i18n::strings(self.lang);
                self.toast(
                    ToastLevel::Error,
                    format!("{}: {}", s.mpv_missing_title, s.mpv_missing_body),
                );
                self.mark_session_dirty();
            }
            PlayerEvent::NextFailed(reason) => {
                tracing::warn!(reason = %reason, "mpv rechazó la pista precargada");
                // If the rejected append belongs to a gaplessly adopted track
                // that never confirmed `Started`, recover by resolving it
                // explicitly instead of leaving a phantom Playing state.
                let gapless_rejected =
                    self.playback.awaiting_start && self.playback.awaiting_gapless;
                self.clear_prefetch();
                if gapless_rejected {
                    if let Some(track) = self
                        .playback
                        .track
                        .clone()
                        .or_else(|| self.queue.current().cloned())
                    {
                        self.start_track(track);
                    } else {
                        self.stop_playback_internal();
                    }
                }
            }
        }
    }

    fn handle_player_started(&mut self, token: u64) {
        if self.playback.status == PlaybackStatus::Stopped {
            // Late `file-loaded` from a stopped/superseded lifecycle: ignore.
            return;
        }
        if self.playback.awaiting_start {
            // Confirmation of the current attempt (Play dispatched, gapless
            // prefetch adopted, or a retried Play after a worker error). An
            // acknowledgment carrying another attempt's token (e.g. queued
            // before the worker processed the new Stop/Play) is stale and must
            // neither confirm this attempt nor announce radio playback.
            if token != self.playback.attempt {
                return;
            }
            self.clear_awaiting_start();
            self.playback.status = PlaybackStatus::Playing;
            self.playback.position_at = Some(Instant::now());
            self.playback.consecutive_failures = 0;
            self.mark_session_dirty();
            if let Some(pos) = self.playback.resume_at.take() {
                self.playback.position_base = pos;
                self.send_player(PlayerCmd::Seek(pos));
            }
            // Radio success is only announced once mpv confirms the exact
            // playback attempt that the radio response started.
            if self.radio_confirm_attempt == Some(self.playback.attempt) {
                self.radio_confirm_attempt = None;
                let message = i18n::strings(self.lang).radio_started.to_owned();
                self.toast(ToastLevel::Success, message);
            }
            // Task 17 hooks the lyrics request for the now-playing track here.
            self.update_prefetch();
            return;
        }
        // No start pending: only a media-error recovery where mpv auto-advanced
        // to the queued prefetch entry is meaningful. Any other Started belongs
        // to a superseded/duplicate attempt and is ignored. That Started is
        // also B's confirmation, so adopt B already confirmed; it must carry
        // the token assigned to the prefetched entry (attempt + 1).
        if matches!(self.playback.status, PlaybackStatus::Error(_))
            && token == self.playback.attempt.wrapping_add(1)
            && self.playback.prefetched_attempt == self.playback.attempt
            && let PeekNext::Track(track) = self.queue.peek_next(true)
            && let Some((id, stream)) = self.playback.prefetched.clone()
            && id == track.id
        {
            let _ = self.queue.advance(true);
            self.adopt_prefetched_track(track, stream, true);
        }
    }

    fn handle_track_ended(&mut self) {
        // Natural EOF is only valid for the confirmed playing attempt: stale
        // EOFs from a replaced selection (Loading) or a gapless attempt still
        // awaiting `Started` must never advance or stop the queue.
        if self.playback.status != PlaybackStatus::Playing || self.playback.awaiting_start {
            return;
        }
        self.mark_session_dirty();
        match self.queue.peek_next(true) {
            PeekNext::ReplayCurrent => {
                // Repeat-track: no cursor change, replay the cached source.
                let _ = self.queue.advance(true);
                self.replay_current_inner(false);
            }
            PeekNext::Track(track) => {
                if self.playback.prefetched_attempt == self.playback.attempt
                    && let Some((id, stream)) = self.playback.prefetched.clone()
                    && id == track.id
                {
                    // mpv already has it queued and is gaplessly starting it.
                    let _ = self.queue.advance(true);
                    self.adopt_prefetched_track(track, stream, false);
                } else {
                    // No usable prefetch: advance and resolve the next explicitly
                    // (mpv already ended the previous entry: no Stop needed).
                    self.clear_prefetch();
                    match self.queue.advance(true) {
                        NextAction::Play(next) => self.start_track_natural(next),
                        NextAction::ReplayCurrent => self.replay_current_inner(false),
                        NextAction::Stop => self.stop_playback_internal(),
                    }
                }
            }
            PeekNext::Stop => {
                let _ = self.queue.advance(true);
                self.stop_playback_internal();
            }
        }
    }

    /// Adopts the prefetched stream as the new current track (mpv gaplessly
    /// moved to it) and refreshes the prefetch for the track after it.
    /// `confirmed` is true when adoption happens on B's own `Started` (media
    /// error auto-advance): that Started already confirms B, so B is live
    /// immediately. EOF adoption passes `false`: B waits for its `Started`
    /// (or NextFailed/watchdog recovery).
    fn adopt_prefetched_track(&mut self, track: QueueTrack, stream: StreamInfo, confirmed: bool) {
        self.radio_confirm_attempt = None;
        self.playback.attempt = self.playback.attempt.wrapping_add(1);
        self.playback.watchdog_retried = false;
        self.playback.track = Some(track.clone());
        self.playback.quality = Some(stream.clone());
        self.playback.current_source = Some(PlaySource::Stream(stream));
        self.playback.position_base = 0.0;
        self.playback.position_at = Some(Instant::now());
        self.playback.duration = track.duration as f64;
        self.playback.resume_at = None;
        self.playback.play_request = None;
        self.clear_prefetch();
        self.playback.status = PlaybackStatus::Playing;
        self.playback.consecutive_failures = 0;
        if confirmed {
            self.clear_awaiting_start();
        } else {
            self.mark_awaiting_start(true);
        }
        self.mark_session_dirty();
        self.update_prefetch();
        self.request_lyrics_for_current();
    }

    fn handle_play_now_response(
        &mut self,
        id: RequestId,
        track_id: u64,
        result: Result<ApiPayload, ApiError>,
    ) {
        if self.playback.play_request != Some((id, track_id)) {
            return;
        }
        self.playback.play_request = None;
        match result {
            Ok(ApiPayload::Stream(stream)) => {
                if self
                    .playback
                    .track
                    .as_ref()
                    .is_none_or(|t| t.id != track_id)
                {
                    return;
                }
                self.playback.quality = Some(stream.clone());
                self.playback.current_source = Some(PlaySource::Stream(stream.clone()));
                self.playback.position_base = 0.0;
                self.playback.position_at = None;
                self.dispatch_play(track_id, PlaySource::Stream(stream));
            }
            Ok(_) => {
                tracing::warn!("respuesta inesperada al resolver el stream actual");
                self.handle_current_stream_failure();
            }
            Err(_) => self.handle_current_stream_failure(),
        }
    }

    fn handle_prefetch_response(
        &mut self,
        id: RequestId,
        track_id: u64,
        result: Result<ApiPayload, ApiError>,
    ) {
        if self.playback.prefetch_request != Some((id, track_id))
            || self.playback.prefetch_attempt != self.playback.attempt
        {
            // Stale response from a superseded attempt: discard.
            return;
        }
        self.playback.prefetch_request = None;
        match result {
            Ok(ApiPayload::Stream(stream)) => {
                let still_next = matches!(
                    self.queue.peek_next(true),
                    PeekNext::Track(t) if t.id == track_id
                );
                let mpv_ready = !self.playback.awaiting_start
                    && self.playback.current_source.is_some()
                    && matches!(
                        self.playback.status,
                        PlaybackStatus::Playing | PlaybackStatus::Paused
                    );
                if still_next && mpv_ready {
                    // Gapless adoption (or media-error auto-advance) bumps the
                    // attempt by exactly one; the prefetched entry carries that
                    // future token so its Started matches the adopted attempt.
                    let token = self.playback.attempt.wrapping_add(1);
                    self.send_player(PlayerCmd::SetNext {
                        track_id,
                        source: PlaySource::Stream(stream.clone()),
                        token,
                    });
                    self.playback.prefetched = Some((track_id, stream));
                    self.playback.prefetched_attempt = self.playback.attempt;
                }
            }
            Ok(_) => {}
            Err(_) => {
                // Non-fatal: EOF resolves the next track explicitly.
                self.playback.prefetched = None;
                self.playback.prefetched_attempt = 0;
            }
        }
    }

    /// Current-track stream resolution failed: surface a toast and apply the
    /// failure policy (skip ahead, stopping after [`MAX_STREAM_FAILURES`]).
    fn handle_current_stream_failure(&mut self) {
        // A failed stream can never confirm the pending radio start, even if
        // fallback tracks from the radio queue later begin playing.
        self.radio_confirm_attempt = None;
        let message = i18n::strings(self.lang).stream_error.to_owned();
        self.toast(ToastLevel::Error, message);
        self.playback.play_request = None;
        self.clear_prefetch();
        self.playback.quality = None;
        self.playback.current_source = None;
        self.clear_awaiting_start();
        let action = on_stream_failure(&mut self.queue, &mut self.playback.consecutive_failures);
        match action {
            // The failed attempt never dispatched a Play to mpv (the previous
            // lifecycle was already retired when it began), so advance without
            // sending another Stop/ClearNext.
            NextAction::Play(track) => self.start_track_natural(track),
            NextAction::ReplayCurrent => self.replay_current_inner(true),
            NextAction::Stop => {
                if self.queue.current().is_none() {
                    // Queue exhausted: normal stop cleanup clears the bar and
                    // the Play control becoming a no-op is correct.
                    self.stop_playback_internal();
                } else {
                    // Failure cap reached with the entry still selected: stop
                    // mpv but keep the track so Play retries it manually.
                    self.stop_at_failure_cap();
                }
            }
        }
    }

    fn stop_at_failure_cap(&mut self) {
        self.radio_confirm_attempt = None;
        self.send_player(PlayerCmd::Stop);
        self.send_player(PlayerCmd::ClearNext);
        self.playback.attempt = self.playback.attempt.wrapping_add(1);
        self.clear_awaiting_start();
        self.playback.status = PlaybackStatus::Stopped;
        self.playback.position_base = 0.0;
        self.playback.position_at = None;
        self.playback.resume_at = None;
        self.playback.consecutive_failures = 0;
        self.playback.play_request = None;
        self.clear_prefetch();
        self.mark_session_dirty();
    }

    /// Releases in-flight playback request markers for responses ignored by the
    /// session/generation gate so `Loading` can never hang forever.
    fn abandon_playback_request(&mut self, id: RequestId) {
        if self.radio_intent == Some(id) {
            self.radio_intent = None;
        }
        if self.playback.play_request.is_some_and(|(req, _)| req == id) {
            self.playback.play_request = None;
            self.clear_awaiting_start();
            if self.playback.status == PlaybackStatus::Loading {
                self.playback.status = PlaybackStatus::Stopped;
                self.playback.position_at = None;
            }
        }
        if self
            .playback
            .prefetch_request
            .is_some_and(|(req, _)| req == id)
        {
            self.playback.prefetch_request = None;
            self.playback.prefetch_attempt = 0;
        }
    }

    /// Restarts the current track: resends the cached source when available
    /// (same stream/quality), otherwise resolves it again. `retire_current` is
    /// true for manual restarts (Stop + ClearNext first) and false after a
    /// natural EOF where mpv already ended the entry.
    fn replay_current_inner(&mut self, retire_current: bool) {
        self.radio_confirm_attempt = None;
        let Some(track) = self
            .queue
            .current()
            .cloned()
            .or_else(|| self.playback.track.clone())
        else {
            self.stop_playback_internal();
            return;
        };
        self.playback.resume_at = None;
        if let Some(source) = self.playback.current_source.clone() {
            self.playback.attempt = self.playback.attempt.wrapping_add(1);
            self.clear_awaiting_start();
            if retire_current {
                self.send_player(PlayerCmd::Stop);
                self.send_player(PlayerCmd::ClearNext);
            }
            self.playback.play_request = None;
            self.clear_prefetch();
            self.playback.track = Some(track.clone());
            self.playback.status = PlaybackStatus::Loading;
            self.playback.position_base = 0.0;
            self.playback.position_at = None;
            self.dispatch_play(track.id, source);
            self.mark_session_dirty();
            self.request_lyrics_for_current();
        } else {
            self.begin_track(track, retire_current);
        }
    }

    /// Stops playback at the end of the queue / manual stop: mpv stops, any
    /// queued next entry is cleared and the bar returns to its empty state when
    /// the queue has no current entry.
    fn stop_playback_internal(&mut self) {
        self.radio_confirm_attempt = None;
        self.send_player(PlayerCmd::Stop);
        self.send_player(PlayerCmd::ClearNext);
        self.playback.attempt = self.playback.attempt.wrapping_add(1);
        self.clear_awaiting_start();
        self.playback.status = PlaybackStatus::Stopped;
        self.playback.position_base = 0.0;
        self.playback.position_at = None;
        self.playback.play_request = None;
        self.playback.resume_at = None;
        self.playback.consecutive_failures = 0;
        self.clear_prefetch();
        if self.queue.current().is_none() {
            self.playback.track = None;
            self.playback.quality = None;
            self.playback.current_source = None;
            self.playback.duration = 0.0;
            self.clear_lyrics_state();
        }
        self.mark_session_dirty();
    }

    /// Central handler for every event emitted by the API worker.
    pub fn handle_api_event(&mut self, ev: ApiEvent) {
        match ev {
            ApiEvent::LoginCode {
                attempt_id,
                user_code,
                url,
            } => {
                if self.shutting_down {
                    return;
                }
                if self.login_attempt != Some(attempt_id) {
                    return;
                }
                // Ignore codes for an attempt already cancelling/saving or
                // resolved; only a waiting/requesting form shows the code.
                if !matches!(
                    self.login,
                    LoginUiState::Requesting | LoginUiState::Waiting { .. }
                ) {
                    return;
                }
                self.login = LoginUiState::Waiting {
                    user_code,
                    url: url.clone(),
                };
                if let Err(err) = open::that(&url) {
                    tracing::warn!("no se pudo abrir el navegador: {err}");
                }
            }
            ApiEvent::LoginFinished { attempt_id, result } => {
                if self.login_attempt != Some(attempt_id) {
                    return;
                }
                match result {
                    Ok(()) => {
                        if self
                            .pending_login_save
                            .as_ref()
                            .is_some_and(|pending| pending.attempt_id == attempt_id)
                        {
                            if let Some(pending) = self.pending_login_save.as_mut() {
                                pending.worker_finished = true;
                            }
                            self.try_finish_login_success();
                        } else {
                            // Never enter Home without passing through the
                            // persistence gate (the worker always emits the
                            // login TokensUpdated before LoginFinished(Ok)).
                            self.fail_login_persistence(
                                attempt_id,
                                "login finished without a pending persistence check".to_owned(),
                            );
                        }
                    }
                    Err(code) => {
                        self.pending_login_save = None;
                        self.login_attempt = None;
                        self.login = if code == LOGIN_CANCELLED_CODE {
                            LoginUiState::Failed(String::new())
                        } else {
                            LoginUiState::Expired(code)
                        };
                    }
                }
            }
            ApiEvent::TokensUpdated {
                session_generation,
                login_attempt,
                update,
            } => match login_attempt {
                Some(attempt_id) => {
                    // Tokens from a cancelled/superseded attempt are rejected.
                    if self.login_attempt != Some(attempt_id) {
                        return;
                    }
                    // Stage a clean fresh-login candidate: previous identity
                    // fields never carry over into the new account, and the
                    // tokens are not counted as signed in until saved.
                    let mut candidate = self.config.clone();
                    candidate.clear_auth();
                    merge_token_update_into(&mut candidate, update);
                    let save_snapshot = candidate.clone();
                    let ack = self.config_writer.save_fresh(candidate.clone());
                    self.pending_login_save = Some(PendingLoginSave {
                        attempt_id,
                        session_generation,
                        staged_config: candidate,
                        save_snapshot,
                        committed: None,
                        ack: Some(ack),
                        worker_finished: false,
                        offline: false,
                    });
                    self.login = LoginUiState::Saving;
                }
                None => {
                    // A device-login save in progress is about to replace the
                    // session: late renewals of the session it supersedes are
                    // ignored, while untagged updates belonging to the NEW
                    // generation (fresh-login background `/sessions` recovery)
                    // merge into the latest staged config. Once the first fresh
                    // save is committed and the login adopted, those updates
                    // are persisted through the retryable conditional session
                    // write path against the first applied binding.
                    if let Some(pending) = self.pending_login_save.as_mut() {
                        if pending.session_generation == session_generation {
                            merge_token_update_into(&mut pending.staged_config, update);
                        }
                        return;
                    }
                    if self.session_generation != Some(session_generation) {
                        return;
                    }
                    merge_token_update_into(&mut self.config, update);
                    // Any untagged update for the active generation means a
                    // refresh grant and/or session lookup succeeded for it: the
                    // session is usable (background recovery transitions the
                    // offline-started Login state to signed-in Home).
                    self.session_active = true;
                    self.session_reconnecting = false;
                    // Connectivity is driven by explicit Connectivity events
                    // and successful Responses so a token grant whose session
                    // lookup still fails stays offline until the lookup recovers.
                    self.renewal_desired = true;
                    self.sync_session_disk();
                    // Same-generation metadata may have just supplied user_id
                    // for a fresh login that finished without it: retry the
                    // owner-scoped restore if playback is still untouched.
                    if self.session_restore_awaiting_owner {
                        self.try_restore_session_snapshot();
                    }
                }
            },
            ApiEvent::Connectivity {
                session_generation,
                offline,
            } => {
                if self.session_generation == Some(session_generation) {
                    self.offline = offline;
                    if offline {
                        // If the cached token is already inside/past its refresh
                        // margin, transition to reconnect-pending immediately;
                        // otherwise poll_session_expiry schedules the boundary.
                        let _ = self.poll_session_expiry();
                    }
                } else if let Some(pending) = self.pending_login_save.as_mut()
                    && pending.session_generation == session_generation
                {
                    // Fresh login still waiting for its save ack: remember the
                    // worker's offline/online report for the new generation so
                    // finish_login_success adopts it (e.g. `/sessions` timeout).
                    pending.offline = offline;
                }
            }
            ApiEvent::SessionExpired {
                session_generation,
                detail,
            } => {
                if self.session_generation == Some(session_generation) {
                    let safe_detail = Self::redact_detail_for_log(&self.config, &detail);
                    tracing::warn!(reason = %safe_detail, "sesión expirada");
                    self.config.clear_auth();
                    self.session_generation = None;
                    self.session_active = false;
                    self.session_reconnecting = false;
                    self.pending.clear();
                    self.clear_home_state();
                    self.clear_library_state();
                    self.clear_search_state();
                    self.clear_detail_state();
                    self.withdraw_playback_for_session_end();
                    self.offline = false;
                    self.renewal_desired = false;
                    self.staged_clear_binding = None;
                    self.clear_desired = Some(ClearPurpose::SessionExpiry);
                    // The clear compares against the last binding actually
                    // persisted, not newer in-memory tokens whose save may have
                    // failed, so a prior persisted revision is still removed.
                    self.sync_session_disk();
                    // Keep any active or cancelled login form untouched; an idle
                    // form stays Idle and the Login view auto-starts on render.
                } else if self
                    .pending_login_save
                    .as_ref()
                    .is_some_and(|pending| pending.session_generation == session_generation)
                {
                    self.handle_staged_login_expired(&detail);
                }
            }
            ApiEvent::Response {
                id,
                session_generation,
                result,
            } => {
                let kind = self.pending.remove(&id);
                // Ignore connectivity changes from a discarded session.
                if self.session_generation != Some(session_generation) || !self.signed_in() {
                    // Release matching playback markers and settle matching
                    // Home sections so neither can spin forever after a drop.
                    self.abandon_dropped_response(id, &kind);
                    return;
                }
                // A superseded/abandoned Search response is ignored entirely
                // (including shared connectivity) after pending cleanup.
                if matches!(
                    &kind,
                    Some(PendingKind::Search {
                        kind,
                        query,
                        append,
                    }) if self.search_response_superseded(id, *kind, query, *append)
                ) {
                    return;
                }
                if self.response_updates_connectivity(id, &kind) {
                    match &result {
                        Ok(_) => self.offline = false,
                        Err(ApiError::Transport(_)) => self.offline = true,
                        Err(_) => {}
                    }
                }
                match kind {
                    Some(PendingKind::DailyMixes) => {
                        self.handle_home_response(HomeSection::Daily, id, result);
                    }
                    Some(PendingKind::DiscoveryMixes) => {
                        self.handle_home_response(HomeSection::Discovery, id, result);
                    }
                    Some(PendingKind::NewReleaseMixes) => {
                        self.handle_home_response(HomeSection::NewReleases, id, result);
                    }
                    Some(PendingKind::PlayNow { track_id }) => {
                        self.handle_play_now_response(id, track_id, result);
                    }
                    Some(PendingKind::PrefetchNext { track_id }) => {
                        self.handle_prefetch_response(id, track_id, result);
                    }
                    Some(PendingKind::Lyrics { track_id }) => {
                        self.handle_lyrics_response(id, track_id, result);
                    }
                    Some(PendingKind::FavoriteTracks) => {
                        self.handle_favorite_tracks_response(result);
                    }
                    Some(PendingKind::FavoriteAlbums) => {
                        self.handle_favorite_albums_response(result);
                    }
                    Some(PendingKind::FavoriteArtists) => {
                        self.handle_favorite_artists_response(result);
                    }
                    Some(PendingKind::UserPlaylists) => {
                        self.handle_user_playlists_response(id, result);
                    }
                    Some(PendingKind::OwnedPlaylistIds) => {
                        self.handle_owned_playlist_ids_response(id, result);
                    }
                    Some(PendingKind::SetFavoriteTrack { track_id, favorite }) => {
                        self.handle_favorite_mutation_result(
                            id,
                            FavoriteEntity::Track(track_id),
                            favorite,
                            result,
                        );
                    }
                    Some(PendingKind::SetFavoriteAlbum { album_id, favorite }) => {
                        self.handle_favorite_mutation_result(
                            id,
                            FavoriteEntity::Album(album_id),
                            favorite,
                            result,
                        );
                    }
                    Some(PendingKind::SetFollowArtist { artist_id, follow }) => {
                        self.handle_favorite_mutation_result(
                            id,
                            FavoriteEntity::Artist(artist_id),
                            follow,
                            result,
                        );
                    }
                    Some(PendingKind::Search {
                        kind,
                        query,
                        append,
                    }) => {
                        self.handle_search_response(id, kind, query, append, result);
                    }
                    Some(PendingKind::SearchOwnedPlaylistIds) => {
                        self.handle_search_owned_playlist_ids_response(id, result);
                    }
                    Some(PendingKind::AlbumDetail(album_id)) => {
                        self.handle_album_detail_response(id, album_id, result);
                    }
                    Some(PendingKind::AlbumTracks(album_id)) => {
                        self.handle_album_tracks_response(id, album_id, result);
                    }
                    Some(PendingKind::ArtistProfile(artist_id)) => {
                        self.handle_artist_profile_response(id, artist_id, result);
                    }
                    Some(PendingKind::ArtistTopTracks(artist_id)) => {
                        self.handle_artist_top_tracks_response(id, artist_id, result);
                    }
                    Some(PendingKind::ArtistAlbums { artist_id, kind }) => {
                        self.handle_artist_albums_response(id, artist_id, kind, result);
                    }
                    Some(PendingKind::ArtistBio(artist_id)) => {
                        self.handle_artist_bio_response(id, artist_id, result);
                    }
                    Some(PendingKind::RadioTracks) => {
                        self.handle_radio_tracks_response(id, result);
                    }
                    Some(PendingKind::PlaylistDetail { uuid }) => {
                        self.handle_playlist_detail_response(id, uuid, result);
                    }
                    Some(PendingKind::PlaylistTracks { uuid, append }) => {
                        self.handle_playlist_tracks_response(id, uuid, append, result);
                    }
                    Some(PendingKind::MixTracks { mix_id, append }) => {
                        self.handle_mix_tracks_response(id, mix_id, append, result);
                    }
                    Some(PendingKind::CreatePlaylist {
                        name,
                        then_add_track,
                    }) => {
                        let _ = name;
                        self.handle_create_playlist_response(id, then_add_track, result);
                    }
                    Some(PendingKind::RenamePlaylist { uuid, name }) => {
                        self.handle_rename_playlist_response(uuid, name, result);
                    }
                    Some(PendingKind::DeletePlaylist { uuid }) => {
                        self.handle_delete_playlist_response(uuid, result);
                    }
                    Some(PendingKind::AddToPlaylist { uuid, track_id }) => {
                        self.handle_add_to_playlist_response(id, uuid, track_id, result);
                    }
                    Some(PendingKind::RemoveFromPlaylist {
                        uuid,
                        track_id,
                        item_id,
                    }) => {
                        self.handle_remove_from_playlist_response(uuid, track_id, item_id, result);
                    }
                    Some(PendingKind::MovePlaylistItem {
                        uuid,
                        track_id,
                        item_id,
                        before_item_id,
                    }) => {
                        let _ = (track_id, item_id, before_item_id);
                        self.handle_move_playlist_response(id, uuid, result);
                    }
                    Some(PendingKind::SetPlaylistSaved { uuid, saved }) => {
                        self.handle_set_playlist_saved_response(uuid, saved, result);
                    }
                    None => self.abandon_playback_request(id),
                }
            }
        }
    }

    /// Delegates painting of the Login view to [`ui::login::show`].
    pub fn show_login(&mut self, ui: &mut egui::Ui) {
        self.drain_api_events();
        let _ = self.poll_session_expiry();
        ui::login::show(ui, self);
    }

    /// Drains the outcome of the single in-flight session write/clear.
    pub fn poll_persistence(&mut self) {
        let Some(write) = self.session_write.as_ref() else {
            return;
        };
        let outcome = match write.ack.try_recv() {
            Ok(result) => result,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err("config writer stopped".to_owned()),
        };
        let write = self.session_write.take().expect("session write checked");
        self.handle_session_write_outcome(write.kind, outcome);
    }

    /// Retries the failed persistence operation by re-applying the LATEST
    /// applicable state: the pending clear if the session ended, otherwise the
    /// latest in-memory config (never an obsolete failed snapshot). If nothing
    /// applicable remains (session ended and cleared/superseded), the stale
    /// retry is dropped.
    pub fn retry_persistence(&mut self) {
        if self.persistence_error.is_none() {
            return;
        }
        if self.session_write.is_some() {
            // Retry stays disabled in the banner while a write is pending, but
            // a programmatic/racing click is still recorded explicitly (never
            // conflated with session_write_dirty) and honored once if the
            // pending write fails.
            self.retry_requested = true;
            return;
        }
        self.retry_requested = false;
        if self.clear_desired.is_some() || self.renewal_desired {
            self.sync_session_disk();
        } else {
            self.persistence_error = None;
        }
    }

    /// Serializes disk synchronization: at most one session-owned command is in
    /// flight. The desired state is re-evaluated from the latest clear/renewal
    /// intent whenever a command completes, so an obsolete snapshot is never
    /// replayed. Conditional commands always expect the LAST PERSISTED binding.
    ///
    /// Known v1 single-active-instance scope limitation (parked): if two
    /// instances refresh the same credential pair concurrently and TIDAL
    /// accepts both, the skipped conditional save is not reconciled across
    /// processes; another instance's revised credentials are preserved as-is.
    fn sync_session_disk(&mut self) {
        if self.session_write.is_some() {
            self.session_write_dirty = true;
            return;
        }
        if let Some(purpose) = self.clear_desired {
            let expected = if purpose == ClearPurpose::StagedLoginExpiry {
                self.staged_clear_binding.clone().unwrap_or_default()
            } else {
                self.persisted_binding.clone()
            };
            let ack = self
                .config_writer
                .clear_session_if_matches(expected.clone());
            self.session_write = Some(InFlightSessionWrite {
                kind: SessionOpKind::Clear { purpose, expected },
                ack,
            });
            return;
        }
        if self.renewal_desired {
            let cfg = self.config.clone();
            let cfg_binding = cfg.credential_binding();
            let generation = self.session_generation;
            let expected = self.persisted_binding.clone();
            let ack = self.config_writer.save_conditional(cfg, expected);
            self.renewal_desired = false;
            self.session_write = Some(InFlightSessionWrite {
                kind: SessionOpKind::Renewal {
                    generation,
                    cfg_binding,
                },
                ack,
            });
        }
    }

    fn handle_session_write_outcome(
        &mut self,
        kind: SessionOpKind,
        outcome: Result<WriteOutcome, String>,
    ) {
        let was_dirty = std::mem::take(&mut self.session_write_dirty);
        let explicit_retry = std::mem::take(&mut self.retry_requested);
        match kind {
            SessionOpKind::Renewal {
                generation,
                cfg_binding,
            } => {
                let superseded_by_new_session = match (self.session_generation, generation) {
                    (Some(current), generation) => Some(current) != generation,
                    (None, _) => false,
                };
                if superseded_by_new_session {
                    // A fresh login took over; ignore this old session's outcome
                    // (and drop any stale retry click for it).
                    if was_dirty {
                        self.sync_session_disk();
                    }
                    return;
                }
                match outcome {
                    Ok(WriteOutcome::Applied) => {
                        self.persisted_binding = cfg_binding;
                        self.dismiss_session_sync_error(StorageErrorKind::Save);
                        if was_dirty {
                            self.sync_session_disk();
                        }
                    }
                    Ok(WriteOutcome::SkippedBindingMismatch) => {
                        // Another instance owns disk; keep last persisted binding.
                        self.dismiss_session_sync_error(StorageErrorKind::Save);
                        if was_dirty {
                            self.sync_session_disk();
                        }
                    }
                    Err(detail) => {
                        tracing::error!(reason = %detail, "no se pudo guardar la configuración");
                        self.persistence_error = Some(StorageError {
                            kind: StorageErrorKind::Save,
                            detail,
                            retry: PersistenceRetry::SessionSync,
                        });
                        if self.clear_desired.is_some() {
                            // The session ended while this renewal was in flight.
                            // The failed write did not advance persisted_binding,
                            // so the pending clear now runs against the binding
                            // that is still on disk.
                            self.sync_session_disk();
                        } else {
                            // Keep the LATEST state eligible for Retry/new events;
                            // an explicit Retry click received while this write
                            // was pending is honored once here instead of being
                            // silently discarded.
                            self.renewal_desired = true;
                            if explicit_retry || was_dirty {
                                self.sync_session_disk();
                            }
                        }
                    }
                }
            }
            SessionOpKind::Clear { purpose, expected } => {
                let matches_desired = self.clear_desired == Some(purpose)
                    && (purpose != ClearPurpose::StagedLoginExpiry
                        || self.staged_clear_binding.as_ref() == Some(&expected));
                match outcome {
                    Ok(WriteOutcome::Applied) => {
                        self.persisted_binding = CredentialBinding::default();
                        if matches_desired {
                            self.clear_desired = None;
                            if purpose == ClearPurpose::StagedLoginExpiry {
                                self.staged_clear_binding = None;
                            }
                        }
                        self.dismiss_session_sync_errors();
                        if purpose == ClearPurpose::SignOut {
                            self.sign_out_result = Some(Ok(WriteOutcome::Applied));
                        }
                        if was_dirty {
                            self.sync_session_disk();
                        }
                    }
                    Ok(WriteOutcome::SkippedBindingMismatch) => {
                        // Nothing of this session was removed from disk (missing
                        // profile or a newer login owned it).
                        if matches_desired {
                            self.clear_desired = None;
                            if purpose == ClearPurpose::StagedLoginExpiry {
                                self.staged_clear_binding = None;
                            }
                        }
                        self.dismiss_session_sync_errors();
                        if purpose == ClearPurpose::SignOut {
                            self.sign_out_result = Some(Ok(WriteOutcome::SkippedBindingMismatch));
                        }
                        if was_dirty {
                            self.sync_session_disk();
                        }
                    }
                    Err(detail) => {
                        tracing::error!(reason = %detail, "no se pudo limpiar la sesión en disco");
                        self.persistence_error = Some(StorageError {
                            kind: StorageErrorKind::Clear,
                            detail: detail.clone(),
                            retry: PersistenceRetry::SessionSync,
                        });
                        if purpose == ClearPurpose::SignOut {
                            self.sign_out_result = Some(Err(detail));
                        }
                        if explicit_retry || was_dirty {
                            // Either the user asked to retry while this clear was
                            // pending, or a newer state change arrived during it:
                            // attempt the latest desired state once.
                            self.sync_session_disk();
                        }
                    }
                }
            }
        }
    }

    fn dismiss_session_sync_error(&mut self, kind: StorageErrorKind) {
        if self.persistence_error.as_ref().is_some_and(|error| {
            error.kind == kind && matches!(error.retry, PersistenceRetry::SessionSync)
        }) {
            self.persistence_error = None;
        }
    }

    fn dismiss_session_sync_errors(&mut self) {
        if self
            .persistence_error
            .as_ref()
            .is_some_and(|error| matches!(error.retry, PersistenceRetry::SessionSync))
        {
            self.persistence_error = None;
        }
    }

    /// Polls the background config writer for the result of the login save.
    fn poll_login_persistence(&mut self) {
        let Some(pending) = self.pending_login_save.as_ref() else {
            return;
        };
        let Some(ack) = pending.ack.as_ref() else {
            return;
        };
        let attempt_id = pending.attempt_id;
        let outcome = match ack.try_recv() {
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err("config writer stopped".to_owned()),
            Ok(result) => result,
        };
        match outcome {
            Ok(WriteOutcome::Applied) => {
                // Record the exact first fresh-login snapshot that was applied;
                // later updates are persisted conditionally against its binding
                // through the normal retryable session-write path.
                if let Some(pending) = self.pending_login_save.as_mut() {
                    let committed_config = pending.save_snapshot.clone();
                    pending.committed = Some(CommittedLogin {
                        binding: committed_config.credential_binding(),
                        config: committed_config,
                    });
                    pending.ack = None;
                }
                self.try_finish_login_success();
            }
            Ok(WriteOutcome::SkippedBindingMismatch) => {
                // Fresh-login writes are unconditional; treat like an error.
                self.fail_login_persistence(
                    attempt_id,
                    "fresh login save unexpectedly skipped".to_owned(),
                );
            }
            Err(err) => self.fail_login_persistence(attempt_id, err),
        }
    }

    fn try_finish_login_success(&mut self) {
        let Some(pending) = self.pending_login_save.as_ref() else {
            return;
        };
        if pending.attempt_id != self.login_attempt.unwrap_or(0) {
            return;
        }
        if pending.committed.is_some() && pending.ack.is_none() && pending.worker_finished {
            self.finish_login_success();
        }
    }

    fn finish_login_success(&mut self) {
        let Some(pending) = self.pending_login_save.take() else {
            return;
        };
        let Some(committed) = pending.committed else {
            return;
        };
        let follow_up_needed = pending.staged_config != committed.config;
        self.config = pending.staged_config;
        // Disk holds the first committed snapshot; follow-up writes must be
        // conditional on that binding (never unconditional save_fresh).
        self.persisted_binding = committed.binding;
        self.session_generation = Some(pending.session_generation);
        self.session_active = true;
        self.session_reconnecting = false;
        // Any offline state reported for the new generation while the save was
        // staged (e.g. `/sessions` timeout after device login) is adopted here.
        self.offline = pending.offline;
        // A freshly saved profile supersedes any persistence error/retry for
        // the previous session's binding, including a still-unprocessed expiry
        // clear ack (the writer processed that clear before this fresh save).
        self.dismiss_session_sync_errors();
        self.retry_requested = false;
        self.renewal_desired = follow_up_needed;
        self.clear_desired = None;
        self.staged_clear_binding = None;
        self.session_write = None;
        self.session_write_dirty = false;
        self.login = LoginUiState::Idle;
        self.login_attempt = None;
        self.clear_home_state();
        self.clear_library_state();
        self.clear_search_state();
        self.clear_detail_state();
        self.replace_view(View::Home);
        self.rescope_session_after_login();
        if follow_up_needed {
            // Metadata/token updates merged while login was staged are now
            // persisted conditionally against the first applied binding; a
            // failure surfaces as a retryable Save error without undoing the
            // committed login or signing out the worker.
            self.sync_session_disk();
        }
    }

    fn handle_staged_login_expired(&mut self, detail: &str) {
        let safe_detail = Self::redact_detail_for_log(&self.config, detail);
        tracing::warn!(
            reason = %safe_detail,
            "sesión expirada durante el guardado del inicio de sesión"
        );
        let Some(pending) = self.pending_login_save.take() else {
            return;
        };
        // Reconcile the first snapshot that may already be on disk using its
        // exact binding (conditional clear preserves another instance's newer
        // login). If the first save is still in flight, the writer processes
        // it before this queued clear; a failed save makes the clear skip.
        let expected = pending
            .committed
            .as_ref()
            .map(|committed| committed.binding.clone())
            .unwrap_or_else(|| pending.save_snapshot.credential_binding());
        self.login_attempt = None;
        self.config.clear_auth();
        self.session_generation = None;
        self.session_active = false;
        self.session_reconnecting = false;
        self.pending.clear();
        self.clear_home_state();
        self.clear_library_state();
        self.clear_search_state();
        self.clear_detail_state();
        self.withdraw_playback_for_session_end();
        self.offline = false;
        self.renewal_desired = false;
        self.retry_requested = false;
        self.staged_clear_binding = Some(expected);
        self.clear_desired = Some(ClearPurpose::StagedLoginExpiry);
        self.login = LoginUiState::Expired(safe_detail);
        self.sync_session_disk();
    }

    /// The newly authorized session could not be persisted: never enter Home,
    /// discard the worker client and clear the in-memory session so memory and
    /// disk agree, then show a retryable error. The failure does NOT resolve an
    /// earlier expiry clear: a still-pending clear acknowledgement is kept
    /// tracked (`session_write`/`clear_desired`) so its own outcome is processed
    /// and reported alongside the login failure.
    fn fail_login_persistence(&mut self, attempt_id: u64, err: String) {
        tracing::error!(reason = %err, "no se pudo persistir la sesión autorizada");
        if self.login_attempt == Some(attempt_id) {
            self.login_attempt = None;
        }
        self.pending_login_save = None;
        self.config.clear_auth();
        self.session_generation = None;
        self.session_active = false;
        self.session_reconnecting = false;
        self.pending.clear();
        self.clear_home_state();
        self.clear_library_state();
        self.clear_search_state();
        self.clear_detail_state();
        self.withdraw_playback_for_session_end();
        self.renewal_desired = false;
        if let Err(signout_err) = self.api.sign_out() {
            tracing::warn!(
                "worker de API no disponible al descartar la sesión no persistida: {signout_err}"
            );
        }
        self.login = LoginUiState::Failed(i18n::strings(self.lang).login_save_failed.to_owned());
    }

    /// Graceful shutdown ordering:
    /// 1. stop/ack the worker (its command loop stops, flushes queued token
    ///    handoffs and invalidates the generation before cancelling tasks), so
    ///    an unacknowledged shutdown is reported because a renewal may be
    ///    missing;
    /// 2. drain all queued worker→App events, so in-flight token renewals are
    ///    merged and their resulting config writes are enqueued;
    /// 3. flush the ConfigWriter barrier under one overall deadline (propagated
    ///    to the writer's profile-lock wait and its Drop cleanup): commands that
    ///    cannot complete in time fail and are reported as unsaved instead of
    ///    hanging the close path.
    fn graceful_shutdown(&mut self) {
        self.shutting_down = true;
        let deadline =
            std::time::Instant::now() + self.shutdown_timeout + self.shutdown_flush_timeout;
        self.config_writer.set_shutdown_deadline(deadline);
        if self.shutdown_timeout.is_zero() {
            self.api.shutdown();
        } else if !self.api.shutdown_and_wait(self.shutdown_timeout) {
            // The Shutdown command stops the command loop and invalidates the
            // generation under the state lock; the token forwarder checks that
            // generation under the same lock before each send. A renewal can
            // still arrive after the final drain only if the worker had not run
            // its Shutdown branch when this budget expired.
            tracing::error!(
                "el worker de API no confirmó el cierre; puede faltar una renovación de sesión"
            );
        }
        let mut reported_error = false;
        for _ in 0..8 {
            while let Ok(ev) = self.api_rx.try_recv() {
                self.handle_api_event(ev);
            }
            self.poll_persistence();
            self.poll_login_persistence();
            self.sync_session_disk();
            self.poll_persistence();
            let flush_result = self.config_writer.flush_until(deadline);
            self.poll_persistence();
            self.poll_login_persistence();
            if let Err(err) = flush_result {
                tracing::error!(reason = %err, "no se pudo persistir la configuración al salir");
                reported_error = true;
            }
            let login_done = self
                .pending_login_save
                .as_ref()
                .is_none_or(|pending| pending.committed.is_some() && pending.ack.is_none());
            if self.session_write.is_none() && !self.session_write_dirty && login_done {
                self.save_session_on_exit(deadline);
                return;
            }
            if std::time::Instant::now() >= deadline {
                break;
            }
        }
        if !reported_error && let Err(err) = self.config_writer.flush_until(deadline) {
            tracing::error!(reason = %err, "no se pudo persistir la configuración al salir");
        }
        // Drain any acknowledgement that landed just before the deadline.
        self.poll_persistence();
        self.poll_login_persistence();
        self.save_session_on_exit(deadline);
    }
}

/// True for pending envelopes owned by the playlists feature (detail loads,
/// list pages, playlist mutations and picker create/add flows).
fn is_playlist_pending_kind(kind: &PendingKind) -> bool {
    matches!(
        kind,
        PendingKind::PlaylistDetail { .. }
            | PendingKind::PlaylistTracks { .. }
            | PendingKind::MixTracks { .. }
            | PendingKind::CreatePlaylist { .. }
            | PendingKind::RenamePlaylist { .. }
            | PendingKind::DeletePlaylist { .. }
            | PendingKind::AddToPlaylist { .. }
            | PendingKind::RemoveFromPlaylist { .. }
            | PendingKind::MovePlaylistItem { .. }
            | PendingKind::SetPlaylistSaved { .. }
    )
}

/// Position of a search tab in the fixed [`crate::search::SEARCH_TABS`] order.
fn search_kind_index(kind: SearchKind) -> usize {
    match kind {
        SearchKind::Tracks => 0,
        SearchKind::Albums => 1,
        SearchKind::Artists => 2,
        SearchKind::Playlists => 3,
    }
}

/// Settles an in-flight tab load after the API worker disappeared: a loading
/// tab becomes a retryable error while preserving any loaded rows/next link.
fn settle_tab_on_failure<T>(tab: &mut TabState<T>, message: &str) {
    if tab.loading {
        tab.loading = false;
        if tab.error.is_none() {
            tab.error = Some(message.to_owned());
        }
    }
}

fn merge_token_update_into(cfg: &mut Config, update: TokenUpdate) {
    cfg.access_token = Some(update.access_token);
    if let Some(refresh_token) = update.refresh_token {
        cfg.refresh_token = Some(refresh_token);
    }
    cfg.expires_at = Some(update.expires_at);
    if let Some(session_id) = update.session_id {
        cfg.session_id = Some(session_id);
    }
    if let Some(user_id) = update.user_id {
        cfg.user_id = Some(user_id);
    }
    if let Some(country_code) = update.country_code {
        cfg.country_code = country_code;
    }
}

impl eframe::App for App {
    // eframe 0.38 replaced the old `App::update(ctx, frame)` hook with
    // `App::ui(ui, frame)`; the shell is painted into the root `ui`.
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        // Player events first: a stale Started/EOF queued before a new Play
        // response is then rejected as superseded before the response can
        // dispatch the next attempt in the same frame.
        self.drain_player_events();
        self.drain_api_events();
        self.poll_persistence();
        self.poll_login_persistence();
        self.poll_playback_watchdog();
        self.poll_session_restore();
        self.autosave_session_if_due();
        let expiry_repaint = self.poll_session_expiry();
        if self.session_write.is_some() || self.pending_login_save.is_some() {
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(50));
        } else if let Some(remaining) = expiry_repaint {
            ui.ctx()
                .request_repaint_after(remaining.max(std::time::Duration::from_millis(1)));
        }
        // Wake up for the next session autosave even while idle/paused.
        if let Some(delay) = self.session_autosave_delay(self.last_session_save.elapsed()) {
            ui.ctx().request_repaint_after(delay);
        }
        // Ctrl+F opens Search and requests input focus for a usable session.
        let search_shortcut = ui
            .ctx()
            .input(|i| i.modifiers.command && i.key_pressed(egui::Key::F));
        self.handle_search_shortcut(search_shortcut);
        // Pending-start watchdog wakeup (also covers the exhausted-retry
        // timeout that transitions to the terminal manual-retryable Error).
        if self.playback.awaiting_start
            && let Some(since) = self.playback.awaiting_since
        {
            let delay = AWAITING_START_WATCHDOG
                .saturating_sub(since.elapsed())
                .max(std::time::Duration::from_millis(1));
            ui.ctx().request_repaint_after(delay);
        }
        // Busy session-load retry wakeup.
        if let Some(retry_at) = self.session_restore_retry_at {
            let delay = retry_at
                .saturating_duration_since(Instant::now())
                .max(std::time::Duration::from_millis(1));
            ui.ctx().request_repaint_after(delay);
        }
        ui::show(ui, self);
    }
}

impl Drop for App {
    fn drop(&mut self) {
        // Stop the worker, drain its queued handoff (enqueueing token writes),
        // then flush ConfigWriter; failures are reported, not swallowed.
        self.graceful_shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::ApiPayload;
    use crate::api::worker::WorkerCmd;
    use crate::config::{Paths, WriteOutcome};
    use crate::i18n::LanguagePref;

    struct TestEnv {
        app: App,
        api_cmds: tokio::sync::mpsc::UnboundedReceiver<WorkerCmd>,
        api_tx: tokio::sync::mpsc::UnboundedSender<ApiEvent>,
        player_cmds: tokio::sync::mpsc::UnboundedReceiver<PlayerCmd>,
        player_tx: tokio::sync::mpsc::UnboundedSender<PlayerEvent>,
    }

    fn test_env_parts(dir: &tempfile::TempDir, mut config: Config) -> TestEnv {
        let paths = Paths::at(
            dir.path().join("roaming").join(config::APP_DIR),
            dir.path().join("local").join(config::APP_DIR),
        );
        let (cmds, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (event_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let (player, player_cmds, player_tx, player_rx) = PlayerHandle::test_pair();
        let config_writer = ConfigWriter::spawn(paths.clone());
        let persisted_binding = config.credential_binding();
        let session_generation = (config.access_token.is_some() || config.refresh_token.is_some())
            .then_some(INITIAL_SESSION_GENERATION);
        let (session_active, session_reconnecting) = initial_session_state(&config, Utc::now());
        let initial = initial_playback_state(&paths, &mut config);
        let volume_before_mute = if config.prefs.volume > 0 {
            config.prefs.volume
        } else {
            80
        };
        let covers = CoverCache::new_for_tests(paths.covers_dir(), egui::Context::default());
        let mut app = App {
            paths,
            covers,
            config,
            lang: Language::En,
            offline: false,
            view: View::Home,
            nav_stack: Vec::new(),
            api: ApiHandle { cmds },
            api_rx,
            next_request_id: FIRST_REQUEST_ID,
            pending: HashMap::new(),
            login: LoginUiState::Idle,
            session_generation,
            session_active,
            session_reconnecting,
            login_attempt: None,
            persistence_error: None,
            sign_out_result: None,
            persisted_binding,
            session_write: None,
            session_write_dirty: false,
            retry_requested: false,
            renewal_desired: false,
            clear_desired: None,
            staged_clear_binding: None,
            shutting_down: false,
            shutdown_timeout: Duration::ZERO,
            shutdown_flush_timeout: TEST_SHUTDOWN_FLUSH_TIMEOUT,
            next_login_attempt_id: 1,
            pending_login_save: None,
            config_writer,
            clock: system_clock(),
            queue: initial.queue,
            playback: initial.playback,
            lyrics: LyricsState::Empty,
            lyrics_request: None,
            player,
            player_rx,
            session_dirty: false,
            last_session_save: Instant::now(),
            volume_before_mute,
            toasts: ToastState::default(),
            home: HomeState::default(),
            home_active: [None; 3],
            library: LibraryState::default(),
            album_detail: AlbumDetailState::default(),
            artist_detail: ArtistDetailState::default(),
            pending_add_to_playlist: None,
            playlist_detail: PlaylistDetailState::default(),
            playlist_picker: PlaylistPickerState::default(),
            playlist_dialogs: PlaylistDialogs::default(),
            playlist_detail_request: None,
            playlist_tracks_request: None,
            playlist_move_request: None,
            playlist_picker_request: None,
            playlist_delete_unconfirmed: HashSet::new(),
            playlist_meta_error: None,
            playlist_tracks_error: None,
            playlist_more_error: None,
            playlist_tracks_revs: HashMap::new(),
            playlist_tracks_load_rev: 0,
            playlist_tracks_stale: HashSet::new(),
            playlists_collection_loaded: false,
            playlists_meta_request: None,
            playlists_load_discarded: false,
            owned_ids_load_rev: 0,
            album_detail_id: 0,
            album_requests: None,
            artist_requests: None,
            radio_intent: None,
            radio_confirm_attempt: None,
            search: SearchState::default(),
            search_active: [None; 4],
            search_owned_ids_loading: false,
            search_owned_ids_failed: false,
            owned_ids_request: None,
            favorite_mutations: HashMap::new(),
            library_reload_after: [false; 4],
            library_mutation_rev: [0; 4],
            library_load_rev: [0; 4],
            session_restore_retry_at: initial.session_restore_retry_at,
            session_restore_awaiting_owner: initial.session_restore_awaiting_owner,
        };
        app.request_lyrics_for_current();
        TestEnv {
            app,
            api_cmds: cmd_rx,
            api_tx: event_tx,
            player_cmds,
            player_tx,
        }
    }

    fn test_app_parts(
        dir: &tempfile::TempDir,
        config: Config,
    ) -> (
        App,
        tokio::sync::mpsc::UnboundedReceiver<WorkerCmd>,
        tokio::sync::mpsc::UnboundedSender<ApiEvent>,
    ) {
        let mut env = test_env_parts(dir, config);
        let _ = (&mut env.player_cmds, &mut env.player_tx);
        (env.app, env.api_cmds, env.api_tx)
    }

    fn test_playback_env(dir: &tempfile::TempDir, config: Config) -> TestEnv {
        test_env_parts(dir, config)
    }

    fn test_app(dir: &tempfile::TempDir) -> (App, tokio::sync::mpsc::UnboundedReceiver<WorkerCmd>) {
        let (app, cmd_rx, _event_tx) = test_app_parts(dir, Config::default());
        (app, cmd_rx)
    }

    fn test_app_with_config(
        dir: &tempfile::TempDir,
        config: Config,
    ) -> (App, tokio::sync::mpsc::UnboundedReceiver<WorkerCmd>) {
        let (app, cmd_rx, _event_tx) = test_app_parts(dir, config);
        (app, cmd_rx)
    }

    fn signed_in_config() -> Config {
        Config {
            access_token: Some("old-access".to_owned()),
            refresh_token: Some("old-refresh".to_owned()),
            expires_at: Some("2030-01-01T00:00:00Z".to_owned()),
            session_id: Some("old-session".to_owned()),
            user_id: Some(1),
            country_code: "US".to_owned(),
            ..Config::default()
        }
    }

    fn login_token_update(access: &str, refresh: &str) -> TokenUpdate {
        TokenUpdate {
            access_token: access.to_owned(),
            refresh_token: Some(refresh.to_owned()),
            expires_at: "2031-02-03T04:05:06Z".to_owned(),
            session_id: Some("sess-login".to_owned()),
            user_id: Some(4242),
            country_code: Some("AR".to_owned()),
        }
    }

    fn tmp_dir_blocker(paths: &Paths) -> std::path::PathBuf {
        let mut tmp = paths.config_file().into_os_string();
        tmp.push(".tmp");
        std::path::PathBuf::from(tmp)
    }

    fn wait_for_login_result(app: &mut App) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            app.poll_login_persistence();
            if app.pending_login_save.is_none() && app.login != LoginUiState::Saving {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for login persistence, state={:?}",
                app.login
            );
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    /// Waits until the background writer finished servicing another command
    /// (ack sent, but not yet consumed by the App's persistence poll).
    fn wait_for_writer_processed(app: &App, previous: usize) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while app.config_writer.processed_count() <= previous {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for config writer to process the pending command"
            );
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }

    /// Waits until the first fresh-login save ack was applied and recorded,
    /// without completing the login (LoginFinished not sent yet).
    fn wait_for_first_login_commit(app: &mut App) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            app.poll_login_persistence();
            if app
                .pending_login_save
                .as_ref()
                .is_some_and(|pending| pending.committed.is_some() && pending.ack.is_none())
            {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for the first login snapshot commit"
            );
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }

    #[test]
    fn signed_in_requires_both_tokens() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _rx) = test_app(&dir);
        assert!(!app.signed_in());

        app.config.access_token = Some("access".to_owned());
        assert!(!app.signed_in(), "missing refresh token is not signed in");

        app.config.access_token = None;
        app.config.refresh_token = Some("refresh".to_owned());
        assert!(!app.signed_in(), "missing access token is not signed in");

        app.config.access_token = Some("access".to_owned());
        assert!(app.signed_in());
    }

    #[test]
    fn tokens_updated_merges_non_none_fields_and_saves() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _rx) = test_app_with_config(&dir, signed_in_config());
        app.config.prefs.volume = 55;
        // The profile this instance loaded is already on disk (binding A).
        config::save_config(&app.paths, &app.config).unwrap();

        app.handle_api_event(ApiEvent::TokensUpdated {
            session_generation: 1,
            login_attempt: None,
            update: TokenUpdate {
                access_token: "new-access".to_owned(),
                refresh_token: None,
                expires_at: "2031-02-03T04:05:06Z".to_owned(),
                session_id: None,
                user_id: Some(99),
                country_code: None,
            },
        });

        assert_eq!(app.config.access_token.as_deref(), Some("new-access"));
        assert_eq!(
            app.config.refresh_token.as_deref(),
            Some("old-refresh"),
            "None refresh token keeps the stored one"
        );
        assert_eq!(
            app.config.expires_at.as_deref(),
            Some("2031-02-03T04:05:06Z")
        );
        assert_eq!(app.config.session_id.as_deref(), Some("old-session"));
        assert_eq!(app.config.user_id, Some(99));
        assert_eq!(app.config.country_code, "US");
        app.flush_config().unwrap();
        assert_eq!(config::load_config(&app.paths), app.config);

        // A token update from a stale generation is rejected.
        app.handle_api_event(ApiEvent::TokensUpdated {
            session_generation: 99,
            login_attempt: None,
            update: TokenUpdate {
                access_token: "stale-access".to_owned(),
                refresh_token: Some("stale-refresh".to_owned()),
                expires_at: "2039-01-01T00:00:00Z".to_owned(),
                session_id: Some("stale-session".to_owned()),
                user_id: Some(1),
                country_code: Some("ZZ".to_owned()),
            },
        });
        assert_eq!(app.config.access_token.as_deref(), Some("new-access"));

        app.handle_api_event(ApiEvent::TokensUpdated {
            session_generation: 1,
            login_attempt: None,
            update: TokenUpdate {
                access_token: "newer-access".to_owned(),
                refresh_token: Some("new-refresh".to_owned()),
                expires_at: "2032-02-03T04:05:06Z".to_owned(),
                session_id: Some("new-session".to_owned()),
                user_id: None,
                country_code: Some("AR".to_owned()),
            },
        });

        assert_eq!(app.config.access_token.as_deref(), Some("newer-access"));
        assert_eq!(app.config.refresh_token.as_deref(), Some("new-refresh"));
        assert_eq!(app.config.session_id.as_deref(), Some("new-session"));
        assert_eq!(app.config.user_id, Some(99), "None user keeps previous");
        assert_eq!(app.config.country_code, "AR");
        app.flush_config().unwrap();
        let saved = config::load_config(&app.paths);
        assert_eq!(saved, app.config);
        assert_eq!(saved.prefs.volume, 55);
    }

    #[test]
    fn stale_instance_renewal_does_not_overwrite_newer_saved_login() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _rx) = test_app_with_config(&dir, signed_in_config());
        // Instance A loaded session A (already on disk)...
        config::save_config(&app.paths, &app.config).unwrap();
        // ...then another instance commits and saves a newer login B.
        let mut session_b = signed_in_config();
        session_b.access_token = Some("newer-access".to_owned());
        session_b.refresh_token = Some("newer-refresh".to_owned());
        session_b.session_id = Some("newer-session".to_owned());
        session_b.prefs.volume = 77;
        config::save_config(&app.paths, &session_b).unwrap();

        // A's startup/renewal refresh succeeds and tries to write A's tokens.
        app.handle_api_event(ApiEvent::TokensUpdated {
            session_generation: 1,
            login_attempt: None,
            update: TokenUpdate {
                access_token: "renewed-access".to_owned(),
                refresh_token: Some("renewed-refresh".to_owned()),
                expires_at: "2035-01-01T00:00:00Z".to_owned(),
                session_id: Some("renewed-session".to_owned()),
                user_id: Some(1),
                country_code: Some("US".to_owned()),
            },
        });
        app.flush_config().unwrap();
        app.poll_persistence();

        assert_eq!(
            config::load_config(&app.paths),
            session_b,
            "a stale instance's successful refresh must not overwrite B on disk"
        );
        assert!(
            app.persistence_error.is_none(),
            "a skipped CAS write is not a persistence error"
        );
        assert_eq!(
            app.config.access_token.as_deref(),
            Some("renewed-access"),
            "in-memory session A keeps working"
        );
        assert!(app.signed_in());
    }

    #[test]
    fn session_expired_clears_auth_persists_and_preserves_login_form() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _rx) = test_app_with_config(&dir, signed_in_config());
        app.config.prefs.volume = 42;
        config::save_config(&app.paths, &app.config).unwrap();
        app.view = View::Library(LibraryTab::Albums);
        app.offline = true;
        let waiting = LoginUiState::Waiting {
            user_code: "ABCD".to_owned(),
            url: "https://link.tidal.com/ABCD".to_owned(),
        };
        app.login = waiting.clone();

        app.handle_api_event(ApiEvent::SessionExpired {
            session_generation: 1,
            detail: "invalid_grant".to_owned(),
        });

        assert!(!app.signed_in());
        assert!(app.config.access_token.is_none());
        assert!(app.config.refresh_token.is_none());
        assert!(app.config.expires_at.is_none());
        assert!(app.config.session_id.is_none());
        assert!(app.config.user_id.is_none());
        assert!(app.config.country_code.is_empty());
        assert_eq!(app.config.prefs.volume, 42, "prefs survive expiry");
        assert_eq!(app.login, waiting, "active login form must be preserved");
        assert_eq!(app.session_generation, None);
        assert!(!app.offline, "expiry is an auth rejection, not offline");
        assert!(app.pending.is_empty());
        assert_eq!(
            app.view,
            View::Library(LibraryTab::Albums),
            "shell keeps the view and shows Login in the content area"
        );

        app.flush_config().unwrap();
        let saved = config::load_config(&app.paths);
        assert!(saved.access_token.is_none());
        assert!(saved.refresh_token.is_none());
        assert_eq!(saved.prefs.volume, 42);
        assert_eq!(app.persistence_error, None);
    }

    #[test]
    fn expiry_clear_failure_surfaces_error_and_retry_clears_disk() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _rx) = test_app_with_config(&dir, signed_in_config());
        app.config.prefs.volume = 42;
        config::save_config(&app.paths, &app.config).unwrap();
        // Block the atomic temp file so the conditional clear cannot write.
        std::fs::create_dir_all(tmp_dir_blocker(&app.paths)).unwrap();

        app.handle_api_event(ApiEvent::SessionExpired {
            session_generation: 1,
            detail: "invalid_grant".to_owned(),
        });
        let flush_result = app.flush_config();
        assert!(
            flush_result.is_err(),
            "a failed clear must be reported by the persistence barrier"
        );
        let error = app
            .persistence_error
            .clone()
            .expect("failed clear must surface a retryable storage error");
        assert_eq!(error.kind, StorageErrorKind::Clear);
        assert_eq!(
            config::load_config(&app.paths).refresh_token.as_deref(),
            Some("old-refresh"),
            "disk still holds the rejected profile after the failed clear"
        );

        // The retryable error renders in the shell (Login view + banner path).
        let ctx = egui::Context::default();
        let output = ctx.run_ui(egui::RawInput::default(), |ui| {
            crate::ui::shell::show(ui, &mut app);
        });
        output.drop_without_applying_deltas();
        assert!(app.persistence_error.is_some());

        // Free the path and retry against the same rejected binding. The error
        // stays visible until the retry outcome confirms it was applied.
        std::fs::remove_dir_all(tmp_dir_blocker(&app.paths)).unwrap();
        app.retry_persistence();
        assert!(
            app.persistence_error.is_some(),
            "error clears only after the retry outcome resolves"
        );
        app.flush_config().unwrap();
        assert_eq!(app.persistence_error, None);
        let disk = config::load_config(&app.paths);
        assert!(disk.access_token.is_none());
        assert!(disk.refresh_token.is_none());
        assert_eq!(disk.prefs.volume, 42);
    }

    #[test]
    fn renewal_save_failure_surfaces_error_and_retry_writes() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _rx) = test_app_with_config(&dir, signed_in_config());
        config::save_config(&app.paths, &app.config).unwrap();
        std::fs::create_dir_all(tmp_dir_blocker(&app.paths)).unwrap();

        app.handle_api_event(ApiEvent::TokensUpdated {
            session_generation: 1,
            login_attempt: None,
            update: TokenUpdate {
                access_token: "renewed-access".to_owned(),
                refresh_token: Some("renewed-refresh".to_owned()),
                expires_at: "2035-01-01T00:00:00Z".to_owned(),
                session_id: Some("renewed-session".to_owned()),
                user_id: Some(1),
                country_code: Some("US".to_owned()),
            },
        });
        let flush_result = app.flush_config();
        assert!(
            flush_result.is_err(),
            "failed renewal save must surface at the persistence barrier"
        );
        let error = app
            .persistence_error
            .clone()
            .expect("renewal failure must be recorded as a retryable error");
        assert_eq!(error.kind, StorageErrorKind::Save);

        std::fs::remove_dir_all(tmp_dir_blocker(&app.paths)).unwrap();
        app.retry_persistence();
        app.flush_config().unwrap();
        assert_eq!(app.persistence_error, None);
        let disk = config::load_config(&app.paths);
        assert_eq!(disk.access_token.as_deref(), Some("renewed-access"));
        assert_eq!(disk.session_id.as_deref(), Some("renewed-session"));
    }

    #[test]
    fn session_expired_keeps_cancelled_login_and_only_idle_restarts() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _rx) = test_app_with_config(&dir, signed_in_config());
        app.login = LoginUiState::Failed(String::new());
        app.handle_api_event(ApiEvent::SessionExpired {
            session_generation: 1,
            detail: "invalid_grant".to_owned(),
        });
        assert_eq!(
            app.login,
            LoginUiState::Failed(String::new()),
            "a cancelled login must not be reset or auto-restarted"
        );
        assert!(!app.signed_in());

        // Idle stays Idle and the Login view auto-starts on next render.
        let (mut app, mut rx) = test_app_with_config(&dir, signed_in_config());
        app.handle_api_event(ApiEvent::SessionExpired {
            session_generation: 1,
            detail: "invalid_grant".to_owned(),
        });
        assert_eq!(app.login, LoginUiState::Idle);
        assert!(!app.signed_in());
        let ctx = egui::Context::default();
        let output = ctx.run_ui(egui::RawInput::default(), |ui| {
            app.show_login(ui);
        });
        output.drop_without_applying_deltas();
        assert_eq!(app.login, LoginUiState::Requesting);
        assert_eq!(app.login_attempt, Some(1));
        assert!(matches!(
            rx.try_recv(),
            Ok(WorkerCmd::StartLogin { attempt_id: 1 })
        ));
    }

    #[test]
    fn session_expired_for_non_active_generation_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _rx) = test_app_with_config(&dir, signed_in_config());
        app.session_generation = Some(2);
        app.offline = true;
        config::save_config(&app.paths, &app.config).unwrap();

        app.handle_api_event(ApiEvent::SessionExpired {
            session_generation: 1,
            detail: "invalid_grant".to_owned(),
        });

        assert!(
            app.signed_in(),
            "stale expiry must not clear the active session"
        );
        assert_eq!(app.session_generation, Some(2));
        assert!(app.offline);
        app.flush_config().unwrap();
        assert_eq!(config::load_config(&app.paths), app.config);
    }

    #[test]
    fn session_expired_clear_leaves_newer_disk_session_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _rx) = test_app_with_config(&dir, signed_in_config());
        app.config.prefs.volume = 42;

        // Another instance saved a different account/session to disk.
        let mut newer = signed_in_config();
        newer.access_token = Some("newer-access".to_owned());
        newer.refresh_token = Some("newer-refresh".to_owned());
        newer.session_id = Some("newer-session".to_owned());
        newer.prefs.volume = 77;
        config::save_config(&app.paths, &newer).unwrap();

        app.handle_api_event(ApiEvent::SessionExpired {
            session_generation: 1,
            detail: "invalid_grant".to_owned(),
        });
        assert!(!app.signed_in(), "in-memory session is still cleared");

        app.flush_config().unwrap();
        let disk = config::load_config(&app.paths);
        assert_eq!(
            disk, newer,
            "the newer on-disk login from another instance must be preserved"
        );
        assert_eq!(app.persistence_error, None);
    }

    #[test]
    fn startup_renewal_keeps_active_login_form_and_cancel_reachable() {
        let dir = tempfile::tempdir().unwrap();
        // Refresh-only profile: Login auto-starts while startup recovers it.
        let refresh_only = Config {
            refresh_token: Some("old-refresh".to_owned()),
            ..Config::default()
        };
        let (mut app, mut rx) = test_app_with_config(&dir, refresh_only.clone());
        config::save_config(&app.paths, &refresh_only).unwrap();
        app.begin_login();
        app.login = LoginUiState::Waiting {
            user_code: "ABCD-1234".to_owned(),
            url: "https://link.tidal.com/ABCD-1234".to_owned(),
        };
        let _ = rx.try_recv(); // StartLogin command

        // Startup renewal succeeds while the device-code form is waiting.
        app.handle_api_event(ApiEvent::TokensUpdated {
            session_generation: 1,
            login_attempt: None,
            update: TokenUpdate {
                access_token: "recovered-access".to_owned(),
                refresh_token: Some("recovered-refresh".to_owned()),
                expires_at: "2035-01-01T00:00:00Z".to_owned(),
                session_id: Some("recovered-session".to_owned()),
                user_id: Some(7),
                country_code: Some("ES".to_owned()),
            },
        });

        assert!(
            !app.signed_in(),
            "an unresolved device-login form keeps Login reachable"
        );
        assert_eq!(app.login_attempt, Some(1));
        assert!(
            crate::ui::shell::shows_login(&View::Home, app.signed_in()),
            "shell keeps rendering the Login form (with Cancel) while waiting"
        );
        assert_eq!(app.config.access_token.as_deref(), Some("recovered-access"));

        // Cancel is still reachable and waits for the worker terminal event.
        app.cancel_login();
        assert_eq!(app.login, LoginUiState::Cancelling);
        assert!(matches!(
            rx.try_recv(),
            Ok(WorkerCmd::CancelLogin { attempt_id: 1 })
        ));
        app.handle_api_event(ApiEvent::LoginFinished {
            attempt_id: 1,
            result: Err(LOGIN_CANCELLED_CODE.to_owned()),
        });
        assert_eq!(app.login, LoginUiState::Failed(String::new()));
        assert!(
            app.signed_in(),
            "once the attempt resolves the recovered session is usable"
        );
        app.flush_config().unwrap();
        assert_eq!(
            config::load_config(&app.paths).access_token.as_deref(),
            Some("recovered-access")
        );
    }

    #[test]
    fn login_finished_ok_resets_state_and_replaces_history() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _rx) = test_app(&dir);
        app.login = LoginUiState::Waiting {
            user_code: "ABCD".to_owned(),
            url: "https://link.tidal.com/ABCD".to_owned(),
        };
        app.login_attempt = Some(1);
        app.view = View::Album(5);
        app.nav_stack = vec![View::Home, View::Search];

        app.handle_api_event(ApiEvent::TokensUpdated {
            session_generation: 1,
            login_attempt: Some(1),
            update: login_token_update("history-access", "history-refresh"),
        });
        app.handle_api_event(ApiEvent::LoginFinished {
            attempt_id: 1,
            result: Ok(()),
        });
        wait_for_login_result(&mut app);

        assert_eq!(app.login, LoginUiState::Idle);
        assert_eq!(app.login_attempt, None);
        assert_eq!(app.view, View::Home);
        assert_eq!(app.session_generation, Some(1));
        assert!(
            app.nav_stack.is_empty(),
            "login replaces history instead of pushing"
        );
        assert!(app.signed_in());

        app.login_attempt = Some(2);
        app.login = LoginUiState::Requesting;
        app.handle_api_event(ApiEvent::LoginFinished {
            attempt_id: 2,
            result: Err("expired_token".to_owned()),
        });
        assert_eq!(app.login, LoginUiState::Expired("expired_token".to_owned()));
        assert_eq!(app.login_attempt, None);

        app.login_attempt = Some(3);
        app.login = LoginUiState::Cancelling;
        app.handle_api_event(ApiEvent::LoginFinished {
            attempt_id: 3,
            result: Err(LOGIN_CANCELLED_CODE.to_owned()),
        });
        assert_eq!(app.login, LoginUiState::Failed(String::new()));
        assert_eq!(app.login_attempt, None);
    }

    #[test]
    fn login_success_waits_for_persistence_and_enters_home() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _rx) = test_app(&dir);
        app.view = View::Search;
        app.login = LoginUiState::Requesting;
        app.login_attempt = Some(1);

        app.handle_api_event(ApiEvent::TokensUpdated {
            session_generation: 1,
            login_attempt: Some(1),
            update: login_token_update("persisted-access", "persisted-refresh"),
        });
        assert_eq!(app.login, LoginUiState::Saving);
        assert_eq!(app.session_generation, None, "staged until saved");
        assert!(
            !app.signed_in(),
            "staged credentials are not signed in before the writer ack"
        );
        assert!(app.config.access_token.is_none());
        assert_eq!(app.view, View::Search, "Home waits for persistence");

        app.handle_api_event(ApiEvent::LoginFinished {
            attempt_id: 1,
            result: Ok(()),
        });
        assert_eq!(
            app.view,
            View::Search,
            "Home still waits for the writer ack"
        );
        assert!(!app.signed_in());

        wait_for_login_result(&mut app);
        assert_eq!(app.login, LoginUiState::Idle);
        assert_eq!(app.login_attempt, None);
        assert_eq!(app.view, View::Home);
        assert!(app.pending_login_save.is_none());
        assert_eq!(app.session_generation, Some(1));
        assert!(app.signed_in());

        app.flush_config().unwrap();
        assert_eq!(config::load_config(&app.paths), app.config);
    }

    #[test]
    fn rendered_home_stays_signed_out_while_login_save_ack_is_pending() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _rx) = test_app(&dir);
        app.login = LoginUiState::Requesting;
        app.login_attempt = Some(1);

        app.handle_api_event(ApiEvent::TokensUpdated {
            session_generation: 1,
            login_attempt: Some(1),
            update: login_token_update("staged-access", "staged-refresh"),
        });
        assert_eq!(app.login, LoginUiState::Saving);
        assert!(!app.signed_in());
        assert!(crate::ui::shell::shows_login(&app.view, app.signed_in()));
        assert!(
            app.pending_login_save.is_some(),
            "ack is still pending before rendering"
        );

        // Render the real shell on Home while the save ack is pending.
        let ctx = egui::Context::default();
        let output = ctx.run_ui(egui::RawInput::default(), |ui| {
            crate::ui::shell::show(ui, &mut app);
        });
        output.drop_without_applying_deltas();

        assert!(
            !app.signed_in(),
            "Home must stay signed out while ack pending"
        );
        assert_eq!(app.login, LoginUiState::Saving);
        assert_eq!(app.login_attempt, Some(1));
        assert!(
            crate::ui::shell::shows_login(&app.view, app.signed_in()),
            "Login/Saving form stays on screen instead of signed-in Home"
        );
    }

    #[test]
    fn fresh_login_candidate_drops_previous_account_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let old_profile = Config {
            access_token: Some("old-access".to_owned()),
            refresh_token: None,
            expires_at: Some("2020-01-01T00:00:00Z".to_owned()),
            session_id: Some("old-session".to_owned()),
            user_id: Some(1),
            country_code: "US".to_owned(),
            prefs: config::Prefs {
                volume: 44,
                ..Default::default()
            },
            ..Config::default()
        };
        let (mut app, _rx) = test_app_with_config(&dir, old_profile);
        app.login = LoginUiState::Requesting;
        app.login_attempt = Some(1);

        app.handle_api_event(ApiEvent::TokensUpdated {
            session_generation: 1,
            login_attempt: Some(1),
            update: TokenUpdate {
                access_token: "new-access".to_owned(),
                refresh_token: Some("new-refresh".to_owned()),
                expires_at: "2031-01-01T00:00:00Z".to_owned(),
                session_id: None,
                user_id: None,
                country_code: None,
            },
        });
        app.handle_api_event(ApiEvent::LoginFinished {
            attempt_id: 1,
            result: Ok(()),
        });
        wait_for_login_result(&mut app);

        assert!(app.signed_in());
        assert_eq!(app.config.access_token.as_deref(), Some("new-access"));
        assert_eq!(app.config.refresh_token.as_deref(), Some("new-refresh"));
        assert_eq!(
            app.config.session_id, None,
            "old session id must not carry over"
        );
        assert_eq!(app.config.user_id, None, "old user id must not carry over");
        assert_eq!(
            app.config.country_code, "",
            "old country must not carry over when the new login omits it"
        );
        assert_eq!(app.config.prefs.volume, 44, "prefs are preserved");
        app.flush_config().unwrap();
        assert_eq!(config::load_config(&app.paths), app.config);
    }

    #[test]
    fn login_save_failure_blocks_home_and_signs_out() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut rx) = test_app(&dir);
        // A directory in place of config.json makes the persistence fail.
        std::fs::create_dir_all(app.paths.config_file()).unwrap();
        app.view = View::Search;
        app.login = LoginUiState::Requesting;
        app.login_attempt = Some(1);

        app.handle_api_event(ApiEvent::TokensUpdated {
            session_generation: 1,
            login_attempt: Some(1),
            update: login_token_update("lost-access", "lost-refresh"),
        });
        assert!(!app.signed_in(), "staged tokens never count as signed in");
        app.handle_api_event(ApiEvent::LoginFinished {
            attempt_id: 1,
            result: Ok(()),
        });
        wait_for_login_result(&mut app);

        assert_eq!(
            app.view,
            View::Search,
            "failed persistence must not enter Home"
        );
        assert!(!app.signed_in());
        assert!(app.config.access_token.is_none());
        assert!(app.config.refresh_token.is_none());
        assert_eq!(app.session_generation, None);
        assert_eq!(app.login_attempt, None);
        assert!(app.pending_login_save.is_none());
        assert_eq!(
            app.login,
            LoginUiState::Failed(i18n::strings(Language::En).login_save_failed.to_owned())
        );
        assert!(matches!(rx.try_recv(), Ok(WorkerCmd::SignOut)));
    }

    #[test]
    fn login_tokens_from_non_current_attempt_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _rx) = test_app(&dir);
        app.login_attempt = Some(2);
        app.login = LoginUiState::Requesting;

        app.handle_api_event(ApiEvent::TokensUpdated {
            session_generation: 1,
            login_attempt: Some(1),
            update: login_token_update("stale-access", "stale-refresh"),
        });
        assert!(
            !app.signed_in(),
            "tokens from another attempt must be rejected"
        );
        assert_eq!(app.session_generation, None);
        assert!(app.pending_login_save.is_none());

        app.handle_api_event(ApiEvent::LoginFinished {
            attempt_id: 1,
            result: Ok(()),
        });
        assert_eq!(app.login, LoginUiState::Requesting);
        assert_eq!(app.login_attempt, Some(2));

        // A LoginCode for a form that is already cancelling is ignored.
        app.login = LoginUiState::Cancelling;
        app.handle_api_event(ApiEvent::LoginCode {
            attempt_id: 2,
            user_code: "ABCD".to_owned(),
            url: "https://link.tidal.com/ABCD".to_owned(),
        });
        assert_eq!(app.login, LoginUiState::Cancelling);

        // After a cancelled terminal event, late tokens for it are rejected.
        app.handle_api_event(ApiEvent::LoginFinished {
            attempt_id: 2,
            result: Err(LOGIN_CANCELLED_CODE.to_owned()),
        });
        assert_eq!(app.login, LoginUiState::Failed(String::new()));
        assert_eq!(app.login_attempt, None);
        app.handle_api_event(ApiEvent::TokensUpdated {
            session_generation: 1,
            login_attempt: Some(2),
            update: login_token_update("late-access", "late-refresh"),
        });
        assert!(!app.signed_in());
        assert_eq!(app.session_generation, None);
    }

    #[test]
    fn begin_and_cancel_login_correlate_attempts_and_wait_for_worker() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut rx) = test_app(&dir);

        app.begin_login();
        assert_eq!(app.login, LoginUiState::Requesting);
        assert_eq!(app.login_attempt, Some(1));
        assert!(matches!(
            rx.try_recv(),
            Ok(WorkerCmd::StartLogin { attempt_id: 1 })
        ));

        app.cancel_login();
        assert_eq!(
            app.login,
            LoginUiState::Cancelling,
            "UI must wait for the worker terminal event instead of declaring cancellation"
        );
        assert_eq!(app.login_attempt, Some(1));
        assert!(matches!(
            rx.try_recv(),
            Ok(WorkerCmd::CancelLogin { attempt_id: 1 })
        ));

        app.handle_api_event(ApiEvent::LoginFinished {
            attempt_id: 1,
            result: Err(LOGIN_CANCELLED_CODE.to_owned()),
        });
        assert_eq!(app.login, LoginUiState::Failed(String::new()));
        assert_eq!(app.login_attempt, None);

        // Retry allocates a fresh attempt id.
        app.begin_login();
        assert_eq!(app.login, LoginUiState::Requesting);
        assert_eq!(app.login_attempt, Some(2));
        assert!(matches!(
            rx.try_recv(),
            Ok(WorkerCmd::StartLogin { attempt_id: 2 })
        ));
    }

    #[test]
    fn login_commands_fail_loudly_when_worker_is_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, rx) = test_app(&dir);
        drop(rx);

        app.begin_login();
        assert_eq!(
            app.login,
            LoginUiState::Failed(
                i18n::strings(Language::En)
                    .login_worker_unavailable
                    .to_owned()
            )
        );
        assert_eq!(app.login_attempt, None);

        app.login = LoginUiState::Waiting {
            user_code: "ABCD".to_owned(),
            url: "https://link.tidal.com/ABCD".to_owned(),
        };
        app.login_attempt = Some(9);
        app.cancel_login();
        assert_eq!(
            app.login,
            LoginUiState::Failed(
                i18n::strings(Language::En)
                    .login_worker_unavailable
                    .to_owned()
            )
        );
        assert_eq!(app.login_attempt, None);
    }

    #[test]
    fn response_connectivity_is_gated_on_active_signed_in_generation() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _rx) = test_app_with_config(&dir, signed_in_config());
        assert!(!app.offline);

        app.handle_api_event(ApiEvent::Response {
            id: 1,
            session_generation: 1,
            result: Err(ApiError::Transport("network down".to_owned())),
        });
        assert!(app.offline);

        app.handle_api_event(ApiEvent::Response {
            id: 2,
            session_generation: 1,
            result: Err(ApiError::Api {
                status: 500,
                message: "boom".to_owned(),
            }),
        });
        assert!(
            app.offline,
            "non-transport errors leave the offline flag untouched"
        );

        app.handle_api_event(ApiEvent::Response {
            id: 3,
            session_generation: 1,
            result: Ok(ApiPayload::Unit),
        });
        assert!(!app.offline, "any successful response clears offline");

        app.handle_api_event(ApiEvent::Response {
            id: 4,
            session_generation: 1,
            result: Err(ApiError::Unauthorized("session rejected".to_owned())),
        });
        assert!(
            !app.offline,
            "authorization rejections are not transport failures"
        );

        // A delayed response from a discarded generation must be ignored.
        app.handle_api_event(ApiEvent::Response {
            id: 5,
            session_generation: 0,
            result: Err(ApiError::Transport("stale".to_owned())),
        });
        assert!(!app.offline);
        app.handle_api_event(ApiEvent::Response {
            id: 6,
            session_generation: 1,
            result: Err(ApiError::Transport("again".to_owned())),
        });
        assert!(app.offline);
        app.handle_api_event(ApiEvent::Response {
            id: 7,
            session_generation: 0,
            result: Ok(ApiPayload::Unit),
        });
        assert!(app.offline, "stale success must not clear offline");

        // Signed-out apps never toggle connectivity from responses.
        let dir2 = tempfile::tempdir().unwrap();
        let (mut signed_out, _rx2) = test_app(&dir2);
        signed_out.handle_api_event(ApiEvent::Response {
            id: 8,
            session_generation: 1,
            result: Err(ApiError::Transport("down".to_owned())),
        });
        assert!(!signed_out.offline);
    }

    #[test]
    fn connectivity_events_follow_active_generation() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _rx) = test_app_with_config(&dir, signed_in_config());

        app.handle_api_event(ApiEvent::Connectivity {
            session_generation: 1,
            offline: true,
        });
        assert!(app.offline);

        app.handle_api_event(ApiEvent::Connectivity {
            session_generation: 0,
            offline: false,
        });
        assert!(app.offline, "stale connectivity must be ignored");

        app.handle_api_event(ApiEvent::Connectivity {
            session_generation: 1,
            offline: false,
        });
        assert!(!app.offline);
    }

    #[test]
    fn sign_out_clears_session_ignores_stale_tokens_and_persists_clear() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut rx) = test_app_with_config(&dir, signed_in_config());
        app.config.prefs.volume = 44;
        config::save_config(&app.paths, &app.config).unwrap();
        app.view = View::Album(3);
        app.nav_stack = vec![View::Home];

        // Queue a token snapshot save before sign-out; the later clear must
        // win in the ordered writer.
        app.handle_api_event(ApiEvent::TokensUpdated {
            session_generation: 1,
            login_attempt: None,
            update: login_token_update("fresh-access", "fresh-refresh"),
        });
        assert_eq!(app.config.access_token.as_deref(), Some("fresh-access"));

        app.sign_out();

        assert!(!app.signed_in());
        assert_eq!(app.session_generation, None);
        assert_eq!(app.login, LoginUiState::Idle);
        assert_eq!(app.login_attempt, None);
        assert!(!app.offline);
        assert_eq!(app.view, View::Home);
        assert!(app.nav_stack.is_empty());
        assert!(matches!(rx.try_recv(), Ok(WorkerCmd::SignOut)));

        // A token update queued before sign-out is not accepted afterwards.
        app.handle_api_event(ApiEvent::TokensUpdated {
            session_generation: 1,
            login_attempt: None,
            update: login_token_update("resurrected-access", "resurrected-refresh"),
        });
        assert!(
            !app.signed_in(),
            "stale token update must not resurrect credentials"
        );
        assert!(app.config.access_token.is_none());

        app.flush_config().unwrap();
        assert_eq!(app.sign_out_result, Some(Ok(WriteOutcome::Applied)));
        let disk = config::load_config(&app.paths);
        assert!(disk.access_token.is_none());
        assert!(disk.refresh_token.is_none());
        assert_eq!(disk.prefs.volume, 44);
    }

    #[test]
    fn sign_out_reports_persistence_failure_and_retry_clears_disk() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _rx) = test_app_with_config(&dir, signed_in_config());
        app.config.prefs.volume = 44;
        config::save_config(&app.paths, &app.config).unwrap();
        std::fs::create_dir_all(tmp_dir_blocker(&app.paths)).unwrap();

        app.sign_out();
        assert_eq!(app.sign_out_result, None);
        let flush_result = app.flush_config();
        assert!(
            flush_result.is_err(),
            "failed sign-out clear must surface at the barrier"
        );
        assert!(
            matches!(app.sign_out_result, Some(Err(_))),
            "sign-out must observe the failed disk clear"
        );
        let error = app
            .persistence_error
            .as_ref()
            .expect("sign-out failure must surface a retryable error");
        assert_eq!(error.kind, StorageErrorKind::Clear);
        assert_eq!(
            config::load_config(&app.paths).refresh_token.as_deref(),
            Some("old-refresh")
        );

        std::fs::remove_dir_all(tmp_dir_blocker(&app.paths)).unwrap();
        app.retry_persistence();
        app.flush_config().unwrap();
        assert_eq!(app.sign_out_result, Some(Ok(WriteOutcome::Applied)));
        assert_eq!(app.persistence_error, None);
        let disk = config::load_config(&app.paths);
        assert!(disk.access_token.is_none());
        assert!(disk.refresh_token.is_none());
        assert_eq!(disk.prefs.volume, 44);
    }

    #[test]
    fn open_view_back_and_set_language_persist() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _rx) = test_app(&dir);

        app.open_view(View::Search);
        assert_eq!(app.view, View::Search);
        assert_eq!(app.nav_stack, vec![View::Home]);

        app.open_view(View::Search);
        assert_eq!(
            app.nav_stack,
            vec![View::Home],
            "same view is not pushed twice"
        );

        app.open_view(View::Library(LibraryTab::Tracks));
        assert_eq!(app.view, View::Library(LibraryTab::Tracks));
        assert_eq!(app.nav_stack, vec![View::Home, View::Search]);

        app.back();
        assert_eq!(app.view, View::Search);
        assert_eq!(app.nav_stack, vec![View::Home]);

        app.back();
        assert_eq!(app.view, View::Home);
        assert!(app.nav_stack.is_empty());

        app.back();
        assert_eq!(app.view, View::Home, "back on empty history is a no-op");

        app.set_language(LanguagePref::Es);
        assert_eq!(app.lang, Language::Es);
        assert_eq!(app.config.prefs.language, LanguagePref::Es);
        app.flush_config().unwrap();
        assert_eq!(
            config::load_config(&app.paths).prefs.language,
            LanguagePref::Es
        );

        app.set_language(LanguagePref::En);
        assert_eq!(app.lang, Language::En);
        app.flush_config().unwrap();
        assert_eq!(
            config::load_config(&app.paths).prefs.language,
            LanguagePref::En
        );
    }

    #[test]
    fn login_view_auto_starts_login_when_idle() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app(&dir);
        assert_eq!(app.login, LoginUiState::Idle);

        let ctx = egui::Context::default();
        let output = ctx.run_ui(egui::RawInput::default(), |ui| {
            app.show_login(ui);
        });
        output.drop_without_applying_deltas();

        assert_eq!(app.login, LoginUiState::Requesting);
        assert_eq!(app.login_attempt, Some(1));
        assert!(matches!(
            cmd_rx.try_recv(),
            Ok(WorkerCmd::StartLogin { attempt_id: 1 })
        ));
    }

    #[test]
    fn failed_renewal_clear_uses_last_persisted_binding_not_newer_memory() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _rx) = test_app_with_config(&dir, signed_in_config());
        app.config.prefs.volume = 42;
        config::save_config(&app.paths, &app.config).unwrap();
        // Block storage so renewal A -> B fails: disk still holds A.
        std::fs::create_dir_all(tmp_dir_blocker(&app.paths)).unwrap();
        app.handle_api_event(ApiEvent::TokensUpdated {
            session_generation: 1,
            login_attempt: None,
            update: TokenUpdate {
                access_token: "unwritten-access".to_owned(),
                refresh_token: Some("unwritten-refresh".to_owned()),
                expires_at: "2035-01-01T00:00:00Z".to_owned(),
                session_id: Some("unwritten-session".to_owned()),
                user_id: Some(1),
                country_code: Some("US".to_owned()),
            },
        });
        assert!(app.flush_config().is_err());
        assert!(app.persistence_error.is_some());
        assert_eq!(
            app.persisted_binding,
            signed_in_config().credential_binding()
        );
        assert_eq!(
            config::load_config(&app.paths).access_token.as_deref(),
            Some("old-access")
        );

        // Storage recovers, then the session expires. The clear must expect the
        // LAST PERSISTED binding A (not the unwritten in-memory B).
        std::fs::remove_dir_all(tmp_dir_blocker(&app.paths)).unwrap();
        app.handle_api_event(ApiEvent::SessionExpired {
            session_generation: 1,
            detail: "invalid_grant".to_owned(),
        });
        app.flush_config().unwrap();
        let disk = config::load_config(&app.paths);
        assert!(disk.access_token.is_none(), "persisted A must be cleared");
        assert!(disk.refresh_token.is_none());
        assert_eq!(disk.prefs.volume, 42);
        assert_eq!(app.persistence_error, None, "stale renewal error dismissed");
    }

    #[test]
    fn stale_renewal_retry_never_resurrects_after_session_end() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _rx) = test_app_with_config(&dir, signed_in_config());
        config::save_config(&app.paths, &app.config).unwrap();
        std::fs::create_dir_all(tmp_dir_blocker(&app.paths)).unwrap();
        app.handle_api_event(ApiEvent::TokensUpdated {
            session_generation: 1,
            login_attempt: None,
            update: TokenUpdate {
                access_token: "stale-renewed-access".to_owned(),
                refresh_token: Some("stale-renewed-refresh".to_owned()),
                expires_at: "2035-01-01T00:00:00Z".to_owned(),
                session_id: Some("stale-renewed-session".to_owned()),
                user_id: Some(1),
                country_code: Some("US".to_owned()),
            },
        });
        // Renewal save fails (storage blocked).
        assert!(app.flush_config().is_err());
        assert_eq!(
            app.persistence_error.as_ref().map(|e| e.kind),
            Some(StorageErrorKind::Save)
        );

        // Session expires while storage is still blocked: the clear fails too.
        app.handle_api_event(ApiEvent::SessionExpired {
            session_generation: 1,
            detail: "invalid_grant".to_owned(),
        });
        assert!(app.flush_config().is_err());
        assert_eq!(
            app.persistence_error.as_ref().map(|e| e.kind),
            Some(StorageErrorKind::Clear)
        );
        assert!(!app.signed_in());

        // Storage recovers; Retry must apply the latest clear, never the old
        // authenticated renewal snapshot.
        std::fs::remove_dir_all(tmp_dir_blocker(&app.paths)).unwrap();
        app.retry_persistence();
        app.flush_config().unwrap();
        let disk = config::load_config(&app.paths);
        assert!(
            disk.access_token.is_none(),
            "stale renewal must not be replayed"
        );
        assert!(disk.refresh_token.is_none());
        assert_eq!(disk.prefs, signed_in_config().prefs);
        assert_eq!(app.persistence_error, None);
    }

    #[test]
    fn retry_after_failed_renewal_applies_latest_snapshot_not_obsolete_one() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _rx) = test_app_with_config(&dir, signed_in_config());
        config::save_config(&app.paths, &app.config).unwrap();
        std::fs::create_dir_all(tmp_dir_blocker(&app.paths)).unwrap();

        // First renewal B fails.
        app.handle_api_event(ApiEvent::TokensUpdated {
            session_generation: 1,
            login_attempt: None,
            update: TokenUpdate {
                access_token: "obsolete-b-access".to_owned(),
                refresh_token: Some("obsolete-b-refresh".to_owned()),
                expires_at: "2035-01-01T00:00:00Z".to_owned(),
                session_id: Some("obsolete-b-session".to_owned()),
                user_id: Some(1),
                country_code: Some("US".to_owned()),
            },
        });
        assert!(app.flush_config().is_err());
        assert_eq!(
            app.persistence_error.as_ref().map(|e| e.kind),
            Some(StorageErrorKind::Save)
        );

        // Storage recovers; a newer renewal C supersedes B in memory and is
        // attempted against the last persisted binding A.
        std::fs::remove_dir_all(tmp_dir_blocker(&app.paths)).unwrap();
        app.handle_api_event(ApiEvent::TokensUpdated {
            session_generation: 1,
            login_attempt: None,
            update: TokenUpdate {
                access_token: "latest-c-access".to_owned(),
                refresh_token: Some("latest-c-refresh".to_owned()),
                expires_at: "2036-01-01T00:00:00Z".to_owned(),
                session_id: Some("latest-c-session".to_owned()),
                user_id: Some(1),
                country_code: Some("US".to_owned()),
            },
        });
        app.flush_config().unwrap();
        let disk = config::load_config(&app.paths);
        assert_eq!(disk.access_token.as_deref(), Some("latest-c-access"));
        assert_eq!(disk.session_id.as_deref(), Some("latest-c-session"));
        assert_eq!(
            app.persisted_binding,
            disk.credential_binding(),
            "last persisted binding advances only to the applied snapshot"
        );
        assert_eq!(app.persistence_error, None, "superseded error dismissed");
    }

    #[test]
    fn skipped_sign_out_is_not_reported_as_applied_clear() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _rx) = test_app_with_config(&dir, signed_in_config());
        // Another instance saved a newer login B on disk.
        let mut newer = signed_in_config();
        newer.access_token = Some("newer-access".to_owned());
        newer.refresh_token = Some("newer-refresh".to_owned());
        newer.session_id = Some("newer-session".to_owned());
        newer.prefs.volume = 77;
        config::save_config(&app.paths, &newer).unwrap();

        app.sign_out();
        app.flush_config().unwrap();

        assert_eq!(
            app.sign_out_result,
            Some(Ok(WriteOutcome::SkippedBindingMismatch)),
            "a skipped clear must not be reported as a successful disk clear"
        );
        assert_eq!(app.persistence_error, None);
        assert_eq!(
            config::load_config(&app.paths),
            newer,
            "the newer disk login is preserved"
        );
    }

    #[test]
    fn fresh_login_success_dismisses_superseded_clear_error() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _rx) = test_app_with_config(&dir, signed_in_config());
        config::save_config(&app.paths, &app.config).unwrap();
        std::fs::create_dir_all(tmp_dir_blocker(&app.paths)).unwrap();

        // Expiry clear fails against old binding A.
        app.handle_api_event(ApiEvent::SessionExpired {
            session_generation: 1,
            detail: "invalid_grant".to_owned(),
        });
        assert!(app.flush_config().is_err());
        assert_eq!(
            app.persistence_error.as_ref().map(|e| e.kind),
            Some(StorageErrorKind::Clear)
        );

        // Storage recovers and a fresh login saves successfully.
        std::fs::remove_dir_all(tmp_dir_blocker(&app.paths)).unwrap();
        app.login = LoginUiState::Requesting;
        app.login_attempt = Some(1);
        app.handle_api_event(ApiEvent::TokensUpdated {
            session_generation: 2,
            login_attempt: Some(1),
            update: login_token_update("fresh-login-access", "fresh-login-refresh"),
        });
        app.handle_api_event(ApiEvent::LoginFinished {
            attempt_id: 1,
            result: Ok(()),
        });
        wait_for_login_result(&mut app);

        assert!(app.signed_in());
        assert_eq!(app.view, View::Home);
        assert_eq!(
            app.persistence_error, None,
            "the successful fresh login supersedes the old clear error/retry"
        );
        let disk = config::load_config(&app.paths);
        assert_eq!(disk.access_token.as_deref(), Some("fresh-login-access"));
        assert_eq!(disk.refresh_token.as_deref(), Some("fresh-login-refresh"));
    }

    #[test]
    fn exit_flushes_token_update_queued_from_worker() {
        let dir = tempfile::tempdir().unwrap();
        let (app, _cmd_rx, event_tx) = test_app_parts(&dir, signed_in_config());
        config::save_config(&app.paths, &app.config).unwrap();
        let paths = app.paths.clone();

        // A worker renewal event is queued in the App handoff but not yet
        // drained when the app exits.
        event_tx
            .send(ApiEvent::TokensUpdated {
                session_generation: 1,
                login_attempt: None,
                update: TokenUpdate {
                    access_token: "exit-access".to_owned(),
                    refresh_token: Some("exit-refresh".to_owned()),
                    expires_at: "2037-01-01T00:00:00Z".to_owned(),
                    session_id: Some("exit-session".to_owned()),
                    user_id: Some(1),
                    country_code: Some("US".to_owned()),
                },
            })
            .unwrap();

        // Graceful shutdown drains the handoff, enqueues the token write and
        // flushes ConfigWriter before returning.
        drop(app);

        let disk = config::load_config(&paths);
        assert_eq!(
            disk.access_token.as_deref(),
            Some("exit-access"),
            "queued worker token update must be persisted by the exit flush"
        );
        assert_eq!(disk.refresh_token.as_deref(), Some("exit-refresh"));
        assert_eq!(disk.session_id.as_deref(), Some("exit-session"));
    }

    #[test]
    fn retry_click_during_pending_renewal_is_honored_when_write_fails() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _rx) = test_app_with_config(&dir, signed_in_config());
        config::save_config(&app.paths, &app.config).unwrap();
        let blocker = tmp_dir_blocker(&app.paths);
        std::fs::create_dir_all(&blocker).unwrap();

        // First renewal fails and leaves the retryable Save banner visible.
        app.handle_api_event(ApiEvent::TokensUpdated {
            session_generation: 1,
            login_attempt: None,
            update: TokenUpdate {
                access_token: "first-retry-access".to_owned(),
                refresh_token: Some("first-retry-refresh".to_owned()),
                expires_at: "2035-01-01T00:00:00Z".to_owned(),
                session_id: Some("old-session".to_owned()),
                user_id: Some(1),
                country_code: Some("US".to_owned()),
            },
        });
        assert!(app.flush_config().is_err());
        assert_eq!(
            app.persistence_error.as_ref().map(|error| error.kind),
            Some(StorageErrorKind::Save)
        );
        assert!(app.persistence_error.is_some());

        // A newer renewal starts a write while the error banner remains visible.
        let processed_before = app.config_writer.processed_count();
        app.handle_api_event(ApiEvent::TokensUpdated {
            session_generation: 1,
            login_attempt: None,
            update: TokenUpdate {
                access_token: "with-retry-access".to_owned(),
                refresh_token: Some("with-retry-refresh".to_owned()),
                expires_at: "2036-01-01T00:00:00Z".to_owned(),
                session_id: Some("old-session".to_owned()),
                user_id: Some(1),
                country_code: Some("US".to_owned()),
            },
        });
        assert!(
            app.session_write.is_some(),
            "pending renewal write with the error banner visible"
        );
        assert!(app.persistence_error.is_some());
        // Wait for an explicit writer signal proving the pending command failed
        // while the App has not consumed its acknowledgement yet.
        wait_for_writer_processed(&app, processed_before);

        // User clicks Retry while that write is pending; storage recovers before
        // the app consumes the pending write's failure acknowledgement.
        app.retry_persistence();
        assert!(
            app.persistence_error.is_some(),
            "error banner stays visible while the pending write resolves"
        );
        std::fs::remove_dir_all(&blocker).unwrap();
        let flush = app.flush_config();
        assert!(
            flush.is_err(),
            "the barrier still reports the failed in-flight command"
        );

        // The click was honored once the pending write failed: latest state saved.
        assert_eq!(app.persistence_error, None);
        assert!(app.session_write.is_none());
        let disk = config::load_config(&app.paths);
        assert_eq!(disk.access_token.as_deref(), Some("with-retry-access"));
        assert_eq!(disk.refresh_token.as_deref(), Some("with-retry-refresh"));
        assert_eq!(app.persisted_binding, disk.credential_binding());
    }

    #[test]
    fn retry_click_during_pending_expiry_clear_is_honored_when_write_fails() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _rx) = test_app_with_config(&dir, signed_in_config());
        config::save_config(&app.paths, &app.config).unwrap();
        let blocker = tmp_dir_blocker(&app.paths);
        std::fs::create_dir_all(&blocker).unwrap();

        // Expiry clear fails once and leaves the retryable Clear banner visible.
        app.handle_api_event(ApiEvent::SessionExpired {
            session_generation: 1,
            detail: "invalid_grant".to_owned(),
        });
        assert!(app.flush_config().is_err());
        assert_eq!(
            app.persistence_error.as_ref().map(|error| error.kind),
            Some(StorageErrorKind::Clear)
        );
        assert_eq!(app.clear_desired, Some(ClearPurpose::SessionExpiry));
        assert!(app.session_write.is_none());

        // First Retry click queues a new clear; the banner remains visible while
        // the write is pending.
        let processed_before = app.config_writer.processed_count();
        app.retry_persistence();
        assert!(app.session_write.is_some());
        assert!(app.persistence_error.is_some());
        // Wait for an explicit writer signal proving the clear already failed
        // while its acknowledgement is still unprocessed by the App.
        wait_for_writer_processed(&app, processed_before);
        // Second click while that clear is pending must not be discarded.
        app.retry_persistence();
        std::fs::remove_dir_all(&blocker).unwrap();
        let flush = app.flush_config();
        assert!(flush.is_err());

        assert_eq!(app.persistence_error, None);
        assert!(app.session_write.is_none());
        assert_eq!(app.clear_desired, None);
        let disk = config::load_config(&app.paths);
        assert!(disk.access_token.is_none());
        assert!(disk.refresh_token.is_none());
    }

    #[test]
    fn login_save_failure_preserves_pending_expiry_clear_ack_and_reports_both() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _rx) = test_app_with_config(&dir, signed_in_config());
        config::save_config(&app.paths, &app.config).unwrap();
        let blocker = tmp_dir_blocker(&app.paths);
        std::fs::create_dir_all(&blocker).unwrap();

        // Old session expires while the device-login form is active: the
        // expiry clear is queued (and fails in the writer, ack still unread).
        app.login = LoginUiState::Requesting;
        app.login_attempt = Some(1);
        app.handle_api_event(ApiEvent::SessionExpired {
            session_generation: 1,
            detail: "invalid_grant".to_owned(),
        });
        assert!(app.session_write.is_some(), "expiry clear queued");
        assert_eq!(app.clear_desired, Some(ClearPurpose::SessionExpiry));

        // Fresh login commits and queues its save_fresh behind the clear.
        app.handle_api_event(ApiEvent::TokensUpdated {
            session_generation: 2,
            login_attempt: Some(1),
            update: login_token_update("fresh-login-access", "fresh-login-refresh"),
        });
        app.handle_api_event(ApiEvent::LoginFinished {
            attempt_id: 1,
            result: Ok(()),
        });

        // Poll the login save failure before the clear acknowledgement.
        wait_for_login_result(&mut app);
        assert!(matches!(app.login, LoginUiState::Failed(_)));
        assert!(app.pending_login_save.is_none());
        assert!(
            app.session_write.is_some(),
            "pending expiry-clear ack must survive the login save failure"
        );

        // Processing the clear ack reports the clear failure too: both failures
        // are visible (login error + storage banner) and retryable.
        let _ = app.flush_config();
        assert_eq!(
            app.persistence_error.as_ref().map(|error| error.kind),
            Some(StorageErrorKind::Clear),
            "old clear failure must still surface after login save failure"
        );
        assert_eq!(app.clear_desired, Some(ClearPurpose::SessionExpiry));
        assert_eq!(
            config::load_config(&app.paths).access_token.as_deref(),
            Some("old-access"),
            "old credentials still on disk until the clear succeeds"
        );

        // Storage recovers: Retry clears the old profile.
        std::fs::remove_dir_all(&blocker).unwrap();
        app.retry_persistence();
        app.flush_config().unwrap();
        let disk = config::load_config(&app.paths);
        assert!(disk.access_token.is_none());
        assert!(disk.refresh_token.is_none());
        assert_eq!(app.persistence_error, None);
    }

    #[test]
    fn shutdown_with_profile_lock_held_is_bounded_and_leaves_unsaved() {
        let dir = tempfile::tempdir().unwrap();
        let (app, _cmd_rx, event_tx) = test_app_parts(&dir, signed_in_config());
        config::save_config(&app.paths, &app.config).unwrap();
        let paths = app.paths.clone();

        // Another instance holds config.lock past this App's shutdown budget.
        let lock_file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(paths.config_lock_file())
            .unwrap();
        lock_file.lock().unwrap();
        let holder = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(900));
            drop(lock_file);
        });

        event_tx
            .send(ApiEvent::TokensUpdated {
                session_generation: 1,
                login_attempt: None,
                update: TokenUpdate {
                    access_token: "unsaved-access".to_owned(),
                    refresh_token: Some("unsaved-refresh".to_owned()),
                    expires_at: "2037-01-01T00:00:00Z".to_owned(),
                    session_id: Some("old-session".to_owned()),
                    user_id: Some(1),
                    country_code: Some("US".to_owned()),
                },
            })
            .unwrap();

        let started = std::time::Instant::now();
        drop(app);
        let elapsed = started.elapsed();
        holder.join().unwrap();

        assert!(
            elapsed < Duration::from_millis(700),
            "shutdown must honor its deadline instead of waiting for config.lock: {elapsed:?}"
        );
        let disk = config::load_config(&paths);
        assert_eq!(
            disk.access_token.as_deref(),
            Some("old-access"),
            "the locked profile must not be overwritten; the write is reported unsaved"
        );
    }

    #[test]
    fn expired_offline_startup_shows_login_without_auto_start_and_recovers_on_renewal() {
        let dir = tempfile::tempdir().unwrap();
        let mut expired = signed_in_config();
        expired.expires_at = Some("2020-01-01T00:00:00Z".to_owned());
        // Keep the event sender alive so the channel is not treated as a dead
        // worker while reconnect-pending.
        let (mut app, mut cmd_rx, _event_tx) = test_app_parts(&dir, expired.clone());
        config::save_config(&app.paths, &expired).unwrap();
        app.handle_api_event(ApiEvent::Connectivity {
            session_generation: 1,
            offline: true,
        });
        assert!(app.offline);

        // Startup validation failed transport with expired tokens: shell shows
        // Login (offline banner) without auto-starting the device flow.
        let ctx = egui::Context::default();
        let output = ctx.run_ui(egui::RawInput::default(), |ui| {
            crate::ui::shell::show(ui, &mut app);
        });
        output.drop_without_applying_deltas();
        assert_eq!(
            app.login,
            LoginUiState::Idle,
            "reconnect pending must not auto-start the device flow"
        );
        assert!(
            cmd_rx.try_recv().is_err(),
            "no StartLogin command may be sent while reconnecting"
        );
        assert!(
            crate::ui::shell::shows_login(&app.view, app.session_usable()),
            "expired offline session must render Login in the content area"
        );
        assert!(
            !crate::ui::shell::shows_login(&View::Downloads, app.session_usable())
                && !crate::ui::shell::shows_login(&View::Settings, app.session_usable()),
            "Descargas and Ajustes remain reachable"
        );

        // Background renewal succeeds: signed-in Home replaces Login without
        // requiring a fresh device authorization.
        app.handle_api_event(ApiEvent::TokensUpdated {
            session_generation: 1,
            login_attempt: None,
            update: TokenUpdate {
                access_token: "renewed-access".to_owned(),
                refresh_token: Some("renewed-refresh".to_owned()),
                expires_at: "2036-01-01T00:00:00Z".to_owned(),
                session_id: Some("old-session".to_owned()),
                user_id: Some(1),
                country_code: Some("US".to_owned()),
            },
        });
        app.handle_api_event(ApiEvent::Connectivity {
            session_generation: 1,
            offline: false,
        });
        assert!(app.signed_in());
        assert!(app.session_usable());
        assert!(!app.offline);
        let output = ctx.run_ui(egui::RawInput::default(), |ui| {
            crate::ui::shell::show(ui, &mut app);
        });
        output.drop_without_applying_deltas();
        assert_eq!(app.login, LoginUiState::Idle);
        // Rendering the recovered signed-in Home loads its mixes; no device
        // login command may be sent.
        assert_no_login_or_signout_cmd(&mut cmd_rx);
        assert!(!crate::ui::shell::shows_login(
            &app.view,
            app.session_usable()
        ));
        app.flush_config().unwrap();
        let disk = config::load_config(&app.paths);
        assert_eq!(disk.access_token.as_deref(), Some("renewed-access"));
    }

    #[test]
    fn expired_offline_session_auto_starts_login_only_after_confirmed_rejection() {
        let dir = tempfile::tempdir().unwrap();
        let mut expired = signed_in_config();
        expired.expires_at = Some("2020-01-01T00:00:00Z".to_owned());
        let (mut app, mut cmd_rx, _event_tx) = test_app_parts(&dir, expired.clone());
        config::save_config(&app.paths, &expired).unwrap();
        app.handle_api_event(ApiEvent::Connectivity {
            session_generation: 1,
            offline: true,
        });
        let ctx = egui::Context::default();
        let output = ctx.run_ui(egui::RawInput::default(), |ui| {
            crate::ui::shell::show(ui, &mut app);
        });
        output.drop_without_applying_deltas();
        assert_eq!(app.login, LoginUiState::Idle);
        assert!(cmd_rx.try_recv().is_err());

        // Confirmed authorization rejection ends reconnect-pending; the login
        // view auto-starts (existing Retry/flow behavior).
        app.handle_api_event(ApiEvent::SessionExpired {
            session_generation: 1,
            detail: "invalid_grant".to_owned(),
        });
        assert!(!app.offline);
        assert!(app.clear_desired.is_some());
        let output = ctx.run_ui(egui::RawInput::default(), |ui| {
            crate::ui::shell::show(ui, &mut app);
        });
        output.drop_without_applying_deltas();
        assert_eq!(app.login, LoginUiState::Requesting);
        assert_eq!(app.login_attempt, Some(1));
        assert!(matches!(
            cmd_rx.try_recv(),
            Ok(WorkerCmd::StartLogin { attempt_id: 1 })
        ));
    }

    #[test]
    fn fresh_login_lookup_timeout_finish_stays_offline_until_online() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _rx) = test_app(&dir);
        app.login = LoginUiState::Requesting;
        app.login_attempt = Some(1);
        let mut update = login_token_update("timeout-login-access", "timeout-login-refresh");
        update.session_id = None;
        update.user_id = None;
        update.country_code = None;

        app.handle_api_event(ApiEvent::TokensUpdated {
            session_generation: 1,
            login_attempt: Some(1),
            update,
        });
        app.handle_api_event(ApiEvent::LoginFinished {
            attempt_id: 1,
            result: Ok(()),
        });
        // The worker reports the new generation offline while /sessions lookup
        // retries in the background (event may arrive before the save ack).
        app.handle_api_event(ApiEvent::Connectivity {
            session_generation: 1,
            offline: true,
        });
        wait_for_login_result(&mut app);

        assert!(app.signed_in());
        assert!(app.session_usable());
        assert_eq!(app.view, View::Home);
        assert!(
            app.offline,
            "fresh login with a timed-out session lookup stays offline"
        );
        let disk = config::load_config(&app.paths);
        assert_eq!(disk.access_token.as_deref(), Some("timeout-login-access"));
        assert_eq!(disk.session_id, None);

        // Background lookup recovery publishes metadata + online transition.
        app.handle_api_event(ApiEvent::TokensUpdated {
            session_generation: 1,
            login_attempt: None,
            update: TokenUpdate {
                access_token: "timeout-login-access".to_owned(),
                refresh_token: Some("timeout-login-refresh".to_owned()),
                expires_at: "2031-02-03T04:05:06Z".to_owned(),
                session_id: Some("sess-recovered".to_owned()),
                user_id: Some(4242),
                country_code: Some("AR".to_owned()),
            },
        });
        app.handle_api_event(ApiEvent::Connectivity {
            session_generation: 1,
            offline: false,
        });
        app.flush_config().unwrap();
        assert!(!app.offline);
        assert_eq!(app.config.session_id.as_deref(), Some("sess-recovered"));
        let disk = config::load_config(&app.paths);
        assert_eq!(disk.session_id.as_deref(), Some("sess-recovered"));
        assert_eq!(app.persistence_error, None);
    }

    #[test]
    fn successful_fresh_login_save_supersedes_a_still_pending_clear_ack() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _rx) = test_app_with_config(&dir, signed_in_config());
        std::fs::create_dir_all(&app.paths.config_dir).unwrap();
        // A corrupt profile makes the expiry clear CAS fail (read/parse error),
        // while the unconditional fresh-login save still succeeds.
        std::fs::write(app.paths.config_file(), b"{corrupt").unwrap();
        app.login = LoginUiState::Requesting;
        app.login_attempt = Some(1);

        app.handle_api_event(ApiEvent::SessionExpired {
            session_generation: 1,
            detail: "invalid_grant".to_owned(),
        });
        assert!(app.session_write.is_some(), "expiry clear queued");

        app.handle_api_event(ApiEvent::TokensUpdated {
            session_generation: 2,
            login_attempt: Some(1),
            update: login_token_update("fresh-access", "fresh-refresh"),
        });
        app.handle_api_event(ApiEvent::LoginFinished {
            attempt_id: 1,
            result: Ok(()),
        });
        wait_for_login_result(&mut app);
        // The clear ack was not necessarily polled before the fresh save
        // applied; finish_login_success supersedes it either way.
        app.poll_persistence();

        assert!(app.signed_in());
        assert_eq!(app.view, View::Home);
        assert_eq!(
            app.persistence_error, None,
            "successful fresh save supersedes the pending clear error"
        );
        assert!(app.session_write.is_none());
        assert_eq!(app.clear_desired, None);
        let disk = config::load_config(&app.paths);
        assert_eq!(disk.access_token.as_deref(), Some("fresh-access"));
        assert_eq!(disk.refresh_token.as_deref(), Some("fresh-refresh"));
    }

    #[test]
    fn renewal_applies_after_another_instance_metadata_only_session_change() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _rx) = test_app_with_config(&dir, signed_in_config());
        config::save_config(&app.paths, &app.config).unwrap();
        // Another instance persists a fresh /sessions lookup for the same login:
        // same credential pair, only the ephemeral session id changed.
        let mut metadata_only = signed_in_config();
        metadata_only.session_id = Some("other-instance-session".to_owned());
        config::save_config(&app.paths, &metadata_only).unwrap();

        app.handle_api_event(ApiEvent::TokensUpdated {
            session_generation: 1,
            login_attempt: None,
            update: TokenUpdate {
                access_token: "renewed-access".to_owned(),
                refresh_token: Some("renewed-refresh".to_owned()),
                expires_at: "2036-01-01T00:00:00Z".to_owned(),
                session_id: Some("old-session".to_owned()),
                user_id: Some(1),
                country_code: Some("US".to_owned()),
            },
        });
        app.flush_config().unwrap();
        let disk = config::load_config(&app.paths);
        assert_eq!(
            disk.access_token.as_deref(),
            Some("renewed-access"),
            "metadata-only session id change must not skip the renewal save"
        );
        assert_eq!(disk.refresh_token.as_deref(), Some("renewed-refresh"));
        assert_eq!(app.persistence_error, None);
        assert_eq!(app.persisted_binding, disk.credential_binding());
    }

    #[test]
    fn staged_generation_expiry_before_save_ack_never_unlocks_home() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx, _event_tx) = test_app_parts(&dir, Config::default());
        config::save_config(&app.paths, &Config::default()).unwrap();
        let lock_file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(app.paths.config_lock_file())
            .unwrap();
        lock_file.lock().unwrap();

        app.login = LoginUiState::Requesting;
        app.login_attempt = Some(1);
        app.handle_api_event(ApiEvent::TokensUpdated {
            session_generation: 7,
            login_attempt: Some(1),
            update: login_token_update("staged-access", "staged-refresh"),
        });
        app.handle_api_event(ApiEvent::LoginFinished {
            attempt_id: 1,
            result: Ok(()),
        });
        assert_eq!(app.login, LoginUiState::Saving);
        assert!(app.pending_login_save.is_some());
        assert!(app.session_write.is_none());

        // Worker expires the staged generation before the first save ack has
        // been consumed (the writer is still blocked on config.lock).
        app.handle_api_event(ApiEvent::SessionExpired {
            session_generation: 7,
            detail: "invalid_grant".to_owned(),
        });
        assert!(app.pending_login_save.is_none(), "staged candidate cleared");
        assert_eq!(app.session_generation, None);
        assert!(!app.session_active);
        assert!(!app.signed_in());
        assert!(!app.session_usable());
        assert_ne!(app.login, LoginUiState::Saving);
        assert!(matches!(app.login, LoginUiState::Expired(_)));
        assert_eq!(app.clear_desired, Some(ClearPurpose::StagedLoginExpiry));
        assert!(app.staged_clear_binding.is_some());

        // Releasing the lock lets the queued save + conditional clear process:
        // the candidate snapshot is reconciled off disk and cannot unlock Home.
        drop(lock_file);
        app.flush_config().unwrap();
        app.poll_login_persistence();
        app.flush_config().unwrap();
        let disk = config::load_config(&app.paths);
        assert!(disk.access_token.is_none());
        assert!(disk.refresh_token.is_none());
        assert!(app.pending_login_save.is_none());
        assert!(!app.signed_in());
        assert!(!app.session_usable());
        assert_eq!(app.clear_desired, None);
        assert_eq!(app.staged_clear_binding, None);
        assert_eq!(app.persistence_error, None);
        assert!(
            cmd_rx.try_recv().is_err(),
            "no SignOut needed on staged expiry"
        );
    }

    #[test]
    fn staged_generation_expiry_reconciles_applied_snapshot_without_erasing_newer_login() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _cmd_rx, _event_tx) = test_app_parts(&dir, Config::default());
        app.login = LoginUiState::Requesting;
        app.login_attempt = Some(1);
        app.handle_api_event(ApiEvent::TokensUpdated {
            session_generation: 5,
            login_attempt: Some(1),
            update: login_token_update("staged-access", "staged-refresh"),
        });
        // First fresh save applies while LoginFinished has not arrived yet, so
        // App knows the committed snapshot without adopting it.
        wait_for_first_login_commit(&mut app);
        assert_eq!(app.login, LoginUiState::Saving);

        let mut newer = signed_in_config();
        newer.access_token = Some("newer-access".to_owned());
        newer.refresh_token = Some("newer-refresh".to_owned());
        newer.session_id = Some("newer-session".to_owned());
        newer.prefs.volume = 66;
        config::save_config(&app.paths, &newer).unwrap();

        app.handle_api_event(ApiEvent::SessionExpired {
            session_generation: 5,
            detail: "invalid_grant".to_owned(),
        });
        app.flush_config().unwrap();

        assert!(
            app.pending_login_save.is_none(),
            "staged candidate invalidated"
        );
        assert!(!app.signed_in());
        assert!(!app.session_usable());
        assert_eq!(
            config::load_config(&app.paths),
            newer,
            "conditional reconciliation must not erase another instance's newer login"
        );
        assert_eq!(app.persistence_error, None);
        assert_eq!(app.clear_desired, None);
        assert_eq!(app.staged_clear_binding, None);
    }

    #[test]
    fn follow_up_save_failure_keeps_committed_login_adopted_and_retryable() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx, _event_tx) = test_app_parts(&dir, Config::default());
        app.login = LoginUiState::Requesting;
        app.login_attempt = Some(1);
        let initial = login_token_update("first-access", "first-refresh");
        app.handle_api_event(ApiEvent::TokensUpdated {
            session_generation: 5,
            login_attempt: Some(1),
            update: initial.clone(),
        });
        wait_for_first_login_commit(&mut app);

        // Background lookup metadata arrives after the first save committed.
        app.handle_api_event(ApiEvent::TokensUpdated {
            session_generation: 5,
            login_attempt: None,
            update: TokenUpdate {
                access_token: "first-access".to_owned(),
                refresh_token: Some("first-refresh".to_owned()),
                expires_at: initial.expires_at.clone(),
                session_id: Some("sess-updated".to_owned()),
                user_id: Some(999),
                country_code: Some("UY".to_owned()),
            },
        });
        let blocker = tmp_dir_blocker(&app.paths);
        std::fs::create_dir_all(&blocker).unwrap();
        app.handle_api_event(ApiEvent::LoginFinished {
            attempt_id: 1,
            result: Ok(()),
        });
        let flush = app.flush_config();
        assert!(
            flush.is_err(),
            "follow-up metadata save failure must surface through the barrier"
        );
        assert_eq!(
            app.persistence_error.as_ref().map(|error| error.kind),
            Some(StorageErrorKind::Save)
        );
        assert!(app.signed_in(), "committed login stays adopted");
        assert!(app.session_usable());
        assert_eq!(app.view, View::Home);
        assert_eq!(app.login, LoginUiState::Idle);
        assert!(app.pending_login_save.is_none());
        // Adopting the login loads Home's mixes; the failure must never send
        // a worker SignOut (or any non-Home-load command).
        assert_no_login_or_signout_cmd(&mut cmd_rx);
        let disk = config::load_config(&app.paths);
        assert_eq!(
            disk.access_token.as_deref(),
            Some("first-access"),
            "disk keeps the first committed credential pair"
        );
        assert_eq!(disk.session_id.as_deref(), Some("sess-login"));

        std::fs::remove_dir_all(&blocker).unwrap();
        app.retry_persistence();
        app.flush_config().unwrap();
        assert_eq!(app.persistence_error, None);
        assert!(app.session_usable());
        let disk = config::load_config(&app.paths);
        assert_eq!(disk.session_id.as_deref(), Some("sess-updated"));
        assert_eq!(disk.user_id, Some(999));
        assert_eq!(disk.country_code, "UY");
        assert_eq!(disk.access_token.as_deref(), Some("first-access"));
    }

    #[test]
    fn follow_up_login_save_uses_first_applied_binding_and_preserves_newer_login() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _cmd_rx, _event_tx) = test_app_parts(&dir, Config::default());
        app.login = LoginUiState::Requesting;
        app.login_attempt = Some(1);
        let initial = login_token_update("first-access", "first-refresh");
        app.handle_api_event(ApiEvent::TokensUpdated {
            session_generation: 5,
            login_attempt: Some(1),
            update: initial.clone(),
        });
        wait_for_first_login_commit(&mut app);
        app.handle_api_event(ApiEvent::TokensUpdated {
            session_generation: 5,
            login_attempt: None,
            update: TokenUpdate {
                access_token: "first-access".to_owned(),
                refresh_token: Some("first-refresh".to_owned()),
                expires_at: initial.expires_at.clone(),
                session_id: Some("sess-updated".to_owned()),
                user_id: Some(999),
                country_code: Some("UY".to_owned()),
            },
        });
        // Another instance replaces the login before the follow-up save.
        let mut newer = signed_in_config();
        newer.access_token = Some("newer-access".to_owned());
        newer.refresh_token = Some("newer-refresh".to_owned());
        newer.session_id = Some("newer-session".to_owned());
        newer.prefs.volume = 66;
        config::save_config(&app.paths, &newer).unwrap();

        app.handle_api_event(ApiEvent::LoginFinished {
            attempt_id: 1,
            result: Ok(()),
        });
        app.flush_config().unwrap();

        assert!(app.pending_login_save.is_none());
        assert!(app.signed_in());
        assert_eq!(app.config.session_id.as_deref(), Some("sess-updated"));
        assert_eq!(
            config::load_config(&app.paths),
            newer,
            "follow-up must be conditional and preserve the newer disk login"
        );
        assert_eq!(
            app.persisted_binding.access_token.as_deref(),
            Some("first-access"),
            "skipped follow-up must not be recorded as persisted"
        );
        assert_eq!(app.persistence_error, None);
    }

    #[test]
    fn offline_cached_token_moves_to_reconnect_pending_at_margin_boundary() {
        use std::sync::{Arc, Mutex as StdMutex};

        let dir = tempfile::tempdir().unwrap();
        let start = Utc::now();
        let mut cfg = signed_in_config();
        cfg.expires_at = Some((start + TimeDelta::seconds(120)).to_rfc3339());
        let (mut app, mut cmd_rx, _event_tx) = test_app_parts(&dir, cfg.clone());
        config::save_config(&app.paths, &cfg).unwrap();
        let clock_now = Arc::new(StdMutex::new(start));
        let clock_value = clock_now.clone();
        let clock: ClockFn = Arc::new(move || {
            *clock_value
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
        });
        app.set_clock_for_tests(clock);
        app.handle_api_event(ApiEvent::Connectivity {
            session_generation: 1,
            offline: true,
        });
        assert!(app.offline);
        assert!(app.session_usable());
        let remaining = app
            .poll_session_expiry()
            .expect("offline expiry boundary is scheduled");
        assert!(
            remaining > Duration::from_secs(30) && remaining <= Duration::from_secs(60),
            "boundary should be ~60s away: {remaining:?}"
        );

        *clock_now
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = start + TimeDelta::seconds(59);
        assert!(app.session_usable());
        assert!(app.poll_session_expiry().is_some());

        *clock_now
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = start + TimeDelta::seconds(60);
        assert!(
            !app.session_usable(),
            "cached token inside the margin is not usable offline"
        );
        assert_eq!(app.poll_session_expiry(), None);
        assert!(!app.session_active);
        assert!(app.session_reconnecting);
        assert_eq!(app.config.access_token.as_deref(), Some("old-access"));
        assert_eq!(app.config.refresh_token.as_deref(), Some("old-refresh"));

        let ctx = egui::Context::default();
        let output = ctx.run_ui(egui::RawInput::default(), |ui| {
            crate::ui::shell::show(ui, &mut app);
        });
        output.drop_without_applying_deltas();
        assert_eq!(
            app.login,
            LoginUiState::Idle,
            "expired offline cached token must not start device flow"
        );
        assert!(cmd_rx.try_recv().is_err());
        assert!(crate::ui::shell::shows_login(
            &app.view,
            app.session_usable()
        ));

        // Background renewal still recovers the protected shell.
        app.handle_api_event(ApiEvent::TokensUpdated {
            session_generation: 1,
            login_attempt: None,
            update: TokenUpdate {
                access_token: "renewed-access".to_owned(),
                refresh_token: Some("renewed-refresh".to_owned()),
                expires_at: "2036-01-01T00:00:00Z".to_owned(),
                session_id: Some("old-session".to_owned()),
                user_id: Some(1),
                country_code: Some("US".to_owned()),
            },
        });
        app.handle_api_event(ApiEvent::Connectivity {
            session_generation: 1,
            offline: false,
        });
        assert!(!app.offline);
        assert!(app.session_active);
        assert!(!app.session_reconnecting);
        assert!(app.session_usable());
        app.flush_config().unwrap();
        let disk = config::load_config(&app.paths);
        assert_eq!(disk.access_token.as_deref(), Some("renewed-access"));
        assert_eq!(disk.refresh_token.as_deref(), Some("renewed-refresh"));
        let output = ctx.run_ui(egui::RawInput::default(), |ui| {
            crate::ui::shell::show(ui, &mut app);
        });
        output.drop_without_applying_deltas();
        assert_eq!(app.login, LoginUiState::Idle);
        assert_no_login_or_signout_cmd(&mut cmd_rx);
        assert!(!crate::ui::shell::shows_login(
            &app.view,
            app.session_usable()
        ));
    }

    #[test]
    fn worker_channel_disconnect_during_reconnect_shows_localized_error() {
        let dir = tempfile::tempdir().unwrap();
        let mut expired = signed_in_config();
        expired.expires_at = Some("2020-01-01T00:00:00Z".to_owned());
        let (mut app, mut cmd_rx, event_tx) = test_app_parts(&dir, expired);
        app.handle_api_event(ApiEvent::Connectivity {
            session_generation: 1,
            offline: true,
        });
        let ctx = egui::Context::default();
        // Live worker retrying transiently: reconnect spinner stays, no flow.
        let output = ctx.run_ui(egui::RawInput::default(), |ui| {
            crate::ui::shell::show(ui, &mut app);
        });
        output.drop_without_applying_deltas();
        assert!(app.session_reconnecting);
        assert_eq!(app.login, LoginUiState::Idle);
        assert!(cmd_rx.try_recv().is_err());

        // Worker event channel closes (e.g. runtime failed to start): the
        // spinner must end with the localized reconnect error, not hang.
        drop(event_tx);
        let output = ctx.run_ui(egui::RawInput::default(), |ui| {
            crate::ui::shell::show(ui, &mut app);
        });
        output.drop_without_applying_deltas();
        assert!(!app.session_reconnecting);
        assert_eq!(
            app.login,
            LoginUiState::Failed(i18n::strings(app.lang).login_reconnect_failed.to_owned())
        );
        assert!(cmd_rx.try_recv().is_err());

        // Spanish copy for the same transition.
        let dir2 = tempfile::tempdir().unwrap();
        let mut expired2 = signed_in_config();
        expired2.expires_at = Some("2020-01-01T00:00:00Z".to_owned());
        let (mut app2, _cmd_rx2, event_tx2) = test_app_parts(&dir2, expired2);
        app2.lang = Language::Es;
        drop(event_tx2);
        app2.drain_api_events();
        assert_eq!(
            app2.login,
            LoginUiState::Failed(
                i18n::strings(Language::Es)
                    .login_reconnect_failed
                    .to_owned()
            )
        );
    }

    #[test]
    fn session_expired_log_detail_redacts_known_credentials() {
        let cfg = Config {
            access_token: Some("access-log-secret".to_owned()),
            refresh_token: Some("refresh-log-secret".to_owned()),
            client_secret: Some("client-log-secret".to_owned()),
            ..Config::default()
        };
        let detail =
            format!("invalid_grant: echoed refresh-log-secret access-log-secret client-log-secret");
        let safe = App::redact_detail_for_log(&cfg, &detail);
        assert!(!safe.contains("refresh-log-secret"), "{safe}");
        assert!(!safe.contains("access-log-secret"), "{safe}");
        assert!(!safe.contains("client-log-secret"), "{safe}");
        assert!(safe.contains("invalid_grant"), "{safe}");
    }

    #[test]
    fn stream_failures_advance_then_stop_after_five() {
        let tracks: Vec<QueueTrack> = (1..=7)
            .map(|id| QueueTrack {
                id,
                title: format!("Track {id}"),
                ..QueueTrack::default()
            })
            .collect();
        // Even with repeat-queue enabled, failure handling never wraps/replays.
        let mut queue = Queue::new(false, crate::config::RepeatMode::Queue);
        assert_eq!(queue.play_now(&tracks, 0).map(|t| t.id), Some(1));
        let mut failures = 0u8;

        for expected_id in [2u64, 3, 4, 5] {
            match on_stream_failure(&mut queue, &mut failures) {
                NextAction::Play(track) => assert_eq!(track.id, expected_id),
                other => panic!("expected Play({expected_id}), got {other:?}"),
            }
        }
        assert_eq!(failures, 4);
        assert_eq!(failures, MAX_STREAM_FAILURES - 1);

        assert_eq!(
            on_stream_failure(&mut queue, &mut failures),
            NextAction::Stop
        );
        assert_eq!(failures, 5);
        // The cursor stayed on the fifth track: nothing replayed or wrapped.
        assert_eq!(queue.current().map(|t| t.id), Some(5));

        // Caller resets the counter after stopping; a fresh run starts counting
        // from zero again.
        failures = 0;
        assert_eq!(failures, 0);
    }

    // ---------------------------------------------------------------------
    // Playback controller tests (fake player channels, no real mpv/network)
    // ---------------------------------------------------------------------

    use crate::api::{Album, ArtistRef, DeliveredQuality, StreamCodec, StreamTier};

    fn sample_track(id: u64, duration: u32) -> Track {
        Track {
            id,
            title: format!("Song {id}"),
            duration,
            album: Some(Album {
                id: 77,
                title: "Record".to_owned(),
                ..Album::default()
            }),
            artists: vec![ArtistRef {
                id: None,
                name: "Band".to_owned(),
            }],
            ..Track::default()
        }
    }

    fn sample_stream(codec: StreamCodec) -> StreamInfo {
        StreamInfo {
            urls: vec![format!("http://127.0.0.1/stream-{codec:?}")],
            codec,
            tier: match codec {
                StreamCodec::Flac => StreamTier::Lossless,
                StreamCodec::Aac => StreamTier::High,
            },
            delivered: DeliveredQuality {
                bit_depth: Some(16),
                sample_rate: Some(44100),
            },
        }
    }

    fn expect_api_request(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<WorkerCmd>,
    ) -> (RequestId, ApiRequest) {
        // Lyrics requests are issued automatically on every track change and
        // are covered by dedicated lyrics tests; playback tests assert the
        // stream-resolution requests only.
        loop {
            match rx.try_recv() {
                Ok(WorkerCmd::Request { req, .. }) if matches!(req, ApiRequest::Lyrics { .. }) => {
                    continue;
                }
                Ok(WorkerCmd::Request { id, req }) => return (id, req),
                other => panic!("expected worker request, got {other:?}"),
            }
        }
    }

    /// Drains every queued worker request in order (including automatic
    /// `Lyrics` requests) for tests that inspect exact request sequences.
    fn drain_api_requests(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<WorkerCmd>,
    ) -> Vec<(RequestId, ApiRequest)> {
        let mut requests = Vec::new();
        while let Ok(cmd) = rx.try_recv() {
            if let WorkerCmd::Request { id, req } = cmd {
                requests.push((id, req));
            }
        }
        requests
    }

    fn lyrics_request_id(requests: &[(RequestId, ApiRequest)], track_id: u64) -> Option<RequestId> {
        requests.iter().find_map(|(id, req)| match req {
            ApiRequest::Lyrics {
                track_id: requested,
            } if *requested == track_id => Some(*id),
            _ => None,
        })
    }

    fn respond_lyrics(app: &mut App, id: RequestId, lyrics: Option<&str>, subtitles: Option<&str>) {
        app.handle_api_event(ApiEvent::Response {
            id,
            session_generation: 1,
            result: Ok(ApiPayload::Lyrics(crate::api::LyricsResponse {
                lyrics: lyrics.map(str::to_owned),
                subtitles: subtitles.map(str::to_owned),
            })),
        });
    }

    /// Asserts no non-lyrics worker request is queued, draining any automatic
    /// lyrics requests so leftover state from a track change never leaks.
    fn assert_no_playback_requests(rx: &mut tokio::sync::mpsc::UnboundedReceiver<WorkerCmd>) {
        while let Ok(cmd) = rx.try_recv() {
            match cmd {
                WorkerCmd::Request {
                    req: ApiRequest::Lyrics { .. },
                    ..
                } => continue,
                other => panic!("unexpected worker command: {other:?}"),
            }
        }
    }

    fn drain_player_cmds(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<PlayerCmd>,
    ) -> Vec<PlayerCmd> {
        let mut out = Vec::new();
        while let Ok(cmd) = rx.try_recv() {
            out.push(cmd);
        }
        out
    }

    fn respond_stream_app(app: &mut App, id: RequestId, stream: StreamInfo) {
        app.handle_api_event(ApiEvent::Response {
            id,
            session_generation: 1,
            result: Ok(ApiPayload::Stream(stream)),
        });
    }

    fn respond_stream(env: &mut TestEnv, id: RequestId, stream: StreamInfo) {
        respond_stream_app(&mut env.app, id, stream);
    }

    fn respond_error(env: &mut TestEnv, id: RequestId) {
        env.app.handle_api_event(ApiEvent::Response {
            id,
            session_generation: 1,
            result: Err(ApiError::Api {
                status: 500,
                message: "boom".to_owned(),
            }),
        });
    }

    #[test]
    fn play_now_resolves_stream_starts_and_prefetches_next() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_playback_env(&dir, signed_in_config());
        let tracks = [
            sample_track(1, 180),
            sample_track(2, 200),
            sample_track(3, 220),
        ];
        env.app.play_now(&tracks, 1, false);

        assert_eq!(env.app.queue.current().map(|t| t.id), Some(2));
        assert_eq!(env.app.playback.status, PlaybackStatus::Loading);
        assert_eq!(env.app.playback.track.as_ref().map(|t| t.id), Some(2));
        assert_eq!(env.app.playback.duration, 200.0);
        let (play_req, request) = expect_api_request(&mut env.api_cmds);
        assert!(matches!(
            request,
            ApiRequest::ResolveStream {
                track_id: 2,
                quality: crate::config::QualityPref::LosslessPreferred
            }
        ));
        assert_eq!(env.app.playback.play_request, Some((play_req, 2)));
        assert!(
            matches!(
                drain_player_cmds(&mut env.player_cmds).as_slice(),
                [PlayerCmd::Stop, PlayerCmd::ClearNext]
            ),
            "manual play_now must retire the previous mpv lifecycle"
        );

        let flac = sample_stream(StreamCodec::Flac);
        respond_stream(&mut env, play_req, flac.clone());
        assert_eq!(env.app.playback.quality, Some(flac.clone()));
        assert!(
            matches!(env.app.playback.current_source, Some(PlaySource::Stream(ref s)) if *s == flac)
        );
        assert_eq!(
            env.app.playback.status,
            PlaybackStatus::Loading,
            "waits for Started"
        );
        let cmds = drain_player_cmds(&mut env.player_cmds);
        assert!(
            matches!(
                cmds.as_slice(),
                [PlayerCmd::Play { track_id: 2, source: PlaySource::Stream(s), .. }] if *s == flac
            ),
            "{cmds:?}"
        );

        // Started -> Playing and prefetch next (track 3): ClearNext + resolve.
        env.app.handle_player_event(PlayerEvent::Started {
            token: env.app.playback.attempt,
        });
        assert_eq!(env.app.playback.status, PlaybackStatus::Playing);
        assert!(env.app.playback.position_at.is_some());
        let (prefetch_req, request) = expect_api_request(&mut env.api_cmds);
        assert!(matches!(
            request,
            ApiRequest::ResolveStream { track_id: 3, .. }
        ));
        assert_eq!(env.app.playback.prefetch_request, Some((prefetch_req, 3)));
        let cmds = drain_player_cmds(&mut env.player_cmds);
        assert!(
            matches!(cmds.as_slice(), [PlayerCmd::ClearNext]),
            "{cmds:?}"
        );

        // Prefetch response -> SetNext + cached prefetched stream.
        let next_stream = sample_stream(StreamCodec::Aac);
        respond_stream(&mut env, prefetch_req, next_stream.clone());
        assert_eq!(env.app.playback.prefetched, Some((3, next_stream.clone())));
        let cmds = drain_player_cmds(&mut env.player_cmds);
        assert!(
            matches!(
                cmds.as_slice(),
                [PlayerCmd::SetNext { track_id: 3, source: PlaySource::Stream(s), .. }] if *s == next_stream
            ),
            "{cmds:?}"
        );

        // TrackEnded with matching prefetch: adopt gaplessly, refresh prefetch.
        env.app.handle_player_event(PlayerEvent::TrackEnded);
        assert_eq!(env.app.queue.current().map(|t| t.id), Some(3));
        assert_eq!(env.app.playback.track.as_ref().map(|t| t.id), Some(3));
        assert_eq!(env.app.playback.quality, Some(next_stream.clone()));
        assert_eq!(env.app.playback.status, PlaybackStatus::Playing);
        assert_eq!(env.app.playback.prefetched, None);
        assert_eq!(env.app.playback.position_base, 0.0);
        // Track 3 is the last one: peek_next Stop -> ClearNext, no request.
        let cmds = drain_player_cmds(&mut env.player_cmds);
        assert!(
            matches!(cmds.as_slice(), [PlayerCmd::ClearNext]),
            "{cmds:?}"
        );
        assert_no_playback_requests(&mut env.api_cmds);
    }

    #[test]
    fn play_now_applies_requested_shuffle_before_selecting_start() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_playback_env(&dir, signed_in_config());
        let tracks: Vec<Track> = (1..=5).map(|id| sample_track(id, 180)).collect();
        env.app.play_now(&tracks, 2, true);
        assert!(env.app.queue.shuffle_enabled());
        assert!(env.app.config.prefs.shuffle);
        // Requested start stays first even with shuffle enabled.
        assert_eq!(env.app.queue.current().map(|t| t.id), Some(3));
        assert_eq!(env.app.queue.len(), 5);
        // Disabling shuffle again restores identity order around the current.
        env.app.toggle_shuffle_pref();
        assert!(!env.app.queue.shuffle_enabled());
        assert!(!env.app.config.prefs.shuffle);
        assert_eq!(env.app.queue.current().map(|t| t.id), Some(3));
    }

    #[test]
    fn restored_session_resumes_with_seek_after_started() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(
            dir.path().join("roaming").join(config::APP_DIR),
            dir.path().join("local").join(config::APP_DIR),
        );
        let mut queue = Queue::new(false, RepeatMode::Off);
        let queue_tracks: Vec<QueueTrack> = [sample_track(1, 200), sample_track(2, 210)]
            .iter()
            .map(QueueTrack::from)
            .collect();
        queue.play_now(&queue_tracks, 0);
        config::save_config(&paths, &signed_in_config()).unwrap();
        session::save_session(
            &paths,
            &SessionFile {
                queue: queue.snapshot(),
                position_secs: 42.0,
                owner_user_id: Some(1),
            },
        )
        .unwrap();

        let mut env = test_playback_env(&dir, signed_in_config());
        assert_eq!(env.app.playback.status, PlaybackStatus::Paused);
        assert_eq!(env.app.playback.track.as_ref().map(|t| t.id), Some(1));
        assert_eq!(env.app.playback.position_base, 42.0);
        assert_eq!(env.app.playback.resume_at, Some(42.0));
        assert_eq!(env.app.playback.duration, 200.0);
        assert_eq!(env.app.queue.current().map(|t| t.id), Some(1));

        env.app.toggle_play_pause();
        assert_eq!(env.app.playback.status, PlaybackStatus::Loading);
        assert_eq!(
            env.app.playback.resume_at,
            Some(42.0),
            "restored resume point survives start_track"
        );
        let (req, request) = expect_api_request(&mut env.api_cmds);
        assert!(matches!(
            request,
            ApiRequest::ResolveStream { track_id: 1, .. }
        ));
        respond_stream(&mut env, req, sample_stream(StreamCodec::Flac));
        let cmds = drain_player_cmds(&mut env.player_cmds);
        assert!(
            matches!(
                cmds.as_slice(),
                [
                    PlayerCmd::Stop,
                    PlayerCmd::ClearNext,
                    PlayerCmd::Play { track_id: 1, .. }
                ]
            ),
            "{cmds:?}"
        );

        env.app.handle_player_event(PlayerEvent::Started {
            token: env.app.playback.attempt,
        });
        assert_eq!(env.app.playback.status, PlaybackStatus::Playing);
        assert_eq!(env.app.playback.resume_at, None);
        assert_eq!(env.app.playback.position_base, 42.0);
        let cmds = drain_player_cmds(&mut env.player_cmds);
        assert!(
            matches!(cmds.first(), Some(PlayerCmd::Seek(v)) if (*v - 42.0).abs() < 1e-9),
            "expected resume Seek(42), got {cmds:?}"
        );
        // Started triggered the prefetch for track 2.
        let (_prefetch_req, request) = expect_api_request(&mut env.api_cmds);
        assert!(matches!(
            request,
            ApiRequest::ResolveStream { track_id: 2, .. }
        ));
    }

    #[test]
    fn stream_resolution_errors_skip_then_stop_after_five() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_playback_env(&dir, signed_in_config());
        let tracks: Vec<Track> = (1..=7).map(|id| sample_track(id, 180)).collect();
        env.app.play_now(&tracks, 0, false);
        assert!(
            matches!(
                drain_player_cmds(&mut env.player_cmds).as_slice(),
                [PlayerCmd::Stop, PlayerCmd::ClearNext]
            ),
            "initial play_now retires the lifecycle"
        );
        let s = i18n::strings(Language::En);

        let (mut req, request) = expect_api_request(&mut env.api_cmds);
        assert!(matches!(
            request,
            ApiRequest::ResolveStream { track_id: 1, .. }
        ));
        for failure in 1..=4u8 {
            respond_error(&mut env, req);
            assert_eq!(env.app.playback.consecutive_failures, failure);
            let expected_track = failure as u64 + 1;
            let (next_req, next_request) = expect_api_request(&mut env.api_cmds);
            assert!(matches!(
                next_request,
                ApiRequest::ResolveStream { track_id, .. } if track_id == expected_track
            ));
            assert_eq!(env.app.queue.current().map(|t| t.id), Some(expected_track));
            assert_eq!(env.app.playback.status, PlaybackStatus::Loading);
            assert_eq!(
                env.app.toasts.items.last().map(|toast| toast.text.as_str()),
                Some(s.stream_error)
            );
            req = next_req;
        }
        assert_eq!(env.app.playback.consecutive_failures, 4);

        // Fifth failure stops, resets the counter and never requests again.
        respond_error(&mut env, req);
        assert_eq!(env.app.playback.status, PlaybackStatus::Stopped);
        assert_eq!(env.app.playback.consecutive_failures, 0);
        assert_eq!(env.app.playback.play_request, None);
        assert_eq!(env.app.queue.current().map(|t| t.id), Some(5));
        assert_no_playback_requests(&mut env.api_cmds); // no request after stopping
        let cmds = drain_player_cmds(&mut env.player_cmds);
        assert!(
            matches!(cmds.as_slice(), [PlayerCmd::Stop, PlayerCmd::ClearNext]),
            "{cmds:?}"
        );
        // The cap kept the failed entry selected for a manual retry.
        assert_eq!(env.app.playback.track.as_ref().map(|t| t.id), Some(5));
    }

    #[test]
    fn track_ended_without_prefetch_resolves_next_and_stops_at_end() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_playback_env(&dir, signed_in_config());
        let tracks = [sample_track(1, 180), sample_track(2, 190)];
        env.app.play_now(&tracks, 0, false);
        let (req, _) = expect_api_request(&mut env.api_cmds);
        respond_stream(&mut env, req, sample_stream(StreamCodec::Flac));
        let _ = drain_player_cmds(&mut env.player_cmds);
        env.app.handle_player_event(PlayerEvent::Started {
            token: env.app.playback.attempt,
        });
        let (prefetch_req, request) = expect_api_request(&mut env.api_cmds);
        assert!(matches!(
            request,
            ApiRequest::ResolveStream { track_id: 2, .. }
        ));

        // Prefetch failure is non-fatal: prefetched stays None, playback continues.
        respond_error(&mut env, prefetch_req);
        assert_eq!(env.app.playback.prefetched, None);
        assert_eq!(env.app.playback.status, PlaybackStatus::Playing);
        let _ = drain_player_cmds(&mut env.player_cmds);

        // EOF without a prefetch: advance to track 2 and resolve explicitly.
        env.app.handle_player_event(PlayerEvent::TrackEnded);
        assert_eq!(env.app.queue.current().map(|t| t.id), Some(2));
        assert_eq!(env.app.playback.status, PlaybackStatus::Loading);
        let (req2, request) = expect_api_request(&mut env.api_cmds);
        assert!(matches!(
            request,
            ApiRequest::ResolveStream { track_id: 2, .. }
        ));
        assert_eq!(env.app.playback.play_request, Some((req2, 2)));
        respond_stream(&mut env, req2, sample_stream(StreamCodec::Flac));
        let _ = drain_player_cmds(&mut env.player_cmds);
        env.app.handle_player_event(PlayerEvent::Started {
            token: env.app.playback.attempt,
        });
        let _ = drain_player_cmds(&mut env.player_cmds);
        assert_no_playback_requests(&mut env.api_cmds);

        // EOF at the end of the queue: stop and clear the bar.
        env.app.handle_player_event(PlayerEvent::TrackEnded);
        assert_eq!(env.app.playback.status, PlaybackStatus::Stopped);
        assert_eq!(env.app.playback.track, None);
        assert_eq!(env.app.queue.current(), None);
        let cmds = drain_player_cmds(&mut env.player_cmds);
        assert!(
            matches!(cmds.as_slice(), [PlayerCmd::Stop, PlayerCmd::ClearNext]),
            "{cmds:?}"
        );
    }

    #[test]
    fn track_ended_replays_current_with_cached_source_under_repeat_track() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = signed_in_config();
        cfg.prefs.repeat = RepeatMode::Track;
        let mut env = test_playback_env(&dir, cfg);
        assert_eq!(env.app.queue.repeat_mode(), RepeatMode::Track);
        let tracks = [sample_track(1, 180), sample_track(2, 190)];
        env.app.play_now(&tracks, 0, false);
        let (req, _) = expect_api_request(&mut env.api_cmds);
        let stream = sample_stream(StreamCodec::Flac);
        respond_stream(&mut env, req, stream.clone());
        let _ = drain_player_cmds(&mut env.player_cmds);
        env.app.handle_player_event(PlayerEvent::Started {
            token: env.app.playback.attempt,
        });
        assert_no_playback_requests(&mut env.api_cmds); // repeat-track does not prefetch
        let cmds = drain_player_cmds(&mut env.player_cmds);
        assert!(
            matches!(cmds.as_slice(), [PlayerCmd::ClearNext]),
            "{cmds:?}"
        );

        env.app.handle_player_event(PlayerEvent::TrackEnded);
        assert_eq!(env.app.queue.current().map(|t| t.id), Some(1));
        assert_eq!(env.app.playback.status, PlaybackStatus::Loading);
        assert!(
            env.api_cmds.try_recv().is_err(),
            "replay reuses the cached source"
        );
        let cmds = drain_player_cmds(&mut env.player_cmds);
        assert!(
            matches!(
                cmds.as_slice(),
                [PlayerCmd::Play { track_id: 1, source: PlaySource::Stream(s), .. }] if *s == stream
            ),
            "{cmds:?}"
        );
        env.app.handle_player_event(PlayerEvent::Started {
            token: env.app.playback.attempt,
        });
        assert_eq!(env.app.playback.status, PlaybackStatus::Playing);
    }

    #[test]
    fn play_next_and_enqueue_refresh_prefetch_replacing_queued_next() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_playback_env(&dir, signed_in_config());
        let tracks = [
            sample_track(1, 180),
            sample_track(2, 190),
            sample_track(3, 200),
        ];
        env.app.play_now(&tracks, 0, false);
        let (req, _) = expect_api_request(&mut env.api_cmds);
        respond_stream(&mut env, req, sample_stream(StreamCodec::Flac));
        let _ = drain_player_cmds(&mut env.player_cmds);
        env.app.handle_player_event(PlayerEvent::Started {
            token: env.app.playback.attempt,
        });
        let _ = drain_player_cmds(&mut env.player_cmds); // ClearNext
        let (prefetch_req, request) = expect_api_request(&mut env.api_cmds);
        assert!(matches!(
            request,
            ApiRequest::ResolveStream { track_id: 2, .. }
        ));
        let stream2 = sample_stream(StreamCodec::Aac);
        respond_stream(&mut env, prefetch_req, stream2.clone());
        let _ = drain_player_cmds(&mut env.player_cmds); // SetNext 2
        assert_eq!(env.app.playback.prefetched, Some((2, stream2)));

        // "Play next" inserts right after the current entry, replacing the
        // queued next: ClearNext + resolve the new next track.
        let new_track = sample_track(9, 100);
        env.app.play_next_track(&new_track);
        assert!(matches!(env.app.queue.peek_next(true), PeekNext::Track(t) if t.id == 9));
        assert_eq!(env.app.playback.prefetched, None);
        let cmds = drain_player_cmds(&mut env.player_cmds);
        assert!(
            matches!(cmds.as_slice(), [PlayerCmd::ClearNext]),
            "{cmds:?}"
        );
        let (req9, request) = expect_api_request(&mut env.api_cmds);
        assert!(matches!(
            request,
            ApiRequest::ResolveStream { track_id: 9, .. }
        ));
        assert_eq!(env.app.playback.prefetch_request, Some((req9, 9)));
        let stream9 = sample_stream(StreamCodec::Flac);
        respond_stream(&mut env, req9, stream9.clone());
        assert_eq!(env.app.playback.prefetched, Some((9, stream9)));
        let cmds = drain_player_cmds(&mut env.player_cmds);
        assert!(matches!(
            cmds.as_slice(),
            [PlayerCmd::SetNext { track_id: 9, .. }]
        ));

        // Enqueueing appends after the upcoming entries; next is unchanged, so
        // the prefetch is a no-op (no command, no request).
        env.app.enqueue_tracks(&[sample_track(10, 90)]);
        assert_eq!(env.app.queue.len(), 5);
        assert!(env.api_cmds.try_recv().is_err());
        assert!(drain_player_cmds(&mut env.player_cmds).is_empty());
    }

    #[test]
    fn pause_seek_volume_and_panel_prefs_are_wired() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_playback_env(&dir, signed_in_config());
        let tracks = [
            sample_track(1, 180),
            sample_track(2, 190),
            sample_track(3, 200),
        ];
        env.app.play_now(&tracks, 0, false);
        let (req, _) = expect_api_request(&mut env.api_cmds);
        respond_stream(&mut env, req, sample_stream(StreamCodec::Flac));
        let _ = drain_player_cmds(&mut env.player_cmds);
        env.app.handle_player_event(PlayerEvent::Started {
            token: env.app.playback.attempt,
        });
        let _ = drain_player_cmds(&mut env.player_cmds);

        // Pause toggle -> worker command; Paused events drive the status.
        env.app.toggle_play_pause();
        let cmds = drain_player_cmds(&mut env.player_cmds);
        assert!(matches!(cmds.as_slice(), [PlayerCmd::TogglePause]));
        env.app.handle_player_event(PlayerEvent::Paused(true));
        assert_eq!(env.app.playback.status, PlaybackStatus::Paused);
        env.app.handle_player_event(PlayerEvent::Paused(false));
        assert_eq!(env.app.playback.status, PlaybackStatus::Playing);

        // Seek clamps and sends Seek; updates base/at.
        env.app.seek_to(999.0);
        assert_eq!(env.app.playback.position_base, 180.0);
        let cmds = drain_player_cmds(&mut env.player_cmds);
        assert!(
            matches!(cmds.as_slice(), [PlayerCmd::Seek(v)] if (*v - 180.0).abs() < 1e-9),
            "{cmds:?}"
        );
        env.app.seek_to(-10.0);
        assert_eq!(env.app.playback.position_base, 0.0);
        let _ = drain_player_cmds(&mut env.player_cmds);

        // Volume + mute toggle.
        env.app.set_volume(35);
        assert_eq!(env.app.playback.volume, 35);
        assert_eq!(env.app.config.prefs.volume, 35);
        let cmds = drain_player_cmds(&mut env.player_cmds);
        assert!(matches!(cmds.as_slice(), [PlayerCmd::SetVolume(35)]));
        env.app.toggle_mute();
        assert_eq!(env.app.playback.volume, 0);
        env.app.toggle_mute();
        assert_eq!(env.app.playback.volume, 35);
        let cmds = drain_player_cmds(&mut env.player_cmds);
        assert!(matches!(
            cmds.as_slice(),
            [PlayerCmd::SetVolume(0), PlayerCmd::SetVolume(35)]
        ));
        env.app.handle_player_event(PlayerEvent::Volume(55));
        assert_eq!(env.app.playback.volume, 55);
        assert_eq!(env.app.config.prefs.volume, 55);

        // Shuffle toggle updates queue + prefs.
        let before = env.app.queue.shuffle_enabled();
        env.app.toggle_shuffle_pref();
        assert_eq!(env.app.queue.shuffle_enabled(), !before);
        assert_eq!(env.app.config.prefs.shuffle, !before);
        // Repeat cycles Off -> Queue -> Track -> Off and persists prefs.
        assert_eq!(env.app.queue.repeat_mode(), RepeatMode::Off);
        env.app.cycle_repeat_pref();
        assert_eq!(env.app.queue.repeat_mode(), RepeatMode::Queue);
        assert_eq!(env.app.config.prefs.repeat, RepeatMode::Queue);
        env.app.cycle_repeat_pref();
        assert_eq!(env.app.queue.repeat_mode(), RepeatMode::Track);
        assert_eq!(env.app.config.prefs.repeat, RepeatMode::Track);
        env.app.cycle_repeat_pref();
        assert_eq!(env.app.queue.repeat_mode(), RepeatMode::Off);
        assert_eq!(env.app.config.prefs.repeat, RepeatMode::Off);

        // Queue/lyrics panel buttons toggle prefs.
        assert!(!env.app.config.prefs.queue_panel_open);
        env.app.toggle_queue_panel();
        assert!(env.app.config.prefs.queue_panel_open);
        assert_eq!(env.app.config.prefs.right_panel_tab, RightPanelTab::Queue);
        env.app.toggle_lyrics_panel();
        assert!(env.app.config.prefs.queue_panel_open);
        assert_eq!(env.app.config.prefs.right_panel_tab, RightPanelTab::Lyrics);
        env.app.toggle_lyrics_panel();
        assert!(!env.app.config.prefs.queue_panel_open);
    }

    #[test]
    fn next_and_previous_manual_map_queue_actions() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_playback_env(&dir, signed_in_config());
        let tracks = [
            sample_track(1, 180),
            sample_track(2, 190),
            sample_track(3, 200),
        ];
        env.app.play_now(&tracks, 1, false);
        let (_req, _) = expect_api_request(&mut env.api_cmds);

        env.app.next_manual();
        assert_eq!(env.app.queue.current().map(|t| t.id), Some(3));
        let (_req3, request) = expect_api_request(&mut env.api_cmds);
        assert!(matches!(
            request,
            ApiRequest::ResolveStream { track_id: 3, .. }
        ));
        assert_eq!(env.app.playback.track.as_ref().map(|t| t.id), Some(3));

        // Previous while near the start goes back one entry.
        env.app.previous_manual();
        assert_eq!(env.app.queue.current().map(|t| t.id), Some(2));
        let (_req2, request) = expect_api_request(&mut env.api_cmds);
        assert!(matches!(
            request,
            ApiRequest::ResolveStream { track_id: 2, .. }
        ));
        assert_eq!(env.app.playback.track.as_ref().map(|t| t.id), Some(2));
    }

    #[test]
    fn stale_and_gated_responses_do_not_start_playback() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_playback_env(&dir, signed_in_config());
        let tracks = [sample_track(1, 180), sample_track(2, 190)];
        env.app.play_now(&tracks, 0, false);
        let (req1, _) = expect_api_request(&mut env.api_cmds);

        // Manual next supersedes the in-flight resolve of track 1 and retires
        // the previous mpv lifecycle.
        let _ = drain_player_cmds(&mut env.player_cmds);
        env.app.next_manual();
        assert!(
            matches!(
                drain_player_cmds(&mut env.player_cmds).as_slice(),
                [PlayerCmd::Stop, PlayerCmd::ClearNext]
            ),
            "manual next must retire the previous lifecycle"
        );
        let (req2, request) = expect_api_request(&mut env.api_cmds);
        assert!(matches!(
            request,
            ApiRequest::ResolveStream { track_id: 2, .. }
        ));
        assert_eq!(env.app.playback.play_request, Some((req2, 2)));

        // Late response for req1 is ignored: no Play, marker untouched.
        env.app.handle_api_event(ApiEvent::Response {
            id: req1,
            session_generation: 1,
            result: Ok(ApiPayload::Stream(sample_stream(StreamCodec::Flac))),
        });
        assert_eq!(env.app.playback.status, PlaybackStatus::Loading);
        assert_eq!(env.app.playback.play_request, Some((req2, 2)));
        assert!(drain_player_cmds(&mut env.player_cmds).is_empty());

        // Response for req2 from a discarded generation is ignored and
        // releases the Loading state instead of hanging forever.
        env.app.handle_api_event(ApiEvent::Response {
            id: req2,
            session_generation: 0,
            result: Ok(ApiPayload::Stream(sample_stream(StreamCodec::Flac))),
        });
        assert_eq!(env.app.playback.play_request, None);
        assert_eq!(env.app.playback.status, PlaybackStatus::Stopped);
        assert!(drain_player_cmds(&mut env.player_cmds).is_empty());
    }

    #[test]
    fn player_error_unavailable_and_next_failed_events() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_playback_env(&dir, signed_in_config());
        let s = i18n::strings(Language::En);
        let tracks = [
            sample_track(1, 180),
            sample_track(2, 190),
            sample_track(3, 200),
        ];
        env.app.play_now(&tracks, 0, false);
        let (req, _) = expect_api_request(&mut env.api_cmds);
        respond_stream(&mut env, req, sample_stream(StreamCodec::Flac));
        let _ = drain_player_cmds(&mut env.player_cmds);
        env.app.handle_player_event(PlayerEvent::Started {
            token: env.app.playback.attempt,
        });
        let (prefetch_req, _) = expect_api_request(&mut env.api_cmds);
        respond_stream(&mut env, prefetch_req, sample_stream(StreamCodec::Aac));
        let _ = drain_player_cmds(&mut env.player_cmds);
        assert!(env.app.playback.prefetched.is_some());

        // NextFailed discards the stale prefetch without stopping playback.
        env.app
            .handle_player_event(PlayerEvent::NextFailed("append rejected".to_owned()));
        assert_eq!(env.app.playback.prefetched, None);
        assert_eq!(env.app.playback.status, PlaybackStatus::Playing);

        // Error -> Error status + localized toast.
        env.app
            .handle_player_event(PlayerEvent::Error("decode failed".to_owned()));
        assert_eq!(
            env.app.playback.status,
            PlaybackStatus::Error("decode failed".to_owned())
        );
        assert_eq!(
            env.app.toasts.items.last().map(|toast| toast.text.as_str()),
            Some(s.playback_error)
        );

        // Unavailable -> Error status + mpv guidance toast.
        env.app
            .handle_player_event(PlayerEvent::Unavailable("mpv missing".to_owned()));
        assert_eq!(
            env.app.playback.status,
            PlaybackStatus::Error("mpv missing".to_owned())
        );
        let toast = &env.app.toasts.items.last().unwrap().text;
        assert!(
            toast.contains(s.mpv_missing_title) && toast.contains(s.mpv_missing_body),
            "{toast}"
        );
    }

    #[test]
    fn save_session_now_persists_queue_and_live_position() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_playback_env(&dir, signed_in_config());
        let tracks = [sample_track(1, 180), sample_track(2, 190)];
        env.app.play_now(&tracks, 1, false);
        let (req, _) = expect_api_request(&mut env.api_cmds);
        respond_stream(&mut env, req, sample_stream(StreamCodec::Flac));
        let _ = drain_player_cmds(&mut env.player_cmds);
        env.app.handle_player_event(PlayerEvent::Started {
            token: env.app.playback.attempt,
        });
        env.app.handle_player_event(PlayerEvent::Position(12.0));
        assert!(env.app.session_dirty);
        config::save_config(&env.app.paths, &env.app.config).unwrap();

        env.app.save_session_now();
        assert!(!env.app.session_dirty);
        let saved = session::load_session(&env.app.paths);
        assert_eq!(saved.queue.tracks.len(), 2);
        assert_eq!(saved.queue.cursor, Some(1));
        assert_eq!(saved.owner_user_id, Some(1));
        assert!(
            (saved.position_secs - 12.0).abs() < 1.0,
            "unexpected saved position {}",
            saved.position_secs
        );
    }

    // ---------------------------------------------------------------------
    // CodeRabbit PR #7 fix round 1 tests
    // ---------------------------------------------------------------------

    /// Starts `tracks[start]` playing through the full resolve + Started flow
    /// and leaves the test environment drained (no pending prefetch consumed).
    fn start_playing(env: &mut TestEnv, tracks: &[Track], start: usize) -> StreamInfo {
        env.app.play_now(tracks, start, false);
        let _ = drain_player_cmds(&mut env.player_cmds); // Stop + ClearNext retirement
        let (req, request) = expect_api_request(&mut env.api_cmds);
        assert!(matches!(
            request,
            ApiRequest::ResolveStream { track_id, .. } if track_id == tracks[start].id
        ));
        let stream = sample_stream(StreamCodec::Flac);
        respond_stream(env, req, stream.clone());
        let cmds = drain_player_cmds(&mut env.player_cmds);
        assert!(
            matches!(cmds.as_slice(), [PlayerCmd::Play { track_id, .. }] if *track_id == tracks[start].id),
            "{cmds:?}"
        );
        env.app.handle_player_event(PlayerEvent::Started {
            token: env.app.playback.attempt,
        });
        stream
    }

    #[test]
    fn next_near_eof_retires_old_lifecycle_and_plays_new_track() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_playback_env(&dir, signed_in_config());
        let tracks = [sample_track(1, 180), sample_track(2, 190)];
        start_playing(&mut env, &tracks, 0);
        // Started triggered the prefetch for B: let it fail so the field is clear.
        let (prefetch_req, request) = expect_api_request(&mut env.api_cmds);
        assert!(matches!(
            request,
            ApiRequest::ResolveStream { track_id: 2, .. }
        ));
        respond_error(&mut env, prefetch_req);
        let _ = drain_player_cmds(&mut env.player_cmds); // ClearNext from Started
        assert_eq!(env.app.playback.status, PlaybackStatus::Playing);

        // Press Next near EOF: B becomes current, A's mpv lifecycle is retired
        // immediately (Stop + ClearNext) and no new Play is sent until resolved.
        env.app.next_manual();
        assert_eq!(env.app.queue.current().map(|t| t.id), Some(2));
        assert_eq!(env.app.playback.status, PlaybackStatus::Loading);
        assert_eq!(env.app.playback.track.as_ref().map(|t| t.id), Some(2));
        assert!(env.app.playback.current_source.is_none());
        assert_eq!(env.app.playback.prefetched, None);
        let cmds = drain_player_cmds(&mut env.player_cmds);
        assert!(
            matches!(cmds.as_slice(), [PlayerCmd::Stop, PlayerCmd::ClearNext]),
            "manual replacement must retire the old lifecycle: {cmds:?}"
        );
        let (req_b, request) = expect_api_request(&mut env.api_cmds);
        assert!(matches!(
            request,
            ApiRequest::ResolveStream { track_id: 2, .. }
        ));

        // Stale lifecycle events from A arrive while B is still resolving:
        // none may skip, stop or corrupt B.
        env.app.handle_player_event(PlayerEvent::TrackEnded);
        env.app.handle_player_event(PlayerEvent::Started {
            token: env.app.playback.attempt,
        });
        env.app.handle_player_event(PlayerEvent::Position(170.0));
        env.app.handle_player_event(PlayerEvent::Duration(999.0));
        env.app.handle_player_event(PlayerEvent::Paused(true));
        assert_eq!(env.app.queue.current().map(|t| t.id), Some(2));
        assert_eq!(
            env.app.playback.status,
            PlaybackStatus::Loading,
            "stale events from A must be ignored until B starts"
        );
        assert_eq!(env.app.playback.track.as_ref().map(|t| t.id), Some(2));
        assert_eq!(env.app.playback.position_base, 0.0);
        assert_eq!(env.app.playback.duration, 190.0);
        assert!(drain_player_cmds(&mut env.player_cmds).is_empty());
        assert_no_playback_requests(&mut env.api_cmds);

        // B resolves and plays normally.
        let stream_b = sample_stream(StreamCodec::Aac);
        respond_stream(&mut env, req_b, stream_b.clone());
        let cmds = drain_player_cmds(&mut env.player_cmds);
        assert!(
            matches!(
                cmds.as_slice(),
                [PlayerCmd::Play { track_id: 2, source: PlaySource::Stream(s), .. }] if *s == stream_b
            ),
            "{cmds:?}"
        );
        env.app.handle_player_event(PlayerEvent::Started {
            token: env.app.playback.attempt,
        });
        assert_eq!(env.app.playback.status, PlaybackStatus::Playing);
        assert_eq!(env.app.playback.track.as_ref().map(|t| t.id), Some(2));
        assert_eq!(env.app.queue.current().map(|t| t.id), Some(2));

        // Natural EOF at the end of the queue still stops cleanly.
        env.app.handle_player_event(PlayerEvent::TrackEnded);
        assert_eq!(env.app.playback.status, PlaybackStatus::Stopped);
        assert_eq!(env.app.queue.current(), None);
        let cmds = drain_player_cmds(&mut env.player_cmds);
        assert!(
            cmds.iter().any(|cmd| matches!(cmd, PlayerCmd::Stop)),
            "{cmds:?}"
        );
    }

    #[test]
    fn error_then_started_retry_of_same_attempt_restores_playing() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_playback_env(&dir, signed_in_config());
        let tracks = [sample_track(1, 180), sample_track(2, 190)];
        env.app.play_now(&tracks, 0, false);
        let _ = drain_player_cmds(&mut env.player_cmds);
        let (req, _) = expect_api_request(&mut env.api_cmds);
        respond_stream(&mut env, req, sample_stream(StreamCodec::Flac));
        let _ = drain_player_cmds(&mut env.player_cmds); // Play

        // mpv/pipe error after Play was dispatched, before Started.
        env.app
            .handle_player_event(PlayerEvent::Error("pipe restarted".to_owned()));
        assert_eq!(
            env.app.playback.status,
            PlaybackStatus::Error("pipe restarted".to_owned())
        );

        // The worker relaunches mpv and retries the same Play successfully.
        let _ = drain_player_cmds(&mut env.player_cmds);
        env.app.handle_player_event(PlayerEvent::Started {
            token: env.app.playback.attempt,
        });
        assert_eq!(
            env.app.playback.status,
            PlaybackStatus::Playing,
            "Started from the retried current attempt must recover from Error"
        );
        assert!(env.app.playback.position_at.is_some());
        assert_eq!(env.app.playback.consecutive_failures, 0);
        // Started refreshes the prefetch for the next track.
        let (prefetch_req, request) = expect_api_request(&mut env.api_cmds);
        assert!(matches!(
            request,
            ApiRequest::ResolveStream { track_id: 2, .. }
        ));
        let _ = prefetch_req;
        let cmds = drain_player_cmds(&mut env.player_cmds);
        assert!(
            matches!(cmds.as_slice(), [PlayerCmd::ClearNext]),
            "{cmds:?}"
        );
    }

    #[test]
    fn failure_cap_on_exhausted_queue_clears_now_playing() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_playback_env(&dir, signed_in_config());
        let tracks = [sample_track(1, 180)];
        env.app.play_now(&tracks, 0, false);
        let _ = drain_player_cmds(&mut env.player_cmds);
        let (req, _) = expect_api_request(&mut env.api_cmds);

        // Failure on the only track exhausts the queue (cursor cleared) → the
        // normal stop cleanup must clear the now-playing state entirely.
        respond_error(&mut env, req);
        assert_eq!(env.app.playback.status, PlaybackStatus::Stopped);
        assert_eq!(env.app.queue.current(), None);
        assert_eq!(
            env.app.playback.track, None,
            "exhausted queue stop must clear the displayed track"
        );
        assert_eq!(env.app.playback.quality, None);
        assert!(env.app.playback.current_source.is_none());
        assert_eq!(env.app.playback.consecutive_failures, 0);
        let cmds = drain_player_cmds(&mut env.player_cmds);
        assert!(
            cmds.iter().any(|cmd| matches!(cmd, PlayerCmd::Stop)),
            "{cmds:?}"
        );

        // The Play control is a no-op on the empty/stopped bar.
        env.app.toggle_play_pause();
        assert_no_playback_requests(&mut env.api_cmds);
        assert!(drain_player_cmds(&mut env.player_cmds).is_empty());
        assert_eq!(env.app.playback.status, PlaybackStatus::Stopped);
    }

    #[test]
    fn next_failed_after_gapless_adoption_resolves_current_explicitly() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_playback_env(&dir, signed_in_config());
        let tracks = [
            sample_track(1, 180),
            sample_track(2, 190),
            sample_track(3, 200),
        ];
        start_playing(&mut env, &tracks, 0);
        let _ = drain_player_cmds(&mut env.player_cmds); // ClearNext from Started
        let (prefetch_req, _) = expect_api_request(&mut env.api_cmds);
        let stream_b = sample_stream(StreamCodec::Aac);
        respond_stream(&mut env, prefetch_req, stream_b.clone());
        let _ = drain_player_cmds(&mut env.player_cmds); // SetNext B
        assert_eq!(env.app.playback.prefetched, Some((2, stream_b.clone())));

        // EOF: mpv moves gaplessly to B; App adopts it (awaiting Started).
        env.app.handle_player_event(PlayerEvent::TrackEnded);
        assert_eq!(env.app.queue.current().map(|t| t.id), Some(2));
        assert_eq!(env.app.playback.track.as_ref().map(|t| t.id), Some(2));
        assert_eq!(env.app.playback.status, PlaybackStatus::Playing);
        let _ = drain_player_cmds(&mut env.player_cmds); // ClearNext from update_prefetch
        // update_prefetch already asked for C; keep it to prove the stale
        // prefetch response is ignored once B is retried explicitly.
        let (req_c, request) = expect_api_request(&mut env.api_cmds);
        assert!(matches!(
            request,
            ApiRequest::ResolveStream { track_id: 3, .. }
        ));

        // mpv rejects B's pending append before Started arrives.
        env.app
            .handle_player_event(PlayerEvent::NextFailed("append rejected".to_owned()));
        assert_eq!(
            env.app.playback.status,
            PlaybackStatus::Loading,
            "adopted-but-rejected B must be re-resolved explicitly"
        );
        assert_eq!(env.app.queue.current().map(|t| t.id), Some(2));
        assert_eq!(env.app.playback.track.as_ref().map(|t| t.id), Some(2));
        let cmds = drain_player_cmds(&mut env.player_cmds);
        assert!(
            matches!(cmds.as_slice(), [PlayerCmd::Stop, PlayerCmd::ClearNext]),
            "{cmds:?}"
        );
        let (req_b, request) = expect_api_request(&mut env.api_cmds);
        assert!(matches!(
            request,
            ApiRequest::ResolveStream { track_id: 2, .. }
        ));

        // Stale prefetch response for C is ignored (no SetNext).
        respond_stream(&mut env, req_c, sample_stream(StreamCodec::Flac));
        assert_eq!(env.app.playback.prefetched, None);
        assert!(drain_player_cmds(&mut env.player_cmds).is_empty());

        // Explicit B resolves and plays.
        respond_stream(&mut env, req_b, stream_b.clone());
        let cmds = drain_player_cmds(&mut env.player_cmds);
        assert!(
            matches!(
                cmds.as_slice(),
                [PlayerCmd::Play { track_id: 2, source: PlaySource::Stream(s), .. }] if *s == stream_b
            ),
            "{cmds:?}"
        );
        env.app.handle_player_event(PlayerEvent::Started {
            token: env.app.playback.attempt,
        });
        assert_eq!(env.app.playback.status, PlaybackStatus::Playing);
        assert_eq!(env.app.playback.track.as_ref().map(|t| t.id), Some(2));
    }

    #[test]
    fn session_expired_withdraws_playback_and_cached_source() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_playback_env(&dir, signed_in_config());
        let tracks = [sample_track(1, 180), sample_track(2, 190)];
        start_playing(&mut env, &tracks, 0);
        let _ = drain_player_cmds(&mut env.player_cmds); // ClearNext from Started
        let (prefetch_req, _) = expect_api_request(&mut env.api_cmds);
        respond_stream(&mut env, prefetch_req, sample_stream(StreamCodec::Aac));
        let _ = drain_player_cmds(&mut env.player_cmds); // SetNext B
        assert!(env.app.playback.prefetched.is_some());

        env.app.handle_api_event(ApiEvent::SessionExpired {
            session_generation: 1,
            detail: "invalid_grant".to_owned(),
        });

        let cmds = drain_player_cmds(&mut env.player_cmds);
        assert!(
            matches!(cmds.as_slice(), [PlayerCmd::Stop, PlayerCmd::ClearNext]),
            "session expiry must stop mpv and drop any queued next: {cmds:?}"
        );
        assert_eq!(env.app.playback.status, PlaybackStatus::Stopped);
        assert_eq!(env.app.playback.track, None);
        assert_eq!(env.app.playback.quality, None);
        assert!(env.app.playback.current_source.is_none());
        assert_eq!(env.app.playback.prefetched, None);
        assert_eq!(env.app.playback.position_base, 0.0);
        assert_eq!(env.app.playback.duration, 0.0);
        assert_eq!(env.app.playback.play_request, None);
        assert_eq!(env.app.playback.prefetch_request, None);
        assert!(env.app.queue.is_empty());
        assert_eq!(env.app.queue.current(), None);

        // No cached source replay: Play/Next do nothing and send no commands.
        env.app.toggle_play_pause();
        env.app.next_manual();
        assert!(env.api_cmds.try_recv().is_err());
        let cmds = drain_player_cmds(&mut env.player_cmds);
        assert!(
            cmds.iter()
                .all(|cmd| matches!(cmd, PlayerCmd::Stop | PlayerCmd::ClearNext)),
            "no Play may be sent after session withdrawal: {cmds:?}"
        );
        assert_eq!(env.app.playback.track, None);
    }

    #[test]
    fn sign_out_withdraws_playback_and_preserves_disk_session_until_next_login() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_playback_env(&dir, signed_in_config());
        let tracks = [sample_track(1, 180), sample_track(2, 190)];
        start_playing(&mut env, &tracks, 0);
        let _ = drain_player_cmds(&mut env.player_cmds);
        let (prefetch_req, _) = expect_api_request(&mut env.api_cmds);
        respond_stream(&mut env, prefetch_req, sample_stream(StreamCodec::Aac));
        let _ = drain_player_cmds(&mut env.player_cmds);
        env.app.handle_player_event(PlayerEvent::Position(15.0));
        config::save_config(&env.app.paths, &env.app.config).unwrap();
        env.app.save_session_now();
        let saved_before = session::load_session(&env.app.paths);
        assert_eq!(saved_before.queue.tracks.len(), 2);

        env.app.sign_out();
        let cmds = drain_player_cmds(&mut env.player_cmds);
        assert!(
            matches!(cmds.as_slice(), [PlayerCmd::Stop, PlayerCmd::ClearNext]),
            "{cmds:?}"
        );
        assert_eq!(env.app.playback.status, PlaybackStatus::Stopped);
        assert_eq!(env.app.playback.track, None);
        assert!(env.app.playback.current_source.is_none());
        assert_eq!(env.app.playback.prefetched, None);
        assert!(env.app.queue.is_empty());
        assert!(!env.app.session_dirty);

        // Signed out: saving must never overwrite the previous listener's file.
        env.app.save_session_now();
        let after = session::load_session(&env.app.paths);
        assert_eq!(after.queue.tracks.len(), 2);
        assert_eq!(after.queue.cursor, saved_before.queue.cursor);
    }

    fn test_paths(dir: &tempfile::TempDir) -> Paths {
        Paths::at(
            dir.path().join("roaming").join(config::APP_DIR),
            dir.path().join("local").join(config::APP_DIR),
        )
    }

    fn write_config_for_owner(paths: &Paths, owner: u64) {
        let cfg = Config {
            access_token: Some("disk-access".to_owned()),
            refresh_token: Some("disk-refresh".to_owned()),
            expires_at: Some("2030-01-01T00:00:00Z".to_owned()),
            user_id: Some(owner),
            ..Config::default()
        };
        config::save_config(paths, &cfg).unwrap();
    }

    fn write_owner_session(paths: &Paths, owner: Option<u64>, position: f64) -> SessionFile {
        let mut queue = Queue::new(false, RepeatMode::Off);
        let qtracks: Vec<QueueTrack> = [sample_track(1, 200), sample_track(2, 210)]
            .iter()
            .map(QueueTrack::from)
            .collect();
        queue.play_now(&qtracks, 0);
        if let Some(owner) = owner {
            write_config_for_owner(paths, owner);
        }
        let session = SessionFile {
            queue: queue.snapshot(),
            position_secs: position,
            owner_user_id: owner,
        };
        session::save_session(paths, &session).unwrap();
        session
    }

    #[test]
    fn session_restore_requires_matching_owner_and_signed_in_user() {
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(&dir);
        write_owner_session(&paths, Some(1), 20.0);

        // Matching signed-in user restores queue + paused position.
        let env_same = test_playback_env(&dir, signed_in_config());
        assert_eq!(env_same.app.queue.len(), 2);
        assert_eq!(env_same.app.playback.track.as_ref().map(|t| t.id), Some(1));
        assert_eq!(env_same.app.playback.status, PlaybackStatus::Paused);
        assert_eq!(env_same.app.playback.position_base, 20.0);
        drop(env_same);

        // Different signed-in user: empty bar, and prefs-only changes or an
        // explicit save never overwrite the owner's snapshot.
        let mut cfg_other = signed_in_config();
        cfg_other.user_id = Some(2);
        let mut env_other = test_playback_env(&dir, cfg_other);
        assert!(env_other.app.queue.is_empty());
        assert_eq!(env_other.app.playback.track, None);
        assert_eq!(env_other.app.playback.status, PlaybackStatus::Stopped);
        env_other.app.set_volume(33);
        env_other.app.save_session_now();
        let after = session::load_session(&paths);
        assert_eq!(after.owner_user_id, Some(1));
        assert_eq!(after.queue.tracks.len(), 2);
        assert_eq!(after.position_secs, 20.0);
        drop(env_other);

        // Signed-out profile (even with a stale user_id) never restores or saves.
        let cfg_signed_out = Config {
            user_id: Some(1),
            ..Config::default()
        };
        let mut env_out = test_playback_env(&dir, cfg_signed_out);
        assert!(env_out.app.queue.is_empty());
        assert_eq!(env_out.app.playback.track, None);
        env_out.app.save_session_now();
        let after = session::load_session(&paths);
        assert_eq!(after.owner_user_id, Some(1));
        assert_eq!(after.queue.tracks.len(), 2);
        drop(env_out);

        // Legacy ownerless snapshot is not restored (safe default).
        write_owner_session(&paths, None, 5.0);
        let env_legacy = test_playback_env(&dir, signed_in_config());
        assert!(env_legacy.app.queue.is_empty());
        assert_eq!(env_legacy.app.playback.track, None);
        assert_eq!(env_legacy.app.playback.status, PlaybackStatus::Stopped);
    }

    #[test]
    fn fresh_login_adopts_only_matching_owner_session() {
        // Matching owner: login_token_update logs in user 4242.
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(&dir);
        write_owner_session(&paths, Some(4242), 18.0);
        let mut env = test_playback_env(&dir, Config::default());
        assert!(env.app.queue.is_empty());
        env.app.login_attempt = Some(1);
        env.app.handle_api_event(ApiEvent::TokensUpdated {
            session_generation: 1,
            login_attempt: Some(1),
            update: login_token_update("fresh-access", "fresh-refresh"),
        });
        env.app.handle_api_event(ApiEvent::LoginFinished {
            attempt_id: 1,
            result: Ok(()),
        });
        wait_for_login_result(&mut env.app);
        assert!(env.app.signed_in());
        assert_eq!(env.app.config.user_id, Some(4242));
        assert_eq!(env.app.queue.len(), 2, "matching owner session is adopted");
        assert_eq!(env.app.playback.track.as_ref().map(|t| t.id), Some(1));
        assert_eq!(env.app.playback.status, PlaybackStatus::Paused);
        assert_eq!(env.app.playback.position_base, 18.0);
        assert!(!env.app.session_dirty);

        // Different owner: fresh login starts clean.
        let dir2 = tempfile::tempdir().unwrap();
        let paths2 = test_paths(&dir2);
        write_owner_session(&paths2, Some(7), 18.0);
        let mut env2 = test_playback_env(&dir2, Config::default());
        env2.app.login_attempt = Some(1);
        env2.app.handle_api_event(ApiEvent::TokensUpdated {
            session_generation: 1,
            login_attempt: Some(1),
            update: login_token_update("fresh-access", "fresh-refresh"),
        });
        env2.app.handle_api_event(ApiEvent::LoginFinished {
            attempt_id: 1,
            result: Ok(()),
        });
        wait_for_login_result(&mut env2.app);
        assert!(env2.app.signed_in());
        assert!(env2.app.queue.is_empty());
        assert_eq!(env2.app.playback.track, None);
        assert_eq!(env2.app.playback.status, PlaybackStatus::Stopped);
    }

    #[test]
    fn session_autosave_wakeup_schedules_until_due_and_after_failed_save() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_playback_env(&dir, signed_in_config());
        assert_eq!(env.app.session_autosave_delay(Duration::ZERO), None);

        env.app.session_dirty = true;
        assert_eq!(
            env.app.session_autosave_delay(Duration::from_secs(3)),
            Some(Duration::from_secs(7))
        );
        assert_eq!(
            env.app.session_autosave_delay(Duration::from_secs(10)),
            Some(Duration::from_millis(1))
        );
        assert_eq!(
            env.app.session_autosave_delay(Duration::from_secs(25)),
            Some(Duration::from_millis(1))
        );

        // A failed save keeps the session dirty and schedules a retry at the
        // normal interval measured from the timestamp save_session_now updated.
        // Seed a real queue entry and matching on-disk owner so the save is not
        // skipped as empty/foreign session.
        let queued = QueueTrack::from(&sample_track(1, 180));
        env.app.queue.play_now(&[queued], 0);
        config::save_config(&env.app.paths, &env.app.config).unwrap();
        std::fs::create_dir_all(env.app.paths.session_file()).unwrap();
        env.app.session_dirty = true;
        env.app.last_session_save = Instant::now() - SESSION_AUTOSAVE_INTERVAL;
        let failed_at = Instant::now();
        env.app.save_session_now();
        assert!(env.app.session_dirty, "failed save stays dirty for retry");
        assert!(
            env.app.last_session_save >= failed_at,
            "save_session_now must stamp the failed attempt time"
        );
        let elapsed = env.app.last_session_save.elapsed();
        let delay = env
            .app
            .session_autosave_delay(elapsed)
            .expect("dirty session schedules a retry");
        assert_eq!(
            delay,
            SESSION_AUTOSAVE_INTERVAL - elapsed,
            "retry deadline must derive from the updated last_session_save"
        );
        assert!(delay > Duration::from_secs(9) && delay <= SESSION_AUTOSAVE_INTERVAL);
    }

    #[test]
    fn attempt_epoch_tracks_lifecycle_and_prefetch_attempts() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_playback_env(&dir, signed_in_config());
        let tracks = [
            sample_track(1, 180),
            sample_track(2, 190),
            sample_track(3, 200),
        ];
        env.app.play_now(&tracks, 0, false);
        let attempt_a = env.app.playback.attempt;
        assert_eq!(attempt_a, 1);
        assert!(
            !env.app.playback.awaiting_start,
            "no Play sent while resolving"
        );
        let _ = drain_player_cmds(&mut env.player_cmds);
        let (req_a, _) = expect_api_request(&mut env.api_cmds);
        respond_stream(&mut env, req_a, sample_stream(StreamCodec::Flac));
        assert!(env.app.playback.awaiting_start);
        assert!(!env.app.playback.awaiting_gapless);
        let _ = drain_player_cmds(&mut env.player_cmds);
        env.app.handle_player_event(PlayerEvent::Started {
            token: env.app.playback.attempt,
        });
        assert!(!env.app.playback.awaiting_start);
        assert!(!env.app.playback.awaiting_gapless);
        assert_eq!(env.app.playback.attempt, attempt_a);
        let _ = drain_player_cmds(&mut env.player_cmds);
        let (prefetch_req, _) = expect_api_request(&mut env.api_cmds);
        assert_eq!(env.app.playback.prefetch_attempt, attempt_a);
        let stream_b = sample_stream(StreamCodec::Aac);
        respond_stream(&mut env, prefetch_req, stream_b.clone());
        assert_eq!(env.app.playback.prefetched_attempt, attempt_a);
        assert_eq!(env.app.playback.prefetched, Some((2, stream_b)));
        let _ = drain_player_cmds(&mut env.player_cmds);

        // Gapless adoption starts a new attempt awaiting Started.
        env.app.handle_player_event(PlayerEvent::TrackEnded);
        let attempt_b = env.app.playback.attempt;
        assert_eq!(attempt_b, attempt_a + 1);
        assert!(env.app.playback.awaiting_start);
        assert!(env.app.playback.awaiting_gapless);
        assert_eq!(env.app.playback.status, PlaybackStatus::Playing);
        assert_eq!(env.app.playback.prefetched_attempt, 0);
        let _ = drain_player_cmds(&mut env.player_cmds);
        let _ = expect_api_request(&mut env.api_cmds); // prefetch C started at adoption
        env.app.handle_player_event(PlayerEvent::Started {
            token: env.app.playback.attempt,
        });
        assert!(!env.app.playback.awaiting_start);
        assert!(!env.app.playback.awaiting_gapless);
        assert_eq!(env.app.playback.attempt, attempt_b);
        assert_eq!(env.app.playback.status, PlaybackStatus::Playing);
    }

    // ---------------------------------------------------------------------
    // CodeRabbit PR #7 fix round 2 tests
    // ---------------------------------------------------------------------

    #[test]
    fn started_adoption_confirms_prefetched_track_immediately() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_playback_env(&dir, signed_in_config());
        let tracks = [
            sample_track(1, 180),
            sample_track(2, 190),
            sample_track(3, 200),
        ];
        start_playing(&mut env, &tracks, 0);
        let _ = drain_player_cmds(&mut env.player_cmds); // ClearNext from Started
        let (prefetch_req, _) = expect_api_request(&mut env.api_cmds);
        let stream_b = sample_stream(StreamCodec::Aac);
        respond_stream(&mut env, prefetch_req, stream_b.clone());
        let _ = drain_player_cmds(&mut env.player_cmds); // SetNext B
        assert_eq!(env.app.playback.prefetched, Some((2, stream_b.clone())));

        // A fails after it started; mpv auto-advances to the prefetched B and
        // emits B's Started (the only Started B will ever emit).
        env.app
            .handle_player_event(PlayerEvent::Error("decode failed".to_owned()));
        assert!(matches!(env.app.playback.status, PlaybackStatus::Error(_)));
        assert_eq!(env.app.queue.current().map(|t| t.id), Some(1));

        // B was queued via SetNext with the token of the attempt it becomes
        // (current attempt + 1).
        env.app.handle_player_event(PlayerEvent::Started {
            token: env.app.playback.attempt.wrapping_add(1),
        });
        assert_eq!(env.app.queue.current().map(|t| t.id), Some(2));
        assert_eq!(env.app.playback.track.as_ref().map(|t| t.id), Some(2));
        assert_eq!(env.app.playback.status, PlaybackStatus::Playing);
        assert!(
            !env.app.playback.awaiting_start,
            "the Started that adopts B must also confirm B"
        );
        assert!(!env.app.playback.awaiting_gapless);
        assert!(env.app.playback.awaiting_since.is_none());
        assert_eq!(env.app.playback.quality, Some(stream_b));
        assert!(env.app.playback.current_source.is_some());

        // Adoption confirmation refreshed the prefetch for C.
        let cmds = drain_player_cmds(&mut env.player_cmds);
        assert!(
            cmds.iter().any(|cmd| matches!(cmd, PlayerCmd::ClearNext)),
            "{cmds:?}"
        );
        let (req_c, request) = expect_api_request(&mut env.api_cmds);
        assert!(matches!(
            request,
            ApiRequest::ResolveStream { track_id: 3, .. }
        ));

        // B's telemetry and pause events are accepted immediately.
        env.app.handle_player_event(PlayerEvent::Position(5.0));
        assert_eq!(env.app.playback.position_base, 5.0);
        env.app.handle_player_event(PlayerEvent::Duration(195.0));
        assert_eq!(env.app.playback.duration, 195.0);
        env.app.handle_player_event(PlayerEvent::Paused(true));
        assert_eq!(env.app.playback.status, PlaybackStatus::Paused);
        env.app.handle_player_event(PlayerEvent::Paused(false));
        assert_eq!(env.app.playback.status, PlaybackStatus::Playing);

        // A subsequent EOF is processed (advances to C) instead of stalling.
        respond_error(&mut env, req_c);
        let _ = drain_player_cmds(&mut env.player_cmds);
        env.app.handle_player_event(PlayerEvent::TrackEnded);
        assert_eq!(env.app.queue.current().map(|t| t.id), Some(3));
        assert_eq!(env.app.playback.status, PlaybackStatus::Loading);
        let (_req_c2, request) = expect_api_request(&mut env.api_cmds);
        assert!(matches!(
            request,
            ApiRequest::ResolveStream { track_id: 3, .. }
        ));
    }

    #[test]
    fn closed_player_channel_surfaces_localized_error_instead_of_loading() {
        let s = i18n::strings(Language::En);

        // Stream dispatch path.
        let dir = tempfile::tempdir().unwrap();
        let env = test_playback_env(&dir, signed_in_config());
        let TestEnv {
            mut app,
            mut api_cmds,
            api_tx: _api_tx,
            player_cmds,
            player_tx: _player_tx,
        } = env;
        drop(player_cmds); // worker exited: command channel closed
        let tracks = [sample_track(1, 180)];
        app.play_now(&tracks, 0, false);
        let (req, _) = expect_api_request(&mut api_cmds);
        respond_stream_app(&mut app, req, sample_stream(StreamCodec::Flac));
        assert!(
            matches!(app.playback.status, PlaybackStatus::Error(_)),
            "closed player channel must not leave Loading: {:?}",
            app.playback.status
        );
        assert!(!app.playback.awaiting_start);
        assert!(app.playback.quality.is_none());
        assert!(app.playback.current_source.is_none());
        assert_eq!(
            app.toasts.items.last().map(|toast| toast.text.as_str()),
            Some(s.playback_error)
        );

        // Cached replay path.
        let dir2 = tempfile::tempdir().unwrap();
        let mut env2 = test_playback_env(&dir2, signed_in_config());
        let tracks2 = [sample_track(1, 180), sample_track(2, 190)];
        start_playing(&mut env2, &tracks2, 0);
        let TestEnv {
            app: mut app2,
            api_cmds: _api2,
            api_tx: _api_tx2,
            player_cmds: player_cmds2,
            player_tx: _player_tx2,
        } = env2;
        drop(player_cmds2);
        app2.toasts.items.clear();
        app2.previous_manual(); // at order[0] with position 0 -> cached ReplayCurrent
        assert!(
            matches!(app2.playback.status, PlaybackStatus::Error(_)),
            "closed player channel on cached replay must not leave Loading: {:?}",
            app2.playback.status
        );
        assert!(!app2.playback.awaiting_start);
        assert_eq!(
            app2.toasts.items.last().map(|toast| toast.text.as_str()),
            Some(s.playback_error)
        );
    }

    #[test]
    fn autosave_during_loading_saves_pending_resume_position() {
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(&dir);
        write_owner_session(&paths, Some(1), 42.0);
        let mut env = test_playback_env(&dir, signed_in_config());
        assert_eq!(env.app.playback.status, PlaybackStatus::Paused);
        assert_eq!(env.app.playback.position_base, 42.0);
        assert_eq!(env.app.playback.resume_at, Some(42.0));

        // Start playback: Loading with position_base=0 but resume_at=42.
        env.app.toggle_play_pause();
        assert_eq!(env.app.playback.status, PlaybackStatus::Loading);
        assert_eq!(env.app.playback.position_base, 0.0);
        assert_eq!(env.app.playback.resume_at, Some(42.0));
        let _ = drain_player_cmds(&mut env.player_cmds);
        let (req, _) = expect_api_request(&mut env.api_cmds);

        env.app.session_dirty = true;
        env.app.save_session_now();
        assert!(!env.app.session_dirty);
        let saved = session::load_session(&paths);
        assert!(
            (saved.position_secs - 42.0).abs() < 1e-6,
            "loading autosave must persist the pending resume point, got {}",
            saved.position_secs
        );

        // After Started clears resume_at, normal live position is saved.
        respond_stream(&mut env, req, sample_stream(StreamCodec::Flac));
        let _ = drain_player_cmds(&mut env.player_cmds);
        env.app.handle_player_event(PlayerEvent::Started {
            token: env.app.playback.attempt,
        });
        assert_eq!(env.app.playback.resume_at, None);
        assert_eq!(env.app.playback.position_base, 42.0);
        env.app.handle_player_event(PlayerEvent::Position(50.0));
        env.app.save_session_now();
        let saved = session::load_session(&paths);
        assert!(
            (saved.position_secs - 50.0).abs() < 1.0,
            "confirmed playback saves live position, got {}",
            saved.position_secs
        );
    }

    #[test]
    fn busy_session_load_retries_and_applies_snapshot_only_when_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(&dir);
        write_owner_session(&paths, Some(1), 20.0);
        let lock = session::lock_session_for_tests(&paths).unwrap();
        let mut env = test_playback_env(&dir, signed_in_config());
        assert!(env.app.queue.is_empty());
        assert_eq!(env.app.playback.track, None);
        assert!(
            env.app.session_restore_retry_at.is_some(),
            "busy startup load must schedule a retry"
        );

        // Not due yet: no load attempt.
        env.app.session_restore_retry_at = Some(Instant::now() + Duration::from_secs(5));
        assert!(!env.app.poll_session_restore());
        assert!(env.app.queue.is_empty());
        assert!(env.app.session_restore_retry_at.is_some());

        // Lock free and retry due: snapshot is applied.
        drop(lock);
        env.app.session_restore_retry_at = Some(Instant::now() - Duration::from_millis(1));
        assert!(env.app.poll_session_restore());
        assert!(env.app.session_restore_retry_at.is_none());
        assert_eq!(env.app.queue.len(), 2);
        assert_eq!(env.app.playback.track.as_ref().map(|t| t.id), Some(1));
        assert_eq!(env.app.playback.status, PlaybackStatus::Paused);
        assert_eq!(env.app.playback.position_base, 20.0);
        drop(env);

        // User modified playback before retry: late snapshot is ignored.
        let dir2 = tempfile::tempdir().unwrap();
        let paths2 = test_paths(&dir2);
        write_owner_session(&paths2, Some(1), 20.0);
        let lock2 = session::lock_session_for_tests(&paths2).unwrap();
        let mut env2 = test_playback_env(&dir2, signed_in_config());
        drop(lock2);
        env2.app.enqueue_tracks(&[sample_track(9, 100)]);
        assert_eq!(env2.app.queue.len(), 1);
        env2.app.session_restore_retry_at = Some(Instant::now() - Duration::from_millis(1));
        assert!(env2.app.poll_session_restore());
        assert_eq!(env2.app.queue.len(), 1, "user queue must be preserved");
        assert_eq!(env2.app.queue.current(), None);
        assert!(env2.app.session_restore_retry_at.is_none());
        drop(env2);

        // Owner changed before retry: owner check still applies.
        let dir3 = tempfile::tempdir().unwrap();
        let paths3 = test_paths(&dir3);
        write_owner_session(&paths3, Some(1), 20.0);
        let lock3 = session::lock_session_for_tests(&paths3).unwrap();
        let mut env3 = test_playback_env(&dir3, signed_in_config());
        drop(lock3);
        env3.app.config.user_id = Some(2);
        env3.app.session_restore_retry_at = Some(Instant::now() - Duration::from_millis(1));
        assert!(env3.app.poll_session_restore());
        assert!(env3.app.queue.is_empty());
        assert_eq!(env3.app.playback.track, None);
        assert!(env3.app.session_restore_retry_at.is_none());
    }

    fn complete_fresh_login_without_user_id(env: &mut TestEnv) {
        env.app.login_attempt = Some(1);
        let mut update = login_token_update("fresh-access", "fresh-refresh");
        update.user_id = None;
        update.country_code = None;
        env.app.handle_api_event(ApiEvent::TokensUpdated {
            session_generation: 1,
            login_attempt: Some(1),
            update,
        });
        env.app.handle_api_event(ApiEvent::LoginFinished {
            attempt_id: 1,
            result: Ok(()),
        });
        wait_for_login_result(&mut env.app);
    }

    fn metadata_update_with_user_id(env: &mut TestEnv, user_id: u64) {
        let mut update = login_token_update("fresh-access", "fresh-refresh");
        update.user_id = Some(user_id);
        env.app.handle_api_event(ApiEvent::TokensUpdated {
            session_generation: 1,
            login_attempt: None,
            update,
        });
    }

    #[test]
    fn delayed_account_metadata_restores_matching_owner_snapshot() {
        // Matching owner arrives later via same-generation metadata.
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(&dir);
        write_owner_session(&paths, Some(4242), 18.0);
        let mut env = test_playback_env(&dir, Config::default());
        complete_fresh_login_without_user_id(&mut env);
        assert!(env.app.signed_in());
        assert_eq!(env.app.config.user_id, None);
        assert!(env.app.queue.is_empty());
        assert!(env.app.session_restore_awaiting_owner);
        metadata_update_with_user_id(&mut env, 4242);
        assert_eq!(env.app.config.user_id, Some(4242));
        assert!(!env.app.session_restore_awaiting_owner);
        assert_eq!(env.app.queue.len(), 2);
        assert_eq!(env.app.playback.track.as_ref().map(|t| t.id), Some(1));
        assert_eq!(env.app.playback.status, PlaybackStatus::Paused);
        assert_eq!(env.app.playback.position_base, 18.0);
        drop(env);

        // Different owner: snapshot is not adopted.
        let dir2 = tempfile::tempdir().unwrap();
        let paths2 = test_paths(&dir2);
        write_owner_session(&paths2, Some(7), 18.0);
        let mut env2 = test_playback_env(&dir2, Config::default());
        complete_fresh_login_without_user_id(&mut env2);
        metadata_update_with_user_id(&mut env2, 4242);
        assert_eq!(env2.app.config.user_id, Some(4242));
        assert!(!env2.app.session_restore_awaiting_owner);
        assert!(env2.app.queue.is_empty());
        assert_eq!(env2.app.playback.track, None);
        drop(env2);

        // User changed playback after login: metadata retry must not overwrite.
        let dir3 = tempfile::tempdir().unwrap();
        let paths3 = test_paths(&dir3);
        write_owner_session(&paths3, Some(4242), 18.0);
        let mut env3 = test_playback_env(&dir3, Config::default());
        complete_fresh_login_without_user_id(&mut env3);
        env3.app.enqueue_tracks(&[sample_track(9, 100)]);
        assert_eq!(env3.app.queue.len(), 1);
        metadata_update_with_user_id(&mut env3, 4242);
        assert_eq!(env3.app.config.user_id, Some(4242));
        assert!(!env3.app.session_restore_awaiting_owner);
        assert_eq!(env3.app.queue.len(), 1);
        assert_eq!(env3.app.queue.current(), None);
        assert_eq!(env3.app.playback.track, None);
    }

    #[test]
    fn autosave_keeps_dirty_and_retries_when_session_lock_is_busy() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_playback_env(&dir, signed_in_config());
        let queued = QueueTrack::from(&sample_track(1, 180));
        env.app.queue.play_now(&[queued], 0);
        env.app.session_dirty = true;
        config::save_config(&env.app.paths, &env.app.config).unwrap();

        let paths = env.app.paths.clone();
        let lock = session::lock_session_for_tests(&paths).unwrap();
        let holder = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(250));
            drop(lock);
        });
        let started = Instant::now();
        env.app.save_session_now();
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_millis(120),
            "autosave must not block on a held session lock (took {elapsed:?})"
        );
        assert!(
            env.app.session_dirty,
            "busy autosave keeps the session dirty for the next interval"
        );
        assert!(!paths.session_file().exists());
        let elapsed_since_save = env.app.last_session_save.elapsed();
        let delay = env
            .app
            .session_autosave_delay(elapsed_since_save)
            .expect("dirty session schedules a retry");
        assert!(delay > Duration::from_secs(9) && delay <= SESSION_AUTOSAVE_INTERVAL);

        holder.join().unwrap();
        env.app.last_session_save = Instant::now() - SESSION_AUTOSAVE_INTERVAL;
        env.app.autosave_session_if_due();
        assert!(!env.app.session_dirty);
        assert!(paths.session_file().exists());
        let saved = session::load_session(&paths);
        assert_eq!(saved.owner_user_id, Some(1));
        assert_eq!(saved.queue.tracks.len(), 1);
    }

    #[test]
    fn stale_instance_session_save_is_skipped_for_newer_disk_profile_owner() {
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(&dir);
        // Newer account B owns config.json and session.json on disk.
        write_owner_session(&paths, Some(2), 9.0);

        // Stale instance A (in-memory user 1) starts clean, then tries to save.
        let mut env = test_playback_env(&dir, signed_in_config());
        assert!(env.app.queue.is_empty());
        env.app
            .queue
            .play_now(&[QueueTrack::from(&sample_track(9, 100))], 0);
        env.app.session_dirty = true;
        env.app.save_session_now();
        assert!(
            env.app.session_dirty,
            "owner-fenced skip must not pretend the session was persisted"
        );
        let after = session::load_session(&paths);
        assert_eq!(after.owner_user_id, Some(2), "B's session must stay intact");
        assert_eq!(after.queue.tracks.len(), 2);
        assert_eq!(after.position_secs, 9.0);

        // Once the disk profile belongs to A, saving succeeds.
        write_config_for_owner(&paths, 1);
        env.app.save_session_now();
        assert!(!env.app.session_dirty);
        let saved = session::load_session(&paths);
        assert_eq!(saved.owner_user_id, Some(1));
        assert_eq!(saved.queue.tracks.len(), 1);
        assert_eq!(saved.queue.tracks[0].id, 9);
    }

    #[test]
    fn awaiting_start_watchdog_expires_at_timeout() {
        let t0 = Instant::now();
        assert!(!awaiting_start_expired(
            t0 + Duration::from_millis(1999),
            t0
        ));
        assert!(awaiting_start_expired(t0 + AWAITING_START_WATCHDOG, t0));
        assert!(awaiting_start_expired(
            t0 + AWAITING_START_WATCHDOG + Duration::from_secs(10),
            t0
        ));
        assert!(!awaiting_start_expired(t0, t0 + Duration::from_secs(1)));
    }

    #[test]
    fn watchdog_recovers_stalled_gapless_adoption_once() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_playback_env(&dir, signed_in_config());
        let tracks = [sample_track(1, 180), sample_track(2, 190)];
        start_playing(&mut env, &tracks, 0);
        let _ = drain_player_cmds(&mut env.player_cmds); // ClearNext from Started
        let (prefetch_req, _) = expect_api_request(&mut env.api_cmds);
        respond_stream(&mut env, prefetch_req, sample_stream(StreamCodec::Aac));
        let _ = drain_player_cmds(&mut env.player_cmds); // SetNext B

        // EOF adoption of B; mpv never sends Started nor NextFailed.
        env.app.handle_player_event(PlayerEvent::TrackEnded);
        assert_eq!(env.app.queue.current().map(|t| t.id), Some(2));
        assert!(env.app.playback.awaiting_start);
        assert!(env.app.playback.awaiting_gapless);
        let since = env
            .app
            .playback
            .awaiting_since
            .expect("awaiting_since recorded on adoption");
        let _ = drain_player_cmds(&mut env.player_cmds); // ClearNext from adoption

        // Before the timeout: no recovery.
        assert!(
            !env.app
                .poll_playback_watchdog_at(since + Duration::from_millis(500))
        );
        assert!(drain_player_cmds(&mut env.player_cmds).is_empty());
        assert_no_playback_requests(&mut env.api_cmds);

        // Timeout: single explicit start_track(B) fallback.
        assert!(
            env.app.poll_playback_watchdog_at(
                since + AWAITING_START_WATCHDOG + Duration::from_millis(1)
            )
        );
        let cmds = drain_player_cmds(&mut env.player_cmds);
        assert!(
            matches!(cmds.as_slice(), [PlayerCmd::Stop, PlayerCmd::ClearNext]),
            "{cmds:?}"
        );
        let (req_b, request) = expect_api_request(&mut env.api_cmds);
        assert!(matches!(
            request,
            ApiRequest::ResolveStream { track_id: 2, .. }
        ));
        assert_eq!(env.app.playback.status, PlaybackStatus::Loading);
        assert_eq!(env.app.queue.current().map(|t| t.id), Some(2));
        assert!(env.app.playback.watchdog_retried);

        // Recovery Play dispatched; watchdog must not loop on the retry attempt.
        respond_stream(&mut env, req_b, sample_stream(StreamCodec::Flac));
        assert!(env.app.playback.awaiting_start);
        assert!(
            env.app.playback.watchdog_retried,
            "watchdog retry flag survives the recovery Play dispatch"
        );
        let _ = drain_player_cmds(&mut env.player_cmds); // Play
        let since2 = env.app.playback.awaiting_since.expect("awaiting timestamp");
        assert!(!env.app.poll_playback_watchdog_at(
            since2 + AWAITING_START_WATCHDOG - Duration::from_millis(500)
        ));
        assert!(drain_player_cmds(&mut env.player_cmds).is_empty());
        assert!(env.api_cmds.try_recv().is_err());

        // Confirmation clears awaiting/watchdog state and EOF works again.
        env.app.handle_player_event(PlayerEvent::Started {
            token: env.app.playback.attempt,
        });
        assert_eq!(env.app.playback.status, PlaybackStatus::Playing);
        assert!(!env.app.playback.awaiting_start);
        assert!(!env.app.playback.watchdog_retried);
        assert!(env.app.playback.awaiting_since.is_none());
        let _ = drain_player_cmds(&mut env.player_cmds); // ClearNext from Started
        assert!(
            !env.app.poll_playback_watchdog_at(
                since2 + AWAITING_START_WATCHDOG + Duration::from_secs(30)
            )
        );
        assert!(drain_player_cmds(&mut env.player_cmds).is_empty());
        env.app.handle_player_event(PlayerEvent::TrackEnded);
        assert_eq!(env.app.playback.status, PlaybackStatus::Stopped);
        assert_eq!(env.app.queue.current(), None);
    }

    #[test]
    fn refresh_only_startup_restores_matching_session_after_renewal_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(&dir);
        write_owner_session(&paths, Some(4242), 18.0);
        let refresh_only = Config {
            refresh_token: Some("stored-refresh".to_owned()),
            ..Config::default()
        };
        let mut env = test_playback_env(&dir, refresh_only);
        assert!(!env.app.signed_in());
        assert!(env.app.queue.is_empty());
        assert!(
            env.app.session_restore_awaiting_owner,
            "refresh-only startup must wait for owner metadata"
        );

        let mut update = login_token_update("renewed-access", "stored-refresh");
        update.user_id = Some(4242);
        env.app.handle_api_event(ApiEvent::TokensUpdated {
            session_generation: 1,
            login_attempt: None,
            update,
        });
        assert!(env.app.signed_in());
        assert_eq!(env.app.config.user_id, Some(4242));
        assert!(!env.app.session_restore_awaiting_owner);
        assert_eq!(env.app.queue.len(), 2);
        assert_eq!(env.app.playback.track.as_ref().map(|t| t.id), Some(1));
        assert_eq!(env.app.playback.status, PlaybackStatus::Paused);
        assert_eq!(env.app.playback.position_base, 18.0);
        drop(env);

        // Renewal metadata naming a different owner must not restore.
        let dir2 = tempfile::tempdir().unwrap();
        let paths2 = test_paths(&dir2);
        write_owner_session(&paths2, Some(7), 18.0);
        let refresh_only2 = Config {
            refresh_token: Some("stored-refresh".to_owned()),
            ..Config::default()
        };
        let mut env2 = test_playback_env(&dir2, refresh_only2);
        let mut update2 = login_token_update("renewed-access", "stored-refresh");
        update2.user_id = Some(4242);
        env2.app.handle_api_event(ApiEvent::TokensUpdated {
            session_generation: 1,
            login_attempt: None,
            update: update2,
        });
        assert_eq!(env2.app.config.user_id, Some(4242));
        assert!(!env2.app.session_restore_awaiting_owner);
        assert!(env2.app.queue.is_empty());
        assert_eq!(env2.app.playback.track, None);
    }

    #[test]
    fn watchdog_second_timeout_moves_to_manual_retryable_error() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_playback_env(&dir, signed_in_config());
        let tracks = [sample_track(1, 180), sample_track(2, 190)];
        start_playing(&mut env, &tracks, 0);
        let _ = drain_player_cmds(&mut env.player_cmds);
        let (prefetch_req, _) = expect_api_request(&mut env.api_cmds);
        let stream_b = sample_stream(StreamCodec::Aac);
        respond_stream(&mut env, prefetch_req, stream_b.clone());
        let _ = drain_player_cmds(&mut env.player_cmds); // SetNext B

        // EOF adoption of B; mpv never confirms with Started/NextFailed/Error.
        env.app.handle_player_event(PlayerEvent::TrackEnded);
        let _ = drain_player_cmds(&mut env.player_cmds); // ClearNext from adoption
        let since = env.app.playback.awaiting_since.unwrap();
        assert!(
            env.app.poll_playback_watchdog_at(
                since + AWAITING_START_WATCHDOG + Duration::from_millis(1)
            )
        );
        let cmds = drain_player_cmds(&mut env.player_cmds);
        assert!(
            matches!(cmds.as_slice(), [PlayerCmd::Stop, PlayerCmd::ClearNext]),
            "{cmds:?}"
        );
        let (req_b, _) = expect_api_request(&mut env.api_cmds);
        respond_stream(&mut env, req_b, stream_b);
        let cmds = drain_player_cmds(&mut env.player_cmds);
        assert!(
            matches!(cmds.as_slice(), [PlayerCmd::Play { track_id: 2, .. }]),
            "{cmds:?}"
        );
        assert!(env.app.playback.awaiting_start);
        assert!(env.app.playback.watchdog_retried);

        // Recovery Play accepted but inert: second timeout becomes terminal
        // manually-retryable Error instead of looping or staying Loading.
        let since2 = env.app.playback.awaiting_since.unwrap();
        assert!(!env.app.poll_playback_watchdog_at(
            since2 + AWAITING_START_WATCHDOG - Duration::from_millis(500)
        ));
        assert!(env.app.playback.awaiting_start);
        assert!(env.app.poll_playback_watchdog_at(
            since2 + AWAITING_START_WATCHDOG + Duration::from_millis(1)
        ));
        let s = i18n::strings(Language::En);
        assert_eq!(
            env.app.playback.status,
            PlaybackStatus::Error(s.playback_error.to_owned())
        );
        assert!(!env.app.playback.awaiting_start);
        assert!(env.app.playback.current_source.is_none());
        assert_eq!(env.app.queue.current().map(|t| t.id), Some(2));
        assert_eq!(env.app.playback.track.as_ref().map(|t| t.id), Some(2));
        assert_eq!(
            env.app.toasts.items.last().map(|toast| toast.text.as_str()),
            Some(s.playback_error)
        );
        let cmds = drain_player_cmds(&mut env.player_cmds);
        assert!(
            matches!(cmds.as_slice(), [PlayerCmd::Stop, PlayerCmd::ClearNext]),
            "{cmds:?}"
        );
        // Terminal state is stable: no further watchdog retries or requests.
        assert!(
            !env.app.poll_playback_watchdog_at(
                since2 + AWAITING_START_WATCHDOG + Duration::from_secs(30)
            )
        );
        assert!(drain_player_cmds(&mut env.player_cmds).is_empty());
        assert!(env.api_cmds.try_recv().is_err());

        // Play/Pause manually retries the selected track from Error.
        env.app.toggle_play_pause();
        assert_eq!(env.app.playback.status, PlaybackStatus::Loading);
        assert_eq!(env.app.queue.current().map(|t| t.id), Some(2));
        let cmds = drain_player_cmds(&mut env.player_cmds);
        assert!(
            matches!(cmds.as_slice(), [PlayerCmd::Stop, PlayerCmd::ClearNext]),
            "{cmds:?}"
        );
        let (req_retry, request) = expect_api_request(&mut env.api_cmds);
        assert!(matches!(
            request,
            ApiRequest::ResolveStream { track_id: 2, .. }
        ));
        respond_stream(&mut env, req_retry, sample_stream(StreamCodec::Flac));
        let _ = drain_player_cmds(&mut env.player_cmds);
        env.app.handle_player_event(PlayerEvent::Started {
            token: env.app.playback.attempt,
        });
        assert_eq!(env.app.playback.status, PlaybackStatus::Playing);
        assert_eq!(env.app.playback.track.as_ref().map(|t| t.id), Some(2));
    }

    #[test]
    fn watchdog_retry_preserves_pending_resume_point() {
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(&dir);
        write_owner_session(&paths, Some(1), 42.0);
        let mut env = test_playback_env(&dir, signed_in_config());
        assert_eq!(env.app.playback.status, PlaybackStatus::Paused);
        env.app.toggle_play_pause();
        let _ = drain_player_cmds(&mut env.player_cmds);
        let (req, _) = expect_api_request(&mut env.api_cmds);
        respond_stream(&mut env, req, sample_stream(StreamCodec::Flac));
        let cmds = drain_player_cmds(&mut env.player_cmds);
        assert!(
            matches!(cmds.as_slice(), [PlayerCmd::Play { track_id: 1, .. }]),
            "{cmds:?}"
        );
        assert!(env.app.playback.awaiting_start);
        assert_eq!(env.app.playback.resume_at, Some(42.0));
        let since = env.app.playback.awaiting_since.unwrap();

        // Watchdog explicit retry must keep the saved resume point.
        assert!(
            env.app.poll_playback_watchdog_at(
                since + AWAITING_START_WATCHDOG + Duration::from_millis(1)
            )
        );
        assert_eq!(env.app.playback.status, PlaybackStatus::Loading);
        assert_eq!(
            env.app.playback.resume_at,
            Some(42.0),
            "watchdog retry must preserve resume_at"
        );
        assert_eq!(env.app.session_position(), 42.0);
        let cmds = drain_player_cmds(&mut env.player_cmds);
        assert!(
            matches!(cmds.as_slice(), [PlayerCmd::Stop, PlayerCmd::ClearNext]),
            "{cmds:?}"
        );
        let (req2, request) = expect_api_request(&mut env.api_cmds);
        assert!(matches!(
            request,
            ApiRequest::ResolveStream { track_id: 1, .. }
        ));

        // Confirmation seeks to the preserved resume point.
        respond_stream(&mut env, req2, sample_stream(StreamCodec::Flac));
        let _ = drain_player_cmds(&mut env.player_cmds);
        env.app.handle_player_event(PlayerEvent::Started {
            token: env.app.playback.attempt,
        });
        assert_eq!(env.app.playback.status, PlaybackStatus::Playing);
        assert_eq!(env.app.playback.resume_at, None);
        assert_eq!(env.app.playback.position_base, 42.0);
        let cmds = drain_player_cmds(&mut env.player_cmds);
        assert!(
            matches!(cmds.first(), Some(PlayerCmd::Seek(v)) if (*v - 42.0).abs() < 1e-9),
            "expected Seek(42) after watchdog recovery Started: {cmds:?}"
        );
    }

    #[test]
    fn graceful_shutdown_flushes_dirty_session_after_busy_autosave() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_playback_env(&dir, signed_in_config());
        config::save_config(&env.app.paths, &env.app.config).unwrap();
        let queued = QueueTrack::from(&sample_track(1, 180));
        env.app.queue.play_now(&[queued], 0);
        env.app.playback.duration = 180.0;
        env.app.playback.position_base = 12.5;
        env.app.session_dirty = true;
        let paths = env.app.paths.clone();

        // First autosave hits a held session lock and stays dirty, unsaved.
        let lock = session::lock_session_for_tests(&paths).unwrap();
        env.app.save_session_now();
        assert!(env.app.session_dirty);
        assert!(!paths.session_file().exists());
        drop(lock);

        // Exit path performs a blocking owner-checked save within budget.
        env.app.graceful_shutdown();
        assert!(!env.app.session_dirty);
        let saved = session::load_session(&paths);
        assert_eq!(saved.owner_user_id, Some(1));
        assert_eq!(saved.queue.tracks.len(), 1);
        assert_eq!(saved.queue.tracks[0].id, 1);
        assert!(
            (saved.position_secs - 12.5).abs() < 1e-6,
            "unexpected saved position {}",
            saved.position_secs
        );
    }

    #[test]
    fn graceful_shutdown_session_save_is_bounded_and_owner_checked() {
        // Owner mismatch: exit save for A is skipped while disk belongs to B.
        let dir = tempfile::tempdir().unwrap();
        let paths = test_paths(&dir);
        let mut env = test_playback_env(&dir, signed_in_config());
        env.app
            .queue
            .play_now(&[QueueTrack::from(&sample_track(9, 100))], 0);
        env.app.session_dirty = true;
        write_owner_session(&paths, Some(2), 9.0);
        env.app.graceful_shutdown();
        let disk = session::load_session(&paths);
        assert_eq!(
            disk.owner_user_id,
            Some(2),
            "exit save must honor owner fence"
        );
        assert_eq!(disk.queue.tracks.len(), 2);
        assert_eq!(disk.queue.tracks[0].id, 1);
        assert_eq!(disk.position_secs, 9.0);

        // Held session lock: exit save waits only within the shutdown budget.
        let dir2 = tempfile::tempdir().unwrap();
        let mut env2 = test_playback_env(&dir2, signed_in_config());
        config::save_config(&env2.app.paths, &env2.app.config).unwrap();
        env2.app
            .queue
            .play_now(&[QueueTrack::from(&sample_track(1, 180))], 0);
        env2.app.session_dirty = true;
        let lock2 = session::lock_session_for_tests(&env2.app.paths).unwrap();
        let started = Instant::now();
        env2.app.graceful_shutdown();
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_millis(900),
            "exit session save must honor the shutdown deadline: {elapsed:?}"
        );
        assert!(env2.app.session_dirty, "locked session stays unsaved");
        assert!(!env2.app.paths.session_file().exists());
        drop(lock2);
    }

    #[test]
    fn sign_out_cancels_pending_cover_downloads() {
        use crate::covers::CoverSize;
        use crate::covers::test_support::{Gate, Reply, TestServer, encode_jpeg, wait_until};

        let dir = tempfile::tempdir().unwrap();
        let (mut app, _cmd_rx) = test_app(&dir);
        let good = encode_jpeg(8, 8, 12);
        let gate = std::sync::Arc::new(Gate::new());
        let server = TestServer::start({
            let gate = gate.clone();
            let good = good.clone();
            move |_| {
                gate.wait();
                Reply::normal(200, good.clone())
            }
        });
        let url = server.url("/signout-cover.jpg");
        let path = app.covers.cover_path(&url, CoverSize::Thumb);
        assert_eq!(app.covers.get(&url, CoverSize::Thumb), None);
        assert!(
            wait_until(std::time::Duration::from_secs(3), || server.active() == 1),
            "cover request should be in flight before sign-out"
        );

        app.sign_out();
        gate.release();

        std::thread::sleep(std::time::Duration::from_millis(250));
        assert_eq!(server.request_count(), 1);
        assert!(
            !path.exists(),
            "sign-out must revoke accepted cover work so the old request never publishes"
        );

        // New work after sign-out uses the new generation and works normally.
        assert_eq!(app.covers.get(&url, CoverSize::Thumb), None);
        assert!(
            wait_until(std::time::Duration::from_secs(3), || {
                app.covers.get(&url, CoverSize::Thumb).is_some()
            }),
            "cover fetch after sign-out should work"
        );
        assert!(path.is_file());
        assert_eq!(server.request_count(), 2);
    }

    // ---------------------------------------------------------------------
    // Library (favorites/follows) tests (fake API channels, no network)
    // ---------------------------------------------------------------------

    fn sample_album(id: u64, title: &str) -> Album {
        Album {
            id,
            title: title.to_owned(),
            ..Album::default()
        }
    }

    fn respond_ok(app: &mut App, id: RequestId, payload: ApiPayload) {
        app.handle_api_event(ApiEvent::Response {
            id,
            session_generation: 1,
            result: Ok(payload),
        });
    }

    fn fav_tracks_payload(tracks: Vec<Track>) -> ApiPayload {
        let member_ids = tracks.iter().map(|track| track.id).collect();
        ApiPayload::FavoriteTracks(FavoriteTracks { tracks, member_ids })
    }

    fn fav_tracks_with_members(tracks: Vec<Track>, member_ids: &[u64]) -> ApiPayload {
        ApiPayload::FavoriteTracks(FavoriteTracks {
            tracks,
            member_ids: member_ids.iter().copied().collect(),
        })
    }

    fn fav_albums_payload(albums: Vec<Album>) -> ApiPayload {
        let member_ids = albums.iter().map(|album| album.id).collect();
        ApiPayload::FavoriteAlbums(FavoriteAlbums { albums, member_ids })
    }

    fn fav_albums_with_members(albums: Vec<Album>, member_ids: &[u64]) -> ApiPayload {
        ApiPayload::FavoriteAlbums(FavoriteAlbums {
            albums,
            member_ids: member_ids.iter().copied().collect(),
        })
    }

    fn fav_artists_payload(artists: Vec<crate::api::Artist>) -> ApiPayload {
        let member_ids = artists.iter().map(|artist| artist.id).collect();
        ApiPayload::FavoriteArtists(FavoriteArtists {
            artists,
            member_ids,
        })
    }

    fn fav_artists_with_members(
        artists: Vec<crate::api::Artist>,
        member_ids: &[u64],
    ) -> ApiPayload {
        ApiPayload::FavoriteArtists(FavoriteArtists {
            artists,
            member_ids: member_ids.iter().copied().collect(),
        })
    }

    fn respond_err(app: &mut App, id: RequestId, error: ApiError) {
        app.handle_api_event(ApiEvent::Response {
            id,
            session_generation: 1,
            result: Err(error),
        });
    }

    fn fill_library(app: &mut App) {
        app.library.tracks = vec![sample_track(1, 180)];
        app.library.albums = vec![sample_album(2, "Record")];
        app.library.artists = vec![crate::api::Artist {
            id: 3,
            name: "Band".to_owned(),
            ..Default::default()
        }];
        app.library.playlists = vec![crate::api::Playlist {
            uuid: "owned".to_owned(),
            title: "Mine".to_owned(),
            ..Default::default()
        }];
        app.library.owned_ids.insert("owned".to_owned());
        app.library.loaded = [true; 4];
        app.library.favorite_track_ids.insert(1);
        app.library.favorite_album_ids.insert(2);
        app.library.followed_artist_ids.insert(3);
    }

    fn assert_library_cleared(app: &App) {
        assert!(app.library.tracks.is_empty());
        assert!(app.library.albums.is_empty());
        assert!(app.library.artists.is_empty());
        assert!(app.library.playlists.is_empty());
        assert!(app.library.owned_ids.is_empty());
        assert!(!app.library.owned_ids_loaded);
        assert_eq!(app.library.loaded, [false; 4]);
        assert_eq!(app.library.loading, [false; 4]);
        assert!(app.library.errors.iter().all(Option::is_none));
        assert!(app.library.favorite_track_ids.is_empty());
        assert!(app.library.favorite_album_ids.is_empty());
        assert!(app.library.followed_artist_ids.is_empty());
        assert_eq!(app.library.tab, LibraryTab::Tracks);
        assert!(
            app.favorite_mutations.is_empty(),
            "pending mutation coordination must clear with the library"
        );
        assert_eq!(app.library_reload_after, [false; 4]);
        assert_eq!(app.library_mutation_rev, [0; 4]);
        assert_eq!(app.library_load_rev, [0; 4]);
    }

    #[test]
    fn library_loads_tracks_populates_favorites_and_guards_duplicates() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app_with_config(&dir, signed_in_config());

        app.open_library_tab(LibraryTab::Tracks);
        assert_eq!(app.view, View::Library(LibraryTab::Tracks));
        assert_eq!(app.library.tab, LibraryTab::Tracks);
        assert_eq!(app.nav_stack, vec![View::Home]);
        assert!(app.library.loading[0]);
        assert!(!app.library.loaded[0]);
        let (req_id, req) = expect_api_request(&mut cmd_rx);
        assert!(matches!(req, ApiRequest::FavoriteTracks));

        // Switching tabs inside Library replaces the view without growing history.
        app.open_library_tab(LibraryTab::Albums);
        assert_eq!(app.nav_stack, vec![View::Home]);
        let (albums_req, req) = expect_api_request(&mut cmd_rx);
        assert!(matches!(req, ApiRequest::FavoriteAlbums));
        app.load_library_tab(LibraryTab::Albums);
        assert!(
            cmd_rx.try_recv().is_err(),
            "loading guard must prevent duplicate requests"
        );

        respond_ok(
            &mut app,
            req_id,
            fav_tracks_payload(vec![sample_track(11, 180), sample_track(22, 200)]),
        );
        assert!(app.library.loaded[0]);
        assert!(!app.library.loading[0]);
        assert!(app.library.errors[0].is_none());
        assert_eq!(app.library.tracks.len(), 2);
        assert!(app.is_track_favorite(11) && app.is_track_favorite(22));
        assert!(!app.is_track_favorite(33));
        app.load_library_tab(LibraryTab::Tracks);
        assert!(
            cmd_rx.try_recv().is_err(),
            "an already loaded tab must not re-request"
        );

        // Album load fills favorites the same way.
        respond_ok(
            &mut app,
            albums_req,
            fav_albums_payload(vec![sample_album(5, "Five")]),
        );
        assert!(app.library.loaded[1]);
        assert!(app.is_album_favorite(5));
        assert!(!app.is_album_favorite(6));
    }

    #[test]
    fn library_failed_load_surfaces_error_and_retry_reissues() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app_with_config(&dir, signed_in_config());

        app.open_library_tab(LibraryTab::Artists);
        let (req_id, req) = expect_api_request(&mut cmd_rx);
        assert!(matches!(req, ApiRequest::FavoriteArtists));
        respond_err(
            &mut app,
            req_id,
            ApiError::Api {
                status: 400,
                message: "bad request".to_owned(),
            },
        );
        assert!(!app.library.loaded[2]);
        assert!(!app.library.loading[2]);
        assert_eq!(
            app.library.errors[2].as_deref(),
            Some(i18n::strings(app.lang).library_load_failed)
        );

        app.retry_library_tab(LibraryTab::Artists);
        assert!(app.library.errors[2].is_none());
        assert!(app.library.loading[2]);
        let (retry_id, req) = expect_api_request(&mut cmd_rx);
        assert!(matches!(req, ApiRequest::FavoriteArtists));
        respond_ok(
            &mut app,
            retry_id,
            fav_artists_payload(vec![crate::api::Artist {
                id: 8,
                name: "Eight".to_owned(),
                ..Default::default()
            }]),
        );
        assert!(app.library.loaded[2]);
        assert!(!app.library.loading[2]);
        assert!(app.is_artist_followed(8));
    }

    #[test]
    fn library_playlists_waits_for_both_responses_and_handles_partial_failure() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app_with_config(&dir, signed_in_config());

        app.open_library_tab(LibraryTab::Playlists);
        assert!(app.library.loading[3]);
        let (playlists_req, req) = expect_api_request(&mut cmd_rx);
        assert!(matches!(req, ApiRequest::UserPlaylists));
        let (owned_req, req) = expect_api_request(&mut cmd_rx);
        assert!(matches!(req, ApiRequest::OwnedPlaylistIds));

        let owned_playlist = crate::api::Playlist {
            uuid: "mine".to_owned(),
            title: "Mine".to_owned(),
            playlist_type: Some("USER".to_owned()),
            ..Default::default()
        };
        respond_ok(
            &mut app,
            playlists_req,
            ApiPayload::Playlists(vec![owned_playlist]),
        );
        assert!(
            app.library.loading[3] && !app.library.loaded[3],
            "playlists only finish loading once owned ids arrive too"
        );
        respond_ok(
            &mut app,
            owned_req,
            ApiPayload::OwnedPlaylistIds(HashSet::from(["mine".to_owned()])),
        );
        assert!(app.library.loaded[3]);
        assert!(!app.library.loading[3]);
        assert!(app.library.errors[3].is_none());
        assert_eq!(app.library.playlists.len(), 1);
        assert_eq!(
            app.library.playlists[0].kind(&app.library.owned_ids),
            PlaylistKind::Yours
        );

        // Partial failure: the first error waits for the other in-flight part,
        // then surfaces Retry without marking the tab loaded.
        let dir2 = tempfile::tempdir().unwrap();
        let (mut app2, mut cmd_rx2) = test_app_with_config(&dir2, signed_in_config());
        app2.open_library_tab(LibraryTab::Playlists);
        let (p_req, _) = expect_api_request(&mut cmd_rx2);
        let (o_req, _) = expect_api_request(&mut cmd_rx2);
        respond_ok(
            &mut app2,
            p_req,
            ApiPayload::Playlists(vec![sample_playlist("saved")]),
        );
        respond_err(&mut app2, o_req, ApiError::Transport("offline".to_owned()));
        assert!(!app2.library.loading[3]);
        assert!(!app2.library.loaded[3]);
        assert!(app2.library.errors[3].is_some());

        app2.retry_library_tab(LibraryTab::Playlists);
        assert!(app2.library.errors[3].is_none());
        assert!(app2.library.loading[3]);
        let (p_req2, req) = expect_api_request(&mut cmd_rx2);
        assert!(matches!(req, ApiRequest::UserPlaylists));
        let (o_req2, req) = expect_api_request(&mut cmd_rx2);
        assert!(matches!(req, ApiRequest::OwnedPlaylistIds));
        respond_err(&mut app2, p_req2, ApiError::Transport("offline".to_owned()));
        assert!(
            app2.library.loading[3],
            "an error must not finish the load while the other part is in flight"
        );
        respond_ok(
            &mut app2,
            o_req2,
            ApiPayload::OwnedPlaylistIds(HashSet::from(["mine".to_owned()])),
        );
        assert!(!app2.library.loading[3]);
        assert!(!app2.library.loaded[3]);
        assert!(app2.library.errors[3].is_some());
    }

    fn sample_playlist(uuid: &str) -> Playlist {
        Playlist {
            uuid: uuid.to_owned(),
            title: "List".to_owned(),
            ..Default::default()
        }
    }

    #[test]
    fn favorite_definite_rejection_reverts_optimistic_state_and_toasts() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app_with_config(&dir, signed_in_config());
        let strings = i18n::strings(app.lang);

        app.library.favorite_track_ids.insert(7);
        app.set_track_favorite(7, false);
        assert!(!app.is_track_favorite(7), "optimistic removal applied");
        let (id, req) = expect_api_request(&mut cmd_rx);
        assert!(matches!(
            req,
            ApiRequest::SetFavoriteTrack {
                track_id: 7,
                favorite: false
            }
        ));
        respond_err(
            &mut app,
            id,
            ApiError::Api {
                status: 403,
                message: "forbidden".to_owned(),
            },
        );
        assert!(
            app.is_track_favorite(7),
            "a definite 4xx rejection must revert the optimistic removal"
        );
        assert_eq!(
            app.toasts.items.last().map(|toast| toast.text.as_str()),
            Some(strings.toast_favorite_failed)
        );
        assert!(
            cmd_rx.try_recv().is_err(),
            "a definite rejection must not trigger a reconciling reload"
        );

        app.set_album_favorite(9, true);
        assert!(app.is_album_favorite(9));
        let (id, req) = expect_api_request(&mut cmd_rx);
        assert!(matches!(
            req,
            ApiRequest::SetFavoriteAlbum {
                album_id: 9,
                favorite: true
            }
        ));
        respond_err(
            &mut app,
            id,
            ApiError::Unauthorized("session rejected".to_owned()),
        );
        assert!(
            !app.is_album_favorite(9),
            "Unauthorized is a definite rejection and must revert"
        );
        assert_eq!(
            app.toasts.items.last().map(|toast| toast.text.as_str()),
            Some(strings.toast_favorite_failed)
        );

        app.set_artist_follow(4, true);
        assert!(app.is_artist_followed(4));
        let (id, req) = expect_api_request(&mut cmd_rx);
        assert!(matches!(
            req,
            ApiRequest::SetFollowArtist {
                artist_id: 4,
                follow: true
            }
        ));
        respond_err(
            &mut app,
            id,
            ApiError::Api {
                status: 404,
                message: "not found".to_owned(),
            },
        );
        assert!(!app.is_artist_followed(4));
        assert_eq!(
            app.toasts.items.last().map(|toast| toast.text.as_str()),
            Some(strings.toast_follow_failed)
        );
    }

    #[test]
    fn favorite_unknown_outcome_reloads_authoritative_collection_instead_of_reverting() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app_with_config(&dir, signed_in_config());
        app.library.tracks = vec![sample_track(1, 100), sample_track(2, 100)];
        app.library.favorite_track_ids = HashSet::from([1, 2]);
        app.library.loaded[0] = true;

        app.set_track_favorite(3, true);
        assert!(app.is_track_favorite(3));
        let (id, req) = expect_api_request(&mut cmd_rx);
        assert!(matches!(
            req,
            ApiRequest::SetFavoriteTrack {
                track_id: 3,
                favorite: true
            }
        ));
        respond_err(&mut app, id, ApiError::Transport("timeout".to_owned()));
        assert!(
            app.is_track_favorite(3),
            "unknown outcome must not blindly revert the optimistic state"
        );
        assert!(app.library.loaded[0], "existing rows stay visible");
        assert!(app.library.loading[0]);
        assert!(
            app.toasts.items.is_empty(),
            "reconcile instead of reporting failure"
        );
        let (reload_id, req) = expect_api_request(&mut cmd_rx);
        assert!(matches!(req, ApiRequest::FavoriteTracks));

        respond_ok(
            &mut app,
            reload_id,
            fav_tracks_payload(vec![sample_track(1, 100)]),
        );
        assert_eq!(app.library.tracks.len(), 1);
        assert!(app.is_track_favorite(1));
        assert!(
            app.is_track_favorite(3),
            "desired true overlays the authoritative snapshot until reconciled"
        );
        assert!(app.library.loaded[0] && !app.library.loading[0]);
        assert!(app.library.errors[0].is_none());
        let (follow_up_id, req) = expect_api_request(&mut cmd_rx);
        assert!(matches!(
            req,
            ApiRequest::SetFavoriteTrack {
                track_id: 3,
                favorite: true
            }
        ));
        respond_ok(&mut app, follow_up_id, ApiPayload::Unit);
        assert!(app.is_track_favorite(3));
        // Track 3 is confirmed favorite but has no row yet while the tab is
        // loaded, so rows reconcile via a forced reload that fetches it.
        let (rows_reload_id, req) = expect_api_request(&mut cmd_rx);
        assert!(matches!(req, ApiRequest::FavoriteTracks));
        respond_ok(
            &mut app,
            rows_reload_id,
            fav_tracks_with_members(vec![sample_track(1, 100), sample_track(3, 100)], &[1, 3]),
        );
        assert!(app.is_track_favorite(3));
        assert!(app.library.tracks.iter().any(|track| track.id == 3));
        assert!(cmd_rx.try_recv().is_err());

        // Worker-classified 5xx unknown outcome also reloads (album favorite).
        app.library.loaded[1] = true;
        app.set_album_favorite(42, true);
        let (id, req) = expect_api_request(&mut cmd_rx);
        assert!(matches!(
            req,
            ApiRequest::SetFavoriteAlbum {
                album_id: 42,
                favorite: true
            }
        ));
        respond_err(
            &mut app,
            id,
            ApiError::Api {
                status: 503,
                message: "set_favorite_album: outcome unknown — refresh favorites/albums before retrying: unavailable".to_owned(),
            },
        );
        assert!(
            app.is_album_favorite(42),
            "5xx unknown outcome keeps optimistic state until reload"
        );
        let (album_reload, req) = expect_api_request(&mut cmd_rx);
        assert!(matches!(req, ApiRequest::FavoriteAlbums));
        respond_ok(&mut app, album_reload, fav_albums_payload(vec![]));
        assert!(
            app.is_album_favorite(42),
            "snapshot missing desired favorite keeps the optimistic overlay"
        );
        let (album_follow_up, req) = expect_api_request(&mut cmd_rx);
        assert!(matches!(
            req,
            ApiRequest::SetFavoriteAlbum {
                album_id: 42,
                favorite: true
            }
        ));
        respond_ok(&mut app, album_follow_up, ApiPayload::Unit);
        assert!(app.is_album_favorite(42));
        assert!(app.library.loaded[1]);
    }

    #[test]
    fn unknown_outcome_reload_failure_keeps_optimistic_state_and_surfaces_retry() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app_with_config(&dir, signed_in_config());
        app.library.tracks = vec![sample_track(1, 100), sample_track(2, 100)];
        app.library.favorite_track_ids = HashSet::from([1, 2]);
        app.library.loaded[0] = true;

        app.set_track_favorite(2, false);
        let (id, req) = expect_api_request(&mut cmd_rx);
        assert!(matches!(
            req,
            ApiRequest::SetFavoriteTrack {
                track_id: 2,
                favorite: false
            }
        ));
        respond_err(
            &mut app,
            id,
            ApiError::Transport("connection reset".to_owned()),
        );
        assert!(!app.is_track_favorite(2));
        let (reload_id, req) = expect_api_request(&mut cmd_rx);
        assert!(matches!(req, ApiRequest::FavoriteTracks));
        respond_err(
            &mut app,
            reload_id,
            ApiError::Transport("still offline".to_owned()),
        );
        assert!(
            !app.is_track_favorite(2),
            "failed reconcile keeps the optimistic display instead of corrupting it"
        );
        assert!(
            app.library.loaded[0],
            "rows stay visible with an error banner"
        );
        assert!(!app.library.loading[0]);
        assert!(app.library.errors[0].is_some());

        app.retry_library_tab(LibraryTab::Tracks);
        assert!(app.library.errors[0].is_none());
        assert!(app.library.loading[0]);
        let (retry_id, req) = expect_api_request(&mut cmd_rx);
        assert!(matches!(req, ApiRequest::FavoriteTracks));
        respond_ok(
            &mut app,
            retry_id,
            fav_tracks_payload(vec![sample_track(1, 100)]),
        );
        assert!(app.is_track_favorite(1));
        assert!(!app.is_track_favorite(2));
        assert!(app.library.loaded[0]);

        // Follow unknown outcome reloads FavoriteArtists and reconciles followed ids.
        app.library.artists = vec![crate::api::Artist {
            id: 5,
            name: "Five".to_owned(),
            ..Default::default()
        }];
        app.library.followed_artist_ids = HashSet::from([5]);
        app.library.loaded[2] = true;
        app.set_artist_follow(5, false);
        let (id, req) = expect_api_request(&mut cmd_rx);
        assert!(matches!(
            req,
            ApiRequest::SetFollowArtist {
                artist_id: 5,
                follow: false
            }
        ));
        respond_err(&mut app, id, ApiError::Transport("timeout".to_owned()));
        assert!(!app.is_artist_followed(5));
        let (reload_id, req) = expect_api_request(&mut cmd_rx);
        assert!(matches!(req, ApiRequest::FavoriteArtists));
        respond_ok(
            &mut app,
            reload_id,
            fav_artists_payload(vec![crate::api::Artist {
                id: 5,
                name: "Five".to_owned(),
                ..Default::default()
            }]),
        );
        assert!(
            !app.is_artist_followed(5),
            "snapshot true differs from desired false: overlay stays false"
        );
        let (follow_up_id, req) = expect_api_request(&mut cmd_rx);
        assert!(matches!(
            req,
            ApiRequest::SetFollowArtist {
                artist_id: 5,
                follow: false
            }
        ));
        respond_ok(&mut app, follow_up_id, ApiPayload::Unit);
        assert!(!app.is_artist_followed(5));
        assert!(cmd_rx.try_recv().is_err());
    }

    #[test]
    fn sign_out_expiry_and_fresh_login_clear_library_state() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _cmd_rx) = test_app_with_config(&dir, signed_in_config());
        fill_library(&mut app);
        app.set_track_favorite(1, false);
        app.sign_out();
        assert_library_cleared(&app);

        // Session expiry clears the library of that account as well.
        let dir2 = tempfile::tempdir().unwrap();
        let (mut app2, _cmd_rx2) = test_app_with_config(&dir2, signed_in_config());
        fill_library(&mut app2);
        app2.set_album_favorite(2, false);
        app2.handle_api_event(ApiEvent::SessionExpired {
            session_generation: 1,
            detail: "invalid_grant".to_owned(),
        });
        assert_library_cleared(&app2);

        // A fresh login must not expose the previous account's library either.
        fill_library(&mut app2);
        app2.set_artist_follow(3, false);
        app2.begin_login();
        let attempt = app2.login_attempt.expect("login attempt");
        app2.handle_api_event(ApiEvent::TokensUpdated {
            session_generation: 2,
            login_attempt: Some(attempt),
            update: login_token_update("new-access", "new-refresh"),
        });
        app2.handle_api_event(ApiEvent::LoginFinished {
            attempt_id: attempt,
            result: Ok(()),
        });
        wait_for_login_result(&mut app2);
        assert!(app2.signed_in());
        assert_eq!(app2.session_generation, Some(2));
        assert_library_cleared(&app2);
    }

    #[test]
    fn library_sort_preferences_persist_to_disk() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _cmd_rx) = test_app_with_config(&dir, signed_in_config());
        config::save_config(&app.paths, &app.config).unwrap();
        assert_eq!(app.library_sort(LibraryTab::Albums), SortKey::Alpha);
        app.set_library_sort(LibraryTab::Albums, SortKey::Artist);
        assert_eq!(app.library_sort(LibraryTab::Albums), SortKey::Artist);
        app.flush_config().unwrap();
        let saved = config::load_config(&app.paths);
        assert_eq!(saved.prefs.sorts.albums, SortKey::Artist);
        assert_eq!(saved.prefs.sorts.tracks, SortKey::Alpha);
    }

    #[test]
    fn library_sort_change_preserves_newer_stored_login_binding() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _cmd_rx) = test_app_with_config(&dir, signed_in_config());
        config::save_config(&app.paths, &app.config).unwrap();
        // Another instance saves a newer login B while this instance still
        // holds session A.
        let mut session_b = signed_in_config();
        session_b.access_token = Some("newer-access".to_owned());
        session_b.refresh_token = Some("newer-refresh".to_owned());
        session_b.session_id = Some("newer-session".to_owned());
        session_b.prefs.volume = 77;
        config::save_config(&app.paths, &session_b).unwrap();

        app.set_library_sort(LibraryTab::Tracks, SortKey::Date);
        app.flush_config().unwrap();
        app.poll_persistence();
        assert_eq!(
            config::load_config(&app.paths),
            session_b,
            "a stale instance's sort change must not overwrite the newer stored login"
        );
        assert!(app.persistence_error.is_none());
        assert_eq!(app.library_sort(LibraryTab::Tracks), SortKey::Date);
    }

    #[test]
    fn library_load_dispatch_failure_settles_with_error_and_retry() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, cmd_rx) = test_app_with_config(&dir, signed_in_config());
        drop(cmd_rx);

        app.open_library_tab(LibraryTab::Tracks);
        assert!(!app.library.loading[0]);
        assert!(!app.library.loaded[0]);
        assert_eq!(
            app.library.errors[0].as_deref(),
            Some(i18n::strings(app.lang).library_load_failed)
        );
        assert!(app.pending.is_empty());

        app.retry_library_tab(LibraryTab::Tracks);
        assert!(!app.library.loading[0]);
        assert_eq!(
            app.library.errors[0].as_deref(),
            Some(i18n::strings(app.lang).library_load_failed)
        );

        app.open_library_tab(LibraryTab::Albums);
        assert!(!app.library.loading[1] && !app.library.loaded[1]);
        assert!(app.library.errors[1].is_some());
        app.open_library_tab(LibraryTab::Artists);
        assert!(!app.library.loading[2] && !app.library.loaded[2]);
        assert!(app.library.errors[2].is_some());
        app.open_library_tab(LibraryTab::Playlists);
        assert!(!app.library.loading[3] && !app.library.loaded[3]);
        assert!(app.library.errors[3].is_some());
        assert!(app.pending.is_empty());

        // Mutation dispatch failures revert optimistically and toast.
        let strings = i18n::strings(app.lang);
        app.library.favorite_track_ids.insert(7);
        app.set_track_favorite(7, false);
        assert!(app.is_track_favorite(7));
        assert!(app.favorite_mutations.is_empty());
        assert_eq!(
            app.toasts.items.last().map(|toast| toast.text.as_str()),
            Some(strings.toast_favorite_failed)
        );

        app.set_album_favorite(9, true);
        assert!(!app.is_album_favorite(9));
        assert!(app.favorite_mutations.is_empty());
        assert_eq!(
            app.toasts.items.last().map(|toast| toast.text.as_str()),
            Some(strings.toast_favorite_failed)
        );

        app.set_artist_follow(4, true);
        assert!(!app.is_artist_followed(4));
        assert!(app.favorite_mutations.is_empty());
        assert_eq!(
            app.toasts.items.last().map(|toast| toast.text.as_str()),
            Some(strings.toast_follow_failed)
        );
    }

    #[test]
    fn worker_disconnect_settles_library_loads_and_mutations() {
        // In-flight mutation with a newer queued choice: disconnect is
        // outcome-unknown, not a definite failure. The latest intent stays
        // optimistic, no failure toast, and the tab surfaces "unconfirmed".
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_playback_env(&dir, signed_in_config());
        env.app.library.tracks = vec![sample_track(1, 100)];
        env.app.library.favorite_track_ids = HashSet::from([1]);
        env.app.library.loaded[0] = true;

        env.app.set_track_favorite(1, false);
        let _ = expect_api_request(&mut env.api_cmds);
        env.app.set_track_favorite(1, true);
        env.app.retry_library_tab(LibraryTab::Tracks);
        let _ = expect_api_request(&mut env.api_cmds);
        assert!(env.app.library.loading[0]);

        // Worker event channel disconnects while the session is not in
        // reconnect-pending: library operations must still settle.
        drop(env.api_tx);
        env.app.drain_api_events();

        let strings = i18n::strings(env.app.lang);
        assert!(!env.app.library.loading[0], "loading must not hang");
        assert_eq!(
            env.app.library.errors[0].as_deref(),
            Some(strings.library_state_unconfirmed),
            "affected tab surfaces the unconfirmed state error"
        );
        assert!(
            env.app.is_track_favorite(1),
            "latest queued intent stays optimistic on outcome-unknown disconnect"
        );
        assert!(env.app.toasts.items.is_empty(), "no definite failure toast");
        match env.app.favorite_mutations.get(&FavoriteEntity::Track(1)) {
            Some(state) => {
                assert!(state.awaiting_reconcile);
                assert!(state.in_flight.is_none());
                assert_eq!(state.queued, Some(true));
            }
            None => panic!("in-flight mutation must become awaiting-reconcile"),
        }
        assert!(
            env.app.pending.values().all(|kind| !matches!(
                kind,
                PendingKind::FavoriteTracks
                    | PendingKind::FavoriteAlbums
                    | PendingKind::FavoriteArtists
                    | PendingKind::UserPlaylists
                    | PendingKind::OwnedPlaylistIds
                    | PendingKind::SetFavoriteTrack { .. }
                    | PendingKind::SetFavoriteAlbum { .. }
                    | PendingKind::SetFollowArtist { .. }
            )),
            "library pending entries must be released on disconnect"
        );
        assert_eq!(env.app.library_reload_after, [false; 4]);

        // Retry issues a fresh reload whose snapshot reconciles the intent.
        env.app.retry_library_tab(LibraryTab::Tracks);
        assert!(env.app.library.loading[0]);
        let (r_id, req) = expect_api_request(&mut env.api_cmds);
        assert!(matches!(req, ApiRequest::FavoriteTracks));
        respond_ok(
            &mut env.app,
            r_id,
            fav_tracks_payload(vec![sample_track(1, 100)]),
        );
        assert!(env.app.is_track_favorite(1));
        assert!(env.app.favorite_mutations.is_empty());
        assert!(env.app.library.errors[0].is_none());
        assert!(env.app.library.loaded[0] && !env.app.library.loading[0]);
        assert!(env.app.library.tracks.iter().any(|track| track.id == 1));
        assert!(env.api_cmds.try_recv().is_err());

        // Single in-flight removal: optimistic false is kept (not reverted),
        // tab error is unconfirmed, and a Retry snapshot resolves it.
        let dir2 = tempfile::tempdir().unwrap();
        let mut env2 = test_playback_env(&dir2, signed_in_config());
        env2.app.library.tracks = vec![sample_track(1, 100)];
        env2.app.library.favorite_track_ids = HashSet::from([1]);
        env2.app.library.loaded[0] = true;
        env2.app.set_track_favorite(1, false);
        let _ = expect_api_request(&mut env2.api_cmds);
        drop(env2.api_tx);
        env2.app.drain_api_events();
        assert!(!env2.app.is_track_favorite(1));
        assert!(env2.app.toasts.items.is_empty());
        assert_eq!(
            env2.app.library.errors[0].as_deref(),
            Some(strings.library_state_unconfirmed)
        );
        assert!(env2.app.library.tracks.iter().any(|track| track.id == 1));
        env2.app.retry_library_tab(LibraryTab::Tracks);
        let (r_id, req) = expect_api_request(&mut env2.api_cmds);
        assert!(matches!(req, ApiRequest::FavoriteTracks));
        respond_ok(&mut env2.app, r_id, fav_tracks_with_members(vec![], &[]));
        assert!(!env2.app.is_track_favorite(1));
        assert!(env2.app.favorite_mutations.is_empty());
        assert!(env2.app.library.tracks.is_empty());
        assert!(env2.app.library.loaded[0] && !env2.app.library.loading[0]);

        // Awaiting-reconcile intent is kept optimistically with the
        // unconfirmed tab error and Retry once the worker goes away.
        let dir3 = tempfile::tempdir().unwrap();
        let mut env3 = test_playback_env(&dir3, signed_in_config());
        env3.app.library.tracks = vec![sample_track(1, 100)];
        env3.app.library.favorite_track_ids = HashSet::from([1]);
        env3.app.library.loaded[0] = true;
        env3.app.set_track_favorite(1, false);
        let (a_id, _) = expect_api_request(&mut env3.api_cmds);
        respond_err(
            &mut env3.app,
            a_id,
            ApiError::Transport("timeout".to_owned()),
        );
        let _ = expect_api_request(&mut env3.api_cmds); // reload in flight
        drop(env3.api_tx);
        env3.app.drain_api_events();
        assert!(!env3.app.library.loading[0]);
        assert_eq!(
            env3.app.library.errors[0].as_deref(),
            Some(strings.library_state_unconfirmed)
        );
        assert!(!env3.app.is_track_favorite(1), "intent stays optimistic");
        assert!(env3.app.toasts.items.is_empty());
        assert!(
            env3.app
                .favorite_mutations
                .values()
                .all(|state| state.awaiting_reconcile),
            "awaiting intent remains pending for Retry"
        );
    }

    // ---------------------------------------------------------------------
    // Review fix round 1: serialized mutations + reconciliation coordination
    // ---------------------------------------------------------------------

    #[test]
    fn favorite_rejections_with_rapid_toggles_converge_to_confirmed_state() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app_with_config(&dir, signed_in_config());
        let strings = i18n::strings(app.lang);
        app.library.favorite_track_ids.insert(7);

        // Reviewer example: true -> off (A) -> on (B), A definitively rejected.
        app.set_track_favorite(7, false);
        let (a_id, req) = expect_api_request(&mut cmd_rx);
        assert!(matches!(
            req,
            ApiRequest::SetFavoriteTrack {
                track_id: 7,
                favorite: false
            }
        ));
        app.set_track_favorite(7, true);
        assert!(app.is_track_favorite(7), "latest click wins optimistically");
        assert!(
            cmd_rx.try_recv().is_err(),
            "B must be queued while A is in flight"
        );
        respond_err(
            &mut app,
            a_id,
            ApiError::Api {
                status: 403,
                message: "forbidden".to_owned(),
            },
        );
        assert!(
            app.is_track_favorite(7),
            "queued true equals confirmed baseline true: stays favorite"
        );
        assert!(
            app.toasts.items.is_empty(),
            "net-zero toggle needs no error toast"
        );
        assert!(
            cmd_rx.try_recv().is_err(),
            "queued == confirmed needs no second request"
        );

        // Three toggles: true -> off (A) -> on (B) -> off (C). A rejected and
        // queued off differs from confirmed true, so one follow-up is sent.
        let dir2 = tempfile::tempdir().unwrap();
        let (mut app2, mut cmd_rx2) = test_app_with_config(&dir2, signed_in_config());
        app2.library.favorite_track_ids.insert(7);
        app2.set_track_favorite(7, false);
        let (a_id, _) = expect_api_request(&mut cmd_rx2);
        app2.set_track_favorite(7, true);
        app2.set_track_favorite(7, false);
        assert!(cmd_rx2.try_recv().is_err());
        respond_err(
            &mut app2,
            a_id,
            ApiError::Api {
                status: 403,
                message: "forbidden".to_owned(),
            },
        );
        assert!(!app2.is_track_favorite(7));
        assert!(app2.toasts.items.is_empty());
        let (follow_id, req) = expect_api_request(&mut cmd_rx2);
        assert!(matches!(
            req,
            ApiRequest::SetFavoriteTrack {
                track_id: 7,
                favorite: false
            }
        ));
        respond_err(
            &mut app2,
            follow_id,
            ApiError::Api {
                status: 403,
                message: "forbidden".to_owned(),
            },
        );
        assert!(
            app2.is_track_favorite(7),
            "final rejection reverts to confirmed baseline true, not !desired"
        );
        assert_eq!(
            app2.toasts.items.last().map(|toast| toast.text.as_str()),
            Some(strings.toast_favorite_failed)
        );

        // Follow-up success after an earlier rejection converges to the queued
        // latest intent.
        let dir3 = tempfile::tempdir().unwrap();
        let (mut app3, mut cmd_rx3) = test_app_with_config(&dir3, signed_in_config());
        app3.library.favorite_track_ids.insert(7);
        app3.set_track_favorite(7, false);
        let (a_id, _) = expect_api_request(&mut cmd_rx3);
        app3.set_track_favorite(7, true);
        app3.set_track_favorite(7, false);
        respond_err(
            &mut app3,
            a_id,
            ApiError::Unauthorized("rejected".to_owned()),
        );
        let (follow_id, req) = expect_api_request(&mut cmd_rx3);
        assert!(matches!(
            req,
            ApiRequest::SetFavoriteTrack {
                track_id: 7,
                favorite: false
            }
        ));
        respond_ok(&mut app3, follow_id, ApiPayload::Unit);
        assert!(!app3.is_track_favorite(7));
        assert!(app3.toasts.items.is_empty());
        assert!(cmd_rx3.try_recv().is_err());
    }

    #[test]
    fn successful_toggles_are_serialized_per_entity() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app_with_config(&dir, signed_in_config());
        app.library.favorite_track_ids.insert(7);

        app.set_track_favorite(7, false);
        let (a_id, req) = expect_api_request(&mut cmd_rx);
        assert!(matches!(
            req,
            ApiRequest::SetFavoriteTrack {
                track_id: 7,
                favorite: false
            }
        ));
        app.set_track_favorite(7, true);
        assert!(
            cmd_rx.try_recv().is_err(),
            "a second in-flight request must not be sent before the first resolves"
        );
        respond_ok(&mut app, a_id, ApiPayload::Unit);
        assert!(
            app.is_track_favorite(7),
            "optimistic latest intent stays true"
        );
        let (b_id, req) = expect_api_request(&mut cmd_rx);
        assert!(matches!(
            req,
            ApiRequest::SetFavoriteTrack {
                track_id: 7,
                favorite: true
            }
        ));
        respond_ok(&mut app, b_id, ApiPayload::Unit);
        assert!(app.is_track_favorite(7));
        assert!(cmd_rx.try_recv().is_err());

        // Album: queued intent equals the successful confirmed value clears
        // without sending an extra request.
        app.set_album_favorite(3, true);
        let (a_id, req) = expect_api_request(&mut cmd_rx);
        assert!(matches!(
            req,
            ApiRequest::SetFavoriteAlbum {
                album_id: 3,
                favorite: true
            }
        ));
        app.set_album_favorite(3, false);
        app.set_album_favorite(3, true);
        assert!(cmd_rx.try_recv().is_err());
        respond_ok(&mut app, a_id, ApiPayload::Unit);
        assert!(app.is_album_favorite(3));
        assert!(
            cmd_rx.try_recv().is_err(),
            "queued true == confirmed true: no second request"
        );
    }

    #[test]
    fn reconcile_reload_is_not_dropped_when_already_loading() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app_with_config(&dir, signed_in_config());
        app.library.tracks = vec![sample_track(1, 100), sample_track(2, 100)];
        app.library.favorite_track_ids = HashSet::from([1, 2]);
        app.library.loaded[0] = true;

        app.set_track_favorite(1, false);
        let (a_id, req) = expect_api_request(&mut cmd_rx);
        assert!(matches!(
            req,
            ApiRequest::SetFavoriteTrack {
                track_id: 1,
                favorite: false
            }
        ));
        respond_err(&mut app, a_id, ApiError::Transport("timeout".to_owned()));
        assert!(app.library.loading[0]);
        let (r1_id, req) = expect_api_request(&mut cmd_rx);
        assert!(matches!(req, ApiRequest::FavoriteTracks));

        // Second unknown outcome while the first authoritative reload is in
        // flight must not be dropped.
        app.set_track_favorite(2, false);
        let (b_id, req) = expect_api_request(&mut cmd_rx);
        assert!(matches!(
            req,
            ApiRequest::SetFavoriteTrack {
                track_id: 2,
                favorite: false
            }
        ));
        respond_err(&mut app, b_id, ApiError::Transport("timeout".to_owned()));
        assert!(
            cmd_rx.try_recv().is_err(),
            "follow-up reload waits for the in-flight reload to finish"
        );

        // First reload returns the old authoritative snapshot (both favorite),
        // but the second unknown bumped the tab revision since R1 was issued:
        // the stale snapshot is discarded and the queued forced reload starts.
        respond_ok(
            &mut app,
            r1_id,
            fav_tracks_payload(vec![sample_track(1, 100), sample_track(2, 100)]),
        );
        assert!(
            app.library.tracks.len() == 2,
            "stale snapshot rows must not replace existing rows"
        );
        assert!(!app.is_track_favorite(1) && !app.is_track_favorite(2));
        let (r2_id, req) = expect_api_request(&mut cmd_rx);
        assert!(
            matches!(req, ApiRequest::FavoriteTracks),
            "a second forced reload must be issued"
        );
        assert!(app.library.loading[0], "second reload keeps loading true");
        assert!(
            cmd_rx.try_recv().is_err(),
            "no follow-up mutations are dispatched from a discarded snapshot"
        );

        respond_ok(&mut app, r2_id, fav_tracks_payload(vec![]));
        assert!(!app.is_track_favorite(1) && !app.is_track_favorite(2));
        assert!(app.library.tracks.is_empty());
        assert!(app.library.loaded[0] && !app.library.loading[0]);
        assert!(app.library.errors[0].is_none());
        assert!(cmd_rx.try_recv().is_err());
    }

    #[test]
    fn toggle_during_inflight_reconcile_is_preserved_and_converges() {
        // Toggle while awaiting reconcile is queued as latest intent and the
        // authoritative snapshot matching it clears pending with no request.
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app_with_config(&dir, signed_in_config());
        app.library.tracks = vec![sample_track(1, 100)];
        app.library.favorite_track_ids = HashSet::from([1]);
        app.library.loaded[0] = true;
        app.set_track_favorite(1, false);
        let (a_id, _) = expect_api_request(&mut cmd_rx);
        respond_err(&mut app, a_id, ApiError::Transport("timeout".to_owned()));
        let (r_id, req) = expect_api_request(&mut cmd_rx);
        assert!(matches!(req, ApiRequest::FavoriteTracks));
        app.set_track_favorite(1, true);
        assert!(app.is_track_favorite(1));
        assert!(
            cmd_rx.try_recv().is_err(),
            "awaiting reconcile must queue intent without sending"
        );
        respond_ok(
            &mut app,
            r_id,
            fav_tracks_payload(vec![sample_track(1, 100)]),
        );
        assert!(app.is_track_favorite(1));
        let (r2_id, req) = expect_api_request(&mut cmd_rx);
        assert!(
            matches!(req, ApiRequest::FavoriteTracks),
            "toggle during the reload makes its snapshot stale and forces a fresh reload"
        );
        assert!(app.library.loading[0]);
        respond_ok(
            &mut app,
            r2_id,
            fav_tracks_payload(vec![sample_track(1, 100)]),
        );
        assert!(app.is_track_favorite(1));
        assert!(
            cmd_rx.try_recv().is_err(),
            "fresh snapshot matches queued intent: no follow-up request"
        );
        assert!(app.library.loaded[0] && !app.library.loading[0]);

        // A reload returning stale authoritative state while a mutation is in
        // flight keeps the optimistic overlay; the mutation settles, then the
        // deferred reload runs.
        let dir2 = tempfile::tempdir().unwrap();
        let (mut app2, mut cmd_rx2) = test_app_with_config(&dir2, signed_in_config());
        app2.library.tracks = vec![sample_track(1, 100)];
        app2.library.favorite_track_ids = HashSet::from([1]);
        app2.library.loaded[0] = true;
        app2.set_track_favorite(1, false);
        let (m_id, _) = expect_api_request(&mut cmd_rx2);
        app2.retry_library_tab(LibraryTab::Tracks);
        let (r_id, req) = expect_api_request(&mut cmd_rx2);
        assert!(matches!(req, ApiRequest::FavoriteTracks));
        respond_ok(
            &mut app2,
            r_id,
            fav_tracks_payload(vec![sample_track(1, 100)]),
        );
        assert!(
            !app2.is_track_favorite(1),
            "stale reload must not erase an in-flight optimistic toggle"
        );
        assert!(
            cmd_rx2.try_recv().is_err(),
            "in-flight mutation blocks the queued reload and is not duplicated"
        );
        respond_ok(&mut app2, m_id, ApiPayload::Unit);
        assert!(!app2.is_track_favorite(1));
        let (r2_id, req) = expect_api_request(&mut cmd_rx2);
        assert!(
            matches!(req, ApiRequest::FavoriteTracks),
            "deferred reload starts once the mutation settles"
        );
        respond_ok(&mut app2, r2_id, fav_tracks_payload(vec![]));
        assert!(!app2.is_track_favorite(1));
        assert!(app2.library.tracks.is_empty());
        assert!(cmd_rx2.try_recv().is_err());
        assert!(!app2.library.loading[0] && app2.library.loaded[0]);
    }

    #[test]
    fn unknown_mutation_resolves_against_authoritative_snapshot() {
        // Snapshot equals desired -> pending clears with no duplicate request.
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app_with_config(&dir, signed_in_config());
        app.library.loaded[1] = true;
        app.set_album_favorite(9, true);
        let (a_id, req) = expect_api_request(&mut cmd_rx);
        assert!(matches!(
            req,
            ApiRequest::SetFavoriteAlbum {
                album_id: 9,
                favorite: true
            }
        ));
        respond_err(&mut app, a_id, ApiError::Transport("timeout".to_owned()));
        assert!(app.is_album_favorite(9));
        let (r_id, req) = expect_api_request(&mut cmd_rx);
        assert!(matches!(req, ApiRequest::FavoriteAlbums));
        respond_ok(
            &mut app,
            r_id,
            fav_albums_payload(vec![sample_album(9, "Nine")]),
        );
        assert!(app.is_album_favorite(9));
        assert!(
            cmd_rx.try_recv().is_err(),
            "snapshot true == desired true: no follow-up request"
        );
        assert!(app.library.loaded[1] && !app.library.loading[1]);
        app.set_album_favorite(9, false);
        let (_id, req) = expect_api_request(&mut cmd_rx);
        assert!(matches!(
            req,
            ApiRequest::SetFavoriteAlbum {
                album_id: 9,
                favorite: false
            }
        ));

        // Snapshot differs from latest desire -> follow-up request preserves
        // UI; a definite rejection reverts to the snapshot-confirmed baseline.
        let dir2 = tempfile::tempdir().unwrap();
        let (mut app2, mut cmd_rx2) = test_app_with_config(&dir2, signed_in_config());
        app2.library.artists = vec![crate::api::Artist {
            id: 5,
            name: "Five".to_owned(),
            ..Default::default()
        }];
        app2.library.followed_artist_ids = HashSet::from([5]);
        app2.library.loaded[2] = true;
        app2.set_artist_follow(5, false);
        let (a_id, req) = expect_api_request(&mut cmd_rx2);
        assert!(matches!(
            req,
            ApiRequest::SetFollowArtist {
                artist_id: 5,
                follow: false
            }
        ));
        respond_err(&mut app2, a_id, ApiError::Transport("timeout".to_owned()));
        assert!(!app2.is_artist_followed(5));
        let (r_id, req) = expect_api_request(&mut cmd_rx2);
        assert!(matches!(req, ApiRequest::FavoriteArtists));
        respond_ok(
            &mut app2,
            r_id,
            fav_artists_payload(vec![crate::api::Artist {
                id: 5,
                name: "Five".to_owned(),
                ..Default::default()
            }]),
        );
        assert!(
            !app2.is_artist_followed(5),
            "desired false overlays authoritative true until the follow-up settles"
        );
        let (f_id, req) = expect_api_request(&mut cmd_rx2);
        assert!(matches!(
            req,
            ApiRequest::SetFollowArtist {
                artist_id: 5,
                follow: false
            }
        ));
        respond_err(
            &mut app2,
            f_id,
            ApiError::Api {
                status: 403,
                message: "forbidden".to_owned(),
            },
        );
        assert!(
            app2.is_artist_followed(5),
            "definite rejection reverts to the snapshot-confirmed baseline true"
        );
        assert_eq!(
            app2.toasts.items.last().map(|toast| toast.text.as_str()),
            Some(i18n::strings(app2.lang).toast_follow_failed)
        );
    }

    #[test]
    fn album_and_artist_mutations_serialize_and_session_end_clears_coordination() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app_with_config(&dir, signed_in_config());

        // Album queued success path.
        app.set_album_favorite(3, true);
        let (a_id, req) = expect_api_request(&mut cmd_rx);
        assert!(matches!(
            req,
            ApiRequest::SetFavoriteAlbum {
                album_id: 3,
                favorite: true
            }
        ));
        app.set_album_favorite(3, false);
        assert!(cmd_rx.try_recv().is_err());
        respond_ok(&mut app, a_id, ApiPayload::Unit);
        let (b_id, req) = expect_api_request(&mut cmd_rx);
        assert!(matches!(
            req,
            ApiRequest::SetFavoriteAlbum {
                album_id: 3,
                favorite: false
            }
        ));
        respond_ok(&mut app, b_id, ApiPayload::Unit);
        assert!(!app.is_album_favorite(3));

        // Artist rejection whose queued intent equals confirmed clears silently.
        app.set_artist_follow(6, true);
        let (a_id, req) = expect_api_request(&mut cmd_rx);
        assert!(matches!(
            req,
            ApiRequest::SetFollowArtist {
                artist_id: 6,
                follow: true
            }
        ));
        app.set_artist_follow(6, false);
        respond_err(
            &mut app,
            a_id,
            ApiError::Api {
                status: 403,
                message: "forbidden".to_owned(),
            },
        );
        assert!(!app.is_artist_followed(6));
        assert!(app.toasts.items.is_empty());
        assert!(
            cmd_rx.try_recv().is_err(),
            "queued false == confirmed false: no follow-up request"
        );

        // Three artist clicks: rejection sends the differing queued intent.
        app.set_artist_follow(6, true);
        let (a_id, _) = expect_api_request(&mut cmd_rx);
        app.set_artist_follow(6, false);
        app.set_artist_follow(6, true);
        respond_err(
            &mut app,
            a_id,
            ApiError::Api {
                status: 400,
                message: "bad request".to_owned(),
            },
        );
        assert!(app.is_artist_followed(6));
        let (b_id, req) = expect_api_request(&mut cmd_rx);
        assert!(matches!(
            req,
            ApiRequest::SetFollowArtist {
                artist_id: 6,
                follow: true
            }
        ));
        respond_ok(&mut app, b_id, ApiPayload::Unit);
        assert!(app.is_artist_followed(6));
        assert!(app.toasts.items.is_empty());

        // In-flight mutation at sign-out is discarded and cannot touch state.
        app.library.loaded[0] = true;
        app.library.tracks = vec![sample_track(1, 100)];
        app.library.favorite_track_ids = HashSet::from([1]);
        app.set_track_favorite(1, false);
        let (pending_id, _) = expect_api_request(&mut cmd_rx);
        app.sign_out();
        assert_library_cleared(&app);
        app.handle_api_event(ApiEvent::Response {
            id: pending_id,
            session_generation: 1,
            result: Err(ApiError::Transport("late".to_owned())),
        });
        assert!(app.library.favorite_track_ids.is_empty());
        assert!(!app.library.loading[0] && !app.library.loaded[0]);
    }

    // ---------------------------------------------------------------------
    // Review fix round 2: causal ordering for stale snapshots/reloads
    // ---------------------------------------------------------------------

    #[test]
    fn stale_reload_after_mutation_success_is_discarded_and_rerun() {
        // Part 1: tracks — M succeeds first, then stale reload R returns the
        // snapshot captured before M. It must be discarded and replaced.
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app_with_config(&dir, signed_in_config());
        app.library.tracks = vec![sample_track(1, 100), sample_track(2, 100)];
        app.library.favorite_track_ids = HashSet::from([1, 2]);
        app.library.loaded[0] = true;

        app.set_track_favorite(1, false);
        let (m_id, req) = expect_api_request(&mut cmd_rx);
        assert!(matches!(
            req,
            ApiRequest::SetFavoriteTrack {
                track_id: 1,
                favorite: false
            }
        ));
        app.retry_library_tab(LibraryTab::Tracks);
        let (r_id, req) = expect_api_request(&mut cmd_rx);
        assert!(matches!(req, ApiRequest::FavoriteTracks));

        respond_ok(&mut app, m_id, ApiPayload::Unit);
        assert!(!app.is_track_favorite(1));
        assert!(cmd_rx.try_recv().is_err());

        respond_ok(
            &mut app,
            r_id,
            fav_tracks_payload(vec![sample_track(1, 100), sample_track(2, 100)]),
        );
        assert!(
            !app.is_track_favorite(1),
            "stale snapshot must not restore old membership after M succeeded"
        );
        assert!(
            !app.library.tracks.iter().any(|track| track.id == 1),
            "a settled removal prunes its row and the stale snapshot must not resurrect it"
        );
        assert!(
            app.library.tracks.iter().any(|track| track.id == 2),
            "remaining rows stay intact on stale discard"
        );
        let (r2_id, req) = expect_api_request(&mut cmd_rx);
        assert!(
            matches!(req, ApiRequest::FavoriteTracks),
            "discarding a stale snapshot schedules a fresh reload"
        );
        assert!(app.library.loading[0]);
        assert!(app.library.loaded[0]);
        respond_ok(
            &mut app,
            r2_id,
            fav_tracks_payload(vec![sample_track(2, 100)]),
        );
        assert!(!app.is_track_favorite(1));
        assert!(app.is_track_favorite(2));
        assert_eq!(
            app.library
                .tracks
                .iter()
                .map(|track| track.id)
                .collect::<Vec<_>>(),
            vec![2]
        );
        assert!(app.library.loaded[0] && !app.library.loading[0]);
        assert!(app.library.errors[0].is_none());
        assert!(cmd_rx.try_recv().is_err());

        // Part 2: optimistic re-favorite row must survive a stale reload that
        // omits it; the deferred reload waits for the re-favorite to settle.
        let dir2 = tempfile::tempdir().unwrap();
        let (mut app2, mut cmd_rx2) = test_app_with_config(&dir2, signed_in_config());
        app2.library.tracks = vec![sample_track(1, 100), sample_track(2, 100)];
        app2.library.favorite_track_ids = HashSet::from([1, 2]);
        app2.library.loaded[0] = true;

        app2.set_track_favorite(1, false);
        let (off_id, _) = expect_api_request(&mut cmd_rx2);
        app2.retry_library_tab(LibraryTab::Tracks);
        let (r_id, req) = expect_api_request(&mut cmd_rx2);
        assert!(matches!(req, ApiRequest::FavoriteTracks));
        app2.set_track_favorite(1, true);
        assert!(app2.is_track_favorite(1));
        respond_ok(&mut app2, off_id, ApiPayload::Unit);
        let (on_id, req) = expect_api_request(&mut cmd_rx2);
        assert!(matches!(
            req,
            ApiRequest::SetFavoriteTrack {
                track_id: 1,
                favorite: true
            }
        ));
        assert!(app2.is_track_favorite(1));

        respond_ok(
            &mut app2,
            r_id,
            fav_tracks_payload(vec![sample_track(2, 100)]),
        );
        assert!(
            app2.is_track_favorite(1),
            "stale reload must not erase the optimistic re-favorite"
        );
        assert!(
            app2.library.tracks.iter().any(|track| track.id == 1),
            "optimistic re-favorite row must not be erased"
        );
        assert!(
            cmd_rx2.try_recv().is_err(),
            "deferred reload waits while the re-favorite request is in flight"
        );
        respond_ok(&mut app2, on_id, ApiPayload::Unit);
        let (r2_id, req) = expect_api_request(&mut cmd_rx2);
        assert!(matches!(req, ApiRequest::FavoriteTracks));
        respond_ok(
            &mut app2,
            r2_id,
            fav_tracks_payload(vec![sample_track(1, 100)]),
        );
        assert!(app2.is_track_favorite(1));
        assert_eq!(
            app2.library
                .tracks
                .iter()
                .map(|track| track.id)
                .collect::<Vec<_>>(),
            vec![1]
        );
        assert!(app2.library.loaded[0] && !app2.library.loading[0]);
        assert!(cmd_rx2.try_recv().is_err());

        // Part 3: artists — stale snapshot after follow success discarded.
        let dir3 = tempfile::tempdir().unwrap();
        let (mut app3, mut cmd_rx3) = test_app_with_config(&dir3, signed_in_config());
        let artist = |id: u64, name: &str| crate::api::Artist {
            id,
            name: name.to_owned(),
            ..Default::default()
        };
        app3.library.artists = vec![artist(5, "Five"), artist(6, "Six")];
        app3.library.followed_artist_ids = HashSet::from([5, 6]);
        app3.library.loaded[2] = true;
        app3.set_artist_follow(5, false);
        let (m_id, req) = expect_api_request(&mut cmd_rx3);
        assert!(matches!(
            req,
            ApiRequest::SetFollowArtist {
                artist_id: 5,
                follow: false
            }
        ));
        app3.retry_library_tab(LibraryTab::Artists);
        let (r_id, req) = expect_api_request(&mut cmd_rx3);
        assert!(matches!(req, ApiRequest::FavoriteArtists));
        respond_ok(&mut app3, m_id, ApiPayload::Unit);
        respond_ok(
            &mut app3,
            r_id,
            fav_artists_payload(vec![artist(5, "Five"), artist(6, "Six")]),
        );
        assert!(
            !app3.is_artist_followed(5),
            "stale artist snapshot must be discarded"
        );
        assert!(
            !app3.library.artists.iter().any(|entry| entry.id == 5),
            "confirmed unfollow pruned the row and the stale snapshot must not restore it"
        );
        assert!(app3.library.artists.iter().any(|entry| entry.id == 6));
        let (r2_id, req) = expect_api_request(&mut cmd_rx3);
        assert!(matches!(req, ApiRequest::FavoriteArtists));
        respond_ok(
            &mut app3,
            r2_id,
            fav_artists_payload(vec![artist(6, "Six")]),
        );
        assert!(!app3.is_artist_followed(5));
        assert!(app3.is_artist_followed(6));
        assert_eq!(app3.library.artists.len(), 1);
        assert!(app3.library.loaded[2] && !app3.library.loading[2]);
        assert!(cmd_rx3.try_recv().is_err());
    }

    #[test]
    fn deferred_reload_waits_for_followup_mutation_to_settle() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app_with_config(&dir, signed_in_config());
        app.library.tracks = vec![sample_track(1, 100), sample_track(2, 100)];
        app.library.favorite_track_ids = HashSet::from([1, 2]);
        app.library.loaded[0] = true;

        app.set_track_favorite(1, false);
        let (a_id, _) = expect_api_request(&mut cmd_rx);
        respond_err(&mut app, a_id, ApiError::Transport("timeout".to_owned()));
        let (r1_id, req) = expect_api_request(&mut cmd_rx);
        assert!(matches!(req, ApiRequest::FavoriteTracks));

        // Queue a reload while R1 is in flight (no revision change).
        app.retry_library_tab(LibraryTab::Tracks);
        assert!(
            cmd_rx.try_recv().is_err(),
            "retry while loading only queues a deferred reload"
        );

        // Fresh snapshot still shows track 1 as favorite -> follow-up F.
        respond_ok(
            &mut app,
            r1_id,
            fav_tracks_payload(vec![sample_track(1, 100), sample_track(2, 100)]),
        );
        assert!(!app.is_track_favorite(1));
        let (f_id, req) = expect_api_request(&mut cmd_rx);
        assert!(matches!(
            req,
            ApiRequest::SetFavoriteTrack {
                track_id: 1,
                favorite: false
            }
        ));
        assert!(
            cmd_rx.try_recv().is_err(),
            "queued reload must wait for the follow-up mutation to settle"
        );
        assert!(app.library.loaded[0] && !app.library.loading[0]);

        respond_ok(&mut app, f_id, ApiPayload::Unit);
        assert!(!app.is_track_favorite(1));
        let (r2_id, req) = expect_api_request(&mut cmd_rx);
        assert!(
            matches!(req, ApiRequest::FavoriteTracks),
            "deferred reload is issued once the follow-up settles"
        );
        assert!(app.library.loading[0]);
        respond_ok(
            &mut app,
            r2_id,
            fav_tracks_payload(vec![sample_track(2, 100)]),
        );
        assert!(!app.is_track_favorite(1));
        assert!(app.is_track_favorite(2));
        assert_eq!(
            app.library
                .tracks
                .iter()
                .map(|track| track.id)
                .collect::<Vec<_>>(),
            vec![2]
        );
        assert!(app.library.loaded[0] && !app.library.loading[0]);
        assert!(cmd_rx.try_recv().is_err());
    }

    #[test]
    fn stale_reload_during_followup_mutation_is_discarded_and_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app_with_config(&dir, signed_in_config());
        app.library.tracks = vec![sample_track(1, 100), sample_track(2, 100)];
        app.library.favorite_track_ids = HashSet::from([1, 2]);
        app.library.loaded[0] = true;

        // Unknown mutation -> reload R1 applies fresh snapshot and dispatches F.
        app.set_track_favorite(1, false);
        let (a_id, _) = expect_api_request(&mut cmd_rx);
        respond_err(&mut app, a_id, ApiError::Transport("timeout".to_owned()));
        let (r1_id, _) = expect_api_request(&mut cmd_rx);
        respond_ok(
            &mut app,
            r1_id,
            fav_tracks_payload(vec![sample_track(1, 100), sample_track(2, 100)]),
        );
        let (f_id, req) = expect_api_request(&mut cmd_rx);
        assert!(matches!(
            req,
            ApiRequest::SetFavoriteTrack {
                track_id: 1,
                favorite: false
            }
        ));
        assert!(!app.is_track_favorite(1));

        // An immediate reload Rstale is issued while F is still in flight.
        app.retry_library_tab(LibraryTab::Tracks);
        let (stale_id, req) = expect_api_request(&mut cmd_rx);
        assert!(matches!(req, ApiRequest::FavoriteTracks));

        // F succeeds first; then Rstale arrives with the pre-F snapshot.
        respond_ok(&mut app, f_id, ApiPayload::Unit);
        respond_ok(
            &mut app,
            stale_id,
            fav_tracks_payload(vec![sample_track(1, 100), sample_track(2, 100)]),
        );
        assert!(
            !app.is_track_favorite(1),
            "stale reload after follow-up success must not restore favorite"
        );
        assert!(
            !app.library.tracks.iter().any(|track| track.id == 1),
            "the confirmed removal pruned row 1 and the stale reload must not resurrect it"
        );
        assert!(app.library.tracks.iter().any(|track| track.id == 2));
        let (r2_id, req) = expect_api_request(&mut cmd_rx);
        assert!(
            matches!(req, ApiRequest::FavoriteTracks),
            "stale snapshot is replaced by a fresh reload"
        );
        respond_ok(
            &mut app,
            r2_id,
            fav_tracks_payload(vec![sample_track(2, 100)]),
        );
        assert!(!app.is_track_favorite(1));
        assert!(app.is_track_favorite(2));
        assert_eq!(
            app.library
                .tracks
                .iter()
                .map(|track| track.id)
                .collect::<Vec<_>>(),
            vec![2]
        );
        assert!(app.library.loaded[0] && !app.library.loading[0]);
        assert!(cmd_rx.try_recv().is_err());
    }

    #[test]
    fn toggle_during_inflight_reload_preserves_optimistic_row_and_converges() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app_with_config(&dir, signed_in_config());
        app.library.tracks = vec![sample_track(1, 100), sample_track(2, 100)];
        app.library.favorite_track_ids = HashSet::from([1, 2]);
        app.library.loaded[0] = true;

        app.retry_library_tab(LibraryTab::Tracks);
        let (r_id, req) = expect_api_request(&mut cmd_rx);
        assert!(matches!(req, ApiRequest::FavoriteTracks));

        // Toggle during the reload: optimistic row/id must stay visible.
        app.set_track_favorite(1, false);
        let (m_id, req) = expect_api_request(&mut cmd_rx);
        assert!(matches!(
            req,
            ApiRequest::SetFavoriteTrack {
                track_id: 1,
                favorite: false
            }
        ));
        assert!(!app.is_track_favorite(1));

        // Reload returns the pre-toggle snapshot: discard, keep row/id.
        respond_ok(
            &mut app,
            r_id,
            fav_tracks_payload(vec![sample_track(1, 100), sample_track(2, 100)]),
        );
        assert!(
            !app.is_track_favorite(1),
            "stale reload must not erase the in-flight toggle"
        );
        assert!(
            app.library.tracks.iter().any(|track| track.id == 1),
            "row list stays intact during the stale discard"
        );
        assert!(
            cmd_rx.try_recv().is_err(),
            "deferred reload waits for the in-flight mutation"
        );

        respond_ok(&mut app, m_id, ApiPayload::Unit);
        let (r2_id, req) = expect_api_request(&mut cmd_rx);
        assert!(matches!(req, ApiRequest::FavoriteTracks));
        respond_ok(
            &mut app,
            r2_id,
            fav_tracks_payload(vec![sample_track(2, 100)]),
        );
        assert!(!app.is_track_favorite(1));
        assert!(app.is_track_favorite(2));
        assert_eq!(
            app.library
                .tracks
                .iter()
                .map(|track| track.id)
                .collect::<Vec<_>>(),
            vec![2]
        );
        assert!(app.library.loaded[0] && !app.library.loading[0]);
        assert!(cmd_rx.try_recv().is_err());
    }

    // ---------------------------------------------------------------------
    // CodeRabbit PR #9 round 1: membership evidence, row reconciliation
    // ---------------------------------------------------------------------

    #[test]
    fn favorite_membership_evidence_keeps_pending_removal_when_included_row_missing() {
        // Uncertain removal -> reload snapshot still has membership id 2 but
        // omits its included track row. Pending removal must stay pending and
        // dispatch a follow-up removal instead of falsely clearing.
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app_with_config(&dir, signed_in_config());
        app.library.tracks = vec![sample_track(1, 100), sample_track(2, 100)];
        app.library.favorite_track_ids = HashSet::from([1, 2]);
        app.library.loaded[0] = true;

        app.set_track_favorite(1, false);
        let (a_id, _) = expect_api_request(&mut cmd_rx);
        respond_err(&mut app, a_id, ApiError::Transport("timeout".to_owned()));
        let (r_id, req) = expect_api_request(&mut cmd_rx);
        assert!(matches!(req, ApiRequest::FavoriteTracks));
        respond_ok(
            &mut app,
            r_id,
            fav_tracks_with_members(vec![sample_track(2, 100)], &[1, 2]),
        );

        assert!(
            !app.is_track_favorite(1),
            "optimistic removal overlay stays false"
        );
        assert!(app.is_track_favorite(2));
        assert!(
            app.library.tracks.iter().any(|track| track.id == 1),
            "membership-present row missing from the response preserves the prior row"
        );
        assert_eq!(
            app.library.favorite_track_ids,
            HashSet::from([2]),
            "membership ids drive the favorite set"
        );
        assert!(
            app.favorite_mutations
                .contains_key(&FavoriteEntity::Track(1)),
            "pending removal must not clear when membership still contains id 1"
        );
        assert!(app.library.loaded[0] && !app.library.loading[0]);
        assert!(app.library.errors[0].is_none());
        let (follow_id, req) = expect_api_request(&mut cmd_rx);
        assert!(matches!(
            req,
            ApiRequest::SetFavoriteTrack {
                track_id: 1,
                favorite: false
            }
        ));

        // Definite rejection of the follow-up restores the snapshot-confirmed
        // membership and keeps the row visible with a filled heart.
        respond_err(
            &mut app,
            follow_id,
            ApiError::Api {
                status: 403,
                message: "forbidden".to_owned(),
            },
        );
        assert!(app.is_track_favorite(1));
        assert!(app.library.tracks.iter().any(|track| track.id == 1));
        assert!(app.favorite_mutations.is_empty());
        assert_eq!(
            app.toasts.items.last().map(|toast| toast.text.as_str()),
            Some(i18n::strings(app.lang).toast_favorite_failed)
        );
        assert!(cmd_rx.try_recv().is_err());

        // Follow-up success prunes the row and keeps membership removed.
        let dir2 = tempfile::tempdir().unwrap();
        let (mut app2, mut cmd_rx2) = test_app_with_config(&dir2, signed_in_config());
        app2.library.tracks = vec![sample_track(1, 100), sample_track(2, 100)];
        app2.library.favorite_track_ids = HashSet::from([1, 2]);
        app2.library.loaded[0] = true;
        app2.set_track_favorite(1, false);
        let (a_id, _) = expect_api_request(&mut cmd_rx2);
        respond_err(&mut app2, a_id, ApiError::Transport("timeout".to_owned()));
        let (r_id, _) = expect_api_request(&mut cmd_rx2);
        respond_ok(
            &mut app2,
            r_id,
            fav_tracks_with_members(vec![sample_track(2, 100)], &[1, 2]),
        );
        let (follow_id, _) = expect_api_request(&mut cmd_rx2);
        respond_ok(&mut app2, follow_id, ApiPayload::Unit);
        assert!(!app2.is_track_favorite(1));
        assert!(
            !app2.library.tracks.iter().any(|track| track.id == 1),
            "confirmed removal prunes the preserved row"
        );
        assert_eq!(
            app2.library
                .tracks
                .iter()
                .map(|track| track.id)
                .collect::<Vec<_>>(),
            vec![2]
        );
        assert!(app2.favorite_mutations.is_empty());
        assert!(cmd_rx2.try_recv().is_err());

        // Latest desired true + membership present + missing row: intent is
        // satisfied, pending clears with no follow-up, existing row is kept.
        let dir3 = tempfile::tempdir().unwrap();
        let (mut app3, mut cmd_rx3) = test_app_with_config(&dir3, signed_in_config());
        app3.library.tracks = vec![sample_track(1, 100), sample_track(2, 100)];
        app3.library.loaded[0] = true;
        app3.set_track_favorite(1, true);
        let (a_id, _) = expect_api_request(&mut cmd_rx3);
        respond_err(&mut app3, a_id, ApiError::Transport("timeout".to_owned()));
        let (r_id, _) = expect_api_request(&mut cmd_rx3);
        respond_ok(
            &mut app3,
            r_id,
            fav_tracks_with_members(vec![sample_track(2, 100)], &[1, 2]),
        );
        assert!(app3.is_track_favorite(1));
        assert!(app3.is_track_favorite(2));
        assert!(app3.favorite_mutations.is_empty());
        assert!(app3.library.tracks.iter().any(|track| track.id == 1));
        assert!(
            cmd_rx3.try_recv().is_err(),
            "a missing row with matching membership must not trigger a follow-up write"
        );

        // Fresh snapshot with membership present and a missing included row
        // preserves the prior renderable row even with no pending mutation.
        let dir4 = tempfile::tempdir().unwrap();
        let (mut app4, mut cmd_rx4) = test_app_with_config(&dir4, signed_in_config());
        app4.library.tracks = vec![sample_track(1, 100), sample_track(2, 100)];
        app4.library.favorite_track_ids = HashSet::from([1, 2]);
        app4.library.loaded[0] = true;
        app4.retry_library_tab(LibraryTab::Tracks);
        let (r_id, _) = expect_api_request(&mut cmd_rx4);
        respond_ok(
            &mut app4,
            r_id,
            fav_tracks_with_members(vec![sample_track(2, 100)], &[1, 2]),
        );
        assert_eq!(app4.library.favorite_track_ids, HashSet::from([1, 2]));
        assert!(app4.library.tracks.iter().any(|track| track.id == 1));
        assert!(app4.library.tracks.iter().any(|track| track.id == 2));
        assert!(cmd_rx4.try_recv().is_err());
    }

    #[test]
    fn favorite_membership_evidence_applies_to_albums_and_artists() {
        // Albums: uncertain removal with membership present + row absent keeps
        // pending/follow-up, then success prunes the row.
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app_with_config(&dir, signed_in_config());
        app.library.albums = vec![sample_album(9, "Nine"), sample_album(10, "Ten")];
        app.library.favorite_album_ids = HashSet::from([9, 10]);
        app.library.loaded[1] = true;
        app.set_album_favorite(9, false);
        let (a_id, _) = expect_api_request(&mut cmd_rx);
        respond_err(&mut app, a_id, ApiError::Transport("timeout".to_owned()));
        let (r_id, req) = expect_api_request(&mut cmd_rx);
        assert!(matches!(req, ApiRequest::FavoriteAlbums));
        respond_ok(
            &mut app,
            r_id,
            fav_albums_with_members(vec![sample_album(10, "Ten")], &[9, 10]),
        );
        assert!(!app.is_album_favorite(9));
        assert!(
            app.library.albums.iter().any(|album| album.id == 9),
            "membership-present album row is preserved when included object is missing"
        );
        assert!(
            app.favorite_mutations
                .contains_key(&FavoriteEntity::Album(9))
        );
        let (follow_id, req) = expect_api_request(&mut cmd_rx);
        assert!(matches!(
            req,
            ApiRequest::SetFavoriteAlbum {
                album_id: 9,
                favorite: false
            }
        ));
        respond_ok(&mut app, follow_id, ApiPayload::Unit);
        assert!(!app.is_album_favorite(9));
        assert!(!app.library.albums.iter().any(|album| album.id == 9));
        assert_eq!(
            app.library
                .albums
                .iter()
                .map(|album| album.id)
                .collect::<Vec<_>>(),
            vec![10]
        );
        assert!(cmd_rx.try_recv().is_err());

        // Artists: uncertain unfollow with membership present + missing row
        // keeps pending; definite rejection restores followed state + row.
        let dir2 = tempfile::tempdir().unwrap();
        let (mut app2, mut cmd_rx2) = test_app_with_config(&dir2, signed_in_config());
        let artist = |id: u64, name: &str| crate::api::Artist {
            id,
            name: name.to_owned(),
            ..Default::default()
        };
        app2.library.artists = vec![artist(5, "Five"), artist(6, "Six")];
        app2.library.followed_artist_ids = HashSet::from([5, 6]);
        app2.library.loaded[2] = true;
        app2.set_artist_follow(5, false);
        let (a_id, _) = expect_api_request(&mut cmd_rx2);
        respond_err(&mut app2, a_id, ApiError::Transport("timeout".to_owned()));
        let (r_id, req) = expect_api_request(&mut cmd_rx2);
        assert!(matches!(req, ApiRequest::FavoriteArtists));
        respond_ok(
            &mut app2,
            r_id,
            fav_artists_with_members(vec![artist(6, "Six")], &[5, 6]),
        );
        assert!(!app2.is_artist_followed(5));
        assert!(
            app2.library.artists.iter().any(|entry| entry.id == 5),
            "membership-present artist row is preserved when included object is missing"
        );
        assert!(
            app2.favorite_mutations
                .contains_key(&FavoriteEntity::Artist(5))
        );
        let (follow_id, req) = expect_api_request(&mut cmd_rx2);
        assert!(matches!(
            req,
            ApiRequest::SetFollowArtist {
                artist_id: 5,
                follow: false
            }
        ));
        respond_err(
            &mut app2,
            follow_id,
            ApiError::Api {
                status: 403,
                message: "forbidden".to_owned(),
            },
        );
        assert!(app2.is_artist_followed(5));
        assert!(app2.library.artists.iter().any(|entry| entry.id == 5));
        assert!(app2.favorite_mutations.is_empty());
        assert_eq!(
            app2.toasts.items.last().map(|toast| toast.text.as_str()),
            Some(i18n::strings(app2.lang).toast_follow_failed)
        );
        assert!(cmd_rx2.try_recv().is_err());
    }

    #[test]
    fn settled_favorite_removals_prune_rows_and_refavorites_reload_missing_rows() {
        // Confirmed removal prunes the row immediately and the playback list
        // uses the updated rows.
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app_with_config(&dir, signed_in_config());
        app.library.tracks = vec![sample_track(1, 100), sample_track(2, 100)];
        app.library.favorite_track_ids = HashSet::from([1, 2]);
        app.library.loaded[0] = true;
        app.set_track_favorite(1, false);
        let (a_id, _) = expect_api_request(&mut cmd_rx);
        respond_ok(&mut app, a_id, ApiPayload::Unit);
        assert!(!app.is_track_favorite(1));
        assert_eq!(
            app.library
                .tracks
                .iter()
                .map(|track| track.id)
                .collect::<Vec<_>>(),
            vec![2],
            "settled removal prunes the collection row"
        );
        assert!(cmd_rx.try_recv().is_err(), "no reload needed after prune");
        let playback_rows = app.library.tracks.clone();
        app.play_now(&playback_rows, 0, false);
        assert_eq!(app.queue.current().map(|track| track.id), Some(2));
        let (_play_id, req) = expect_api_request(&mut cmd_rx);
        assert!(matches!(req, ApiRequest::ResolveStream { track_id: 2, .. }));

        // Intermediate queued differing intent preserves the row until the
        // final intent settles.
        let dir2 = tempfile::tempdir().unwrap();
        let (mut app2, mut cmd_rx2) = test_app_with_config(&dir2, signed_in_config());
        app2.library.tracks = vec![sample_track(1, 100), sample_track(2, 100)];
        app2.library.favorite_track_ids = HashSet::from([1, 2]);
        app2.library.loaded[0] = true;
        app2.set_track_favorite(1, false);
        let (a_id, _) = expect_api_request(&mut cmd_rx2);
        app2.set_track_favorite(1, true);
        respond_ok(&mut app2, a_id, ApiPayload::Unit);
        let (b_id, req) = expect_api_request(&mut cmd_rx2);
        assert!(matches!(
            req,
            ApiRequest::SetFavoriteTrack {
                track_id: 1,
                favorite: true
            }
        ));
        assert!(
            app2.library.tracks.iter().any(|track| track.id == 1),
            "row stays while a differing queued intent is pending"
        );
        respond_ok(&mut app2, b_id, ApiPayload::Unit);
        assert!(app2.is_track_favorite(1));
        assert!(app2.library.tracks.iter().any(|track| track.id == 1));
        assert!(cmd_rx2.try_recv().is_err());

        // Re-favorite of a missing row schedules a forced reload that fetches it.
        let dir3 = tempfile::tempdir().unwrap();
        let (mut app3, mut cmd_rx3) = test_app_with_config(&dir3, signed_in_config());
        app3.library.tracks = vec![sample_track(2, 100)];
        app3.library.favorite_track_ids = HashSet::from([2]);
        app3.library.loaded[0] = true;
        app3.set_track_favorite(1, true);
        let (a_id, _) = expect_api_request(&mut cmd_rx3);
        respond_ok(&mut app3, a_id, ApiPayload::Unit);
        assert!(app3.is_track_favorite(1));
        assert!(!app3.library.tracks.iter().any(|track| track.id == 1));
        let (r_id, req) = expect_api_request(&mut cmd_rx3);
        assert!(
            matches!(req, ApiRequest::FavoriteTracks),
            "a confirmed favorite without a row reloads to fetch it"
        );
        assert!(app3.library.loading[0]);
        respond_ok(
            &mut app3,
            r_id,
            fav_tracks_payload(vec![sample_track(1, 100), sample_track(2, 100)]),
        );
        assert!(app3.library.tracks.iter().any(|track| track.id == 1));
        assert!(app3.library.loaded[0] && !app3.library.loading[0]);
        assert!(cmd_rx3.try_recv().is_err());

        // Rejected add removes an optimistic phantom row and does not reload.
        let dir4 = tempfile::tempdir().unwrap();
        let (mut app4, mut cmd_rx4) = test_app_with_config(&dir4, signed_in_config());
        app4.library.tracks = vec![sample_track(5, 100)];
        app4.library.loaded[0] = true;
        app4.set_track_favorite(5, true);
        let (a_id, _) = expect_api_request(&mut cmd_rx4);
        respond_err(
            &mut app4,
            a_id,
            ApiError::Api {
                status: 403,
                message: "forbidden".to_owned(),
            },
        );
        assert!(!app4.is_track_favorite(5));
        assert!(
            app4.library.tracks.is_empty(),
            "rejected add prunes the phantom row"
        );
        assert_eq!(
            app4.toasts.items.last().map(|toast| toast.text.as_str()),
            Some(i18n::strings(app4.lang).toast_favorite_failed)
        );
        assert!(cmd_rx4.try_recv().is_err());
    }

    // ---------------------------------------------------------------------
    // CodeRabbit PR #9 fix round 2 (bounded final)
    // ---------------------------------------------------------------------

    #[test]
    fn pending_optimistic_additions_preserve_rows_in_snapshot_merge() {
        // Tracks: favorite -> unfavorite (in flight) -> re-favorite (queued)
        // -> removal unknown -> reload snapshot absent -> queued addition is
        // dispatched and the existing row must be preserved while pending.
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app_with_config(&dir, signed_in_config());
        app.library.tracks = vec![sample_track(1, 100), sample_track(2, 100)];
        app.library.favorite_track_ids = HashSet::from([1, 2]);
        app.library.loaded[0] = true;

        app.set_track_favorite(1, false);
        let (a_id, _) = expect_api_request(&mut cmd_rx);
        app.set_track_favorite(1, true);
        assert!(app.is_track_favorite(1));
        respond_err(&mut app, a_id, ApiError::Transport("timeout".to_owned()));
        let (r_id, req) = expect_api_request(&mut cmd_rx);
        assert!(matches!(req, ApiRequest::FavoriteTracks));
        respond_ok(
            &mut app,
            r_id,
            fav_tracks_with_members(vec![sample_track(2, 100)], &[2]),
        );
        assert!(
            app.is_track_favorite(1),
            "queued addition remains optimistic after the snapshot"
        );
        assert!(app.is_track_favorite(2));
        assert!(
            app.library.tracks.iter().any(|track| track.id == 1),
            "existing row is preserved while the optimistic addition is pending"
        );
        assert!(app.library.tracks.iter().any(|track| track.id == 2));
        let (add_id, req) = expect_api_request(&mut cmd_rx);
        assert!(matches!(
            req,
            ApiRequest::SetFavoriteTrack {
                track_id: 1,
                favorite: true
            }
        ));
        respond_ok(&mut app, add_id, ApiPayload::Unit);
        assert!(app.is_track_favorite(1));
        assert!(app.library.tracks.iter().any(|track| track.id == 1));
        assert!(app.favorite_mutations.is_empty());
        assert!(cmd_rx.try_recv().is_err());

        // Same scenario ending in a definite rejection: the pending addition
        // is settled to nonmember and the row is pruned.
        let dir2 = tempfile::tempdir().unwrap();
        let (mut app2, mut cmd_rx2) = test_app_with_config(&dir2, signed_in_config());
        app2.library.tracks = vec![sample_track(1, 100), sample_track(2, 100)];
        app2.library.favorite_track_ids = HashSet::from([1, 2]);
        app2.library.loaded[0] = true;
        app2.set_track_favorite(1, false);
        let (a_id, _) = expect_api_request(&mut cmd_rx2);
        app2.set_track_favorite(1, true);
        respond_err(&mut app2, a_id, ApiError::Transport("timeout".to_owned()));
        let (r_id, _) = expect_api_request(&mut cmd_rx2);
        respond_ok(
            &mut app2,
            r_id,
            fav_tracks_with_members(vec![sample_track(2, 100)], &[2]),
        );
        assert!(app2.library.tracks.iter().any(|track| track.id == 1));
        let (add_id, _) = expect_api_request(&mut cmd_rx2);
        respond_err(
            &mut app2,
            add_id,
            ApiError::Api {
                status: 403,
                message: "forbidden".to_owned(),
            },
        );
        assert!(!app2.is_track_favorite(1));
        assert!(
            !app2.library.tracks.iter().any(|track| track.id == 1),
            "settled rejection drops the pending optimistic row"
        );

        // Albums: same pending optimistic addition keeps its row.
        let dir3 = tempfile::tempdir().unwrap();
        let (mut app3, mut cmd_rx3) = test_app_with_config(&dir3, signed_in_config());
        app3.library.albums = vec![sample_album(9, "Nine"), sample_album(10, "Ten")];
        app3.library.favorite_album_ids = HashSet::from([9, 10]);
        app3.library.loaded[1] = true;
        app3.set_album_favorite(9, false);
        let (a_id, _) = expect_api_request(&mut cmd_rx3);
        app3.set_album_favorite(9, true);
        respond_err(&mut app3, a_id, ApiError::Transport("timeout".to_owned()));
        let (r_id, req) = expect_api_request(&mut cmd_rx3);
        assert!(matches!(req, ApiRequest::FavoriteAlbums));
        respond_ok(
            &mut app3,
            r_id,
            fav_albums_with_members(vec![sample_album(10, "Ten")], &[10]),
        );
        assert!(app3.is_album_favorite(9));
        assert!(
            app3.library.albums.iter().any(|album| album.id == 9),
            "album row is preserved while the optimistic addition is pending"
        );
        let (add_id, req) = expect_api_request(&mut cmd_rx3);
        assert!(matches!(
            req,
            ApiRequest::SetFavoriteAlbum {
                album_id: 9,
                favorite: true
            }
        ));
        respond_ok(&mut app3, add_id, ApiPayload::Unit);
        assert!(app3.is_album_favorite(9));
        assert!(app3.library.albums.iter().any(|album| album.id == 9));
        assert!(cmd_rx3.try_recv().is_err());

        // Artists: same pending optimistic follow keeps its row.
        let dir4 = tempfile::tempdir().unwrap();
        let (mut app4, mut cmd_rx4) = test_app_with_config(&dir4, signed_in_config());
        let artist = |id: u64, name: &str| crate::api::Artist {
            id,
            name: name.to_owned(),
            ..Default::default()
        };
        app4.library.artists = vec![artist(5, "Five"), artist(6, "Six")];
        app4.library.followed_artist_ids = HashSet::from([5, 6]);
        app4.library.loaded[2] = true;
        app4.set_artist_follow(5, false);
        let (a_id, _) = expect_api_request(&mut cmd_rx4);
        app4.set_artist_follow(5, true);
        respond_err(&mut app4, a_id, ApiError::Transport("timeout".to_owned()));
        let (r_id, req) = expect_api_request(&mut cmd_rx4);
        assert!(matches!(req, ApiRequest::FavoriteArtists));
        respond_ok(
            &mut app4,
            r_id,
            fav_artists_with_members(vec![artist(6, "Six")], &[6]),
        );
        assert!(app4.is_artist_followed(5));
        assert!(
            app4.library.artists.iter().any(|entry| entry.id == 5),
            "artist row is preserved while the optimistic follow is pending"
        );
        let (add_id, req) = expect_api_request(&mut cmd_rx4);
        assert!(matches!(
            req,
            ApiRequest::SetFollowArtist {
                artist_id: 5,
                follow: true
            }
        ));
        respond_ok(&mut app4, add_id, ApiPayload::Unit);
        assert!(app4.is_artist_followed(5));
        assert!(app4.library.artists.iter().any(|entry| entry.id == 5));
        assert!(cmd_rx4.try_recv().is_err());
    }

    #[test]
    fn forced_refresh_dispatch_failure_keeps_loaded_rows_with_error() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, cmd_rx) = test_app_with_config(&dir, signed_in_config());
        app.library.tracks = vec![sample_track(1, 100)];
        app.library.favorite_track_ids = HashSet::from([1]);
        app.library.loaded[0] = true;
        drop(cmd_rx);

        app.retry_library_tab(LibraryTab::Tracks);
        assert!(
            app.library.loaded[0],
            "previously loaded tab keeps its cached rows on refresh dispatch failure"
        );
        assert!(!app.library.loading[0]);
        assert_eq!(
            app.library.errors[0].as_deref(),
            Some(i18n::strings(app.lang).library_load_failed)
        );
        assert_eq!(app.library.tracks.len(), 1);
        assert!(app.favorite_mutations.is_empty());

        // A tab that was never loaded stays unloaded and shows a full error.
        app.retry_library_tab(LibraryTab::Albums);
        assert!(!app.library.loaded[1]);
        assert!(!app.library.loading[1]);
        assert!(app.library.errors[1].is_some());

        // Loaded Playlists keeps its loaded flag too.
        app.library.loaded[3] = true;
        app.retry_library_tab(LibraryTab::Playlists);
        assert!(app.library.loaded[3]);
        assert!(!app.library.loading[3]);
        assert!(app.library.errors[3].is_some());
        assert!(app.pending.is_empty());
    }

    #[test]
    fn uncertain_followups_are_capped_with_terminal_error() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app_with_config(&dir, signed_in_config());
        app.library.tracks = vec![sample_track(2, 100)];
        app.library.favorite_track_ids = HashSet::from([2]);
        app.library.loaded[0] = true;
        let terminal = i18n::strings(app.lang).library_favorite_unconfirmed;

        // Initial user write -> uncertain.
        app.set_track_favorite(1, true);
        let (m0, req) = expect_api_request(&mut cmd_rx);
        assert!(matches!(
            req,
            ApiRequest::SetFavoriteTrack {
                track_id: 1,
                favorite: true
            }
        ));
        respond_err(&mut app, m0, ApiError::Transport("timeout".to_owned()));

        // Automatic retry #1: uncertain -> reload disagrees -> follow-up #1.
        let (r0, req) = expect_api_request(&mut cmd_rx);
        assert!(matches!(req, ApiRequest::FavoriteTracks));
        respond_ok(
            &mut app,
            r0,
            fav_tracks_with_members(vec![sample_track(2, 100)], &[2]),
        );
        assert!(app.is_track_favorite(1));
        assert!(app.library.errors[0].is_none());
        assert!(app.toasts.items.is_empty());
        let (m1, req) = expect_api_request(&mut cmd_rx);
        assert!(matches!(
            req,
            ApiRequest::SetFavoriteTrack {
                track_id: 1,
                favorite: true
            }
        ));
        respond_err(&mut app, m1, ApiError::Transport("timeout".to_owned()));

        // Automatic retry #2: uncertain -> reload disagrees -> follow-up #2.
        let (r1, req) = expect_api_request(&mut cmd_rx);
        assert!(matches!(req, ApiRequest::FavoriteTracks));
        respond_ok(
            &mut app,
            r1,
            fav_tracks_with_members(vec![sample_track(2, 100)], &[2]),
        );
        assert!(app.is_track_favorite(1));
        assert!(app.library.errors[0].is_none());
        let (m2, req) = expect_api_request(&mut cmd_rx);
        assert!(matches!(
            req,
            ApiRequest::SetFavoriteTrack {
                track_id: 1,
                favorite: true
            }
        ));
        respond_err(&mut app, m2, ApiError::Transport("timeout".to_owned()));

        // Next disagreeing snapshot exceeds the cap: settle to the
        // authoritative snapshot, surface terminal error, dispatch nothing.
        let (r2, req) = expect_api_request(&mut cmd_rx);
        assert!(matches!(req, ApiRequest::FavoriteTracks));
        respond_ok(
            &mut app,
            r2,
            fav_tracks_with_members(vec![sample_track(2, 100)], &[2]),
        );
        assert!(
            cmd_rx.try_recv().is_err(),
            "capped reconciliation must not dispatch another automatic write"
        );
        assert!(
            !app.is_track_favorite(1),
            "entity settles to the authoritative snapshot membership"
        );
        assert!(app.is_track_favorite(2));
        assert!(app.favorite_mutations.is_empty());
        assert_eq!(app.library.errors[0].as_deref(), Some(terminal));
        assert_eq!(
            app.toasts.items.last().map(|toast| toast.text.as_str()),
            Some(terminal)
        );
        assert!(app.library.loaded[0] && !app.library.loading[0]);

        // A manual toggle afterwards starts a fresh attempt with a reset cap.
        app.set_track_favorite(1, true);
        assert!(app.is_track_favorite(1));
        let (_fresh_id, req) = expect_api_request(&mut cmd_rx);
        assert!(matches!(
            req,
            ApiRequest::SetFavoriteTrack {
                track_id: 1,
                favorite: true
            }
        ));
        let state = app
            .favorite_mutations
            .get(&FavoriteEntity::Track(1))
            .expect("fresh mutation in flight");
        assert!(state.in_flight.is_some());
    }

    // ---------------------------------------------------------------------
    // Search tests (fake API channels, no network)
    // ---------------------------------------------------------------------

    use crate::api::SearchPage;

    fn search_tracks_page(
        tracks: Vec<Track>,
        next: Option<&str>,
        total: Option<u32>,
    ) -> ApiPayload {
        ApiPayload::SearchTracks(SearchPage {
            items: tracks,
            next: next.map(str::to_owned),
            total,
        })
    }

    fn search_albums_page(
        albums: Vec<Album>,
        next: Option<&str>,
        total: Option<u32>,
    ) -> ApiPayload {
        ApiPayload::SearchAlbums(SearchPage {
            items: albums,
            next: next.map(str::to_owned),
            total,
        })
    }

    fn sample_artist(id: u64, name: &str) -> Artist {
        Artist {
            id,
            name: name.to_owned(),
            ..Default::default()
        }
    }

    fn fill_search(app: &mut App) {
        let now = Instant::now();
        app.search.on_text_changed("daft".into(), now);
        app.search.last_searched = Some("daft".into());
        app.search.tab = SearchKind::Albums;
        app.search.tracks = TabState {
            items: vec![sample_track(1, 100)],
            next: Some("tracks-next".into()),
            total: Some(1),
            loading: true,
            error: None,
            loaded: true,
        };
        app.search.albums = TabState {
            items: vec![sample_album(2, "Discovery")],
            next: None,
            total: Some(1),
            loading: false,
            error: Some("boom".into()),
            loaded: true,
        };
        app.search.artists = TabState {
            items: vec![sample_artist(3, "Band")],
            next: Some("artists-next".into()),
            total: None,
            loading: false,
            error: None,
            loaded: true,
        };
        app.search.playlists = TabState {
            items: vec![Playlist {
                uuid: "pl".into(),
                title: "List".into(),
                ..Default::default()
            }],
            next: None,
            total: Some(2),
            loading: true,
            error: None,
            loaded: true,
        };
    }

    fn assert_tab_default<T>(tab: &TabState<T>) {
        assert!(tab.items.is_empty());
        assert_eq!(tab.next, None);
        assert_eq!(tab.total, None);
        assert!(!tab.loading);
        assert_eq!(tab.error, None);
        assert!(!tab.loaded);
    }

    fn assert_search_cleared(app: &App) {
        assert_eq!(app.search.query, "");
        assert_eq!(app.search.tab, SearchKind::Tracks);
        assert!(!app.search.focused);
        assert_eq!(app.search.last_edit, None);
        assert_eq!(app.search.last_searched, None);
        assert_eq!(app.search_active, [None; 4]);
        assert!(!app.search_owned_ids_loading && !app.search_owned_ids_failed);
        assert_tab_default(&app.search.tracks);
        assert_tab_default(&app.search.albums);
        assert_tab_default(&app.search.artists);
        assert_tab_default(&app.search.playlists);
        assert!(
            app.pending
                .values()
                .all(|kind| !matches!(kind, PendingKind::Search { .. })),
            "search pending entries must be released"
        );
    }

    #[test]
    fn search_submit_and_debounce_dispatch_reset_tabs_and_apply_page() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app_with_config(&dir, signed_in_config());

        app.open_view(View::Search);
        assert_eq!(app.view, View::Search);
        assert!(app.search.focused, "entering Search requests focus");
        let _ = drain_search_preloads(&mut cmd_rx);

        // Too-short queries and debounce boundaries never dispatch.
        app.start_search(" a ".into());
        assert!(cmd_rx.try_recv().is_err());
        assert_eq!(app.search.last_searched, None);

        let t0 = Instant::now();
        app.search.on_text_changed("da".into(), t0);
        assert_eq!(
            app.search.pending_debounce(t0 + Duration::from_millis(349)),
            None
        );
        let due = app
            .search
            .pending_debounce(t0 + Duration::from_millis(350))
            .expect("due at 350ms");
        assert_eq!(due, "da");
        app.start_search(due);
        assert_eq!(app.search.last_searched.as_deref(), Some("da"));
        assert_eq!(app.search.last_edit, None);
        assert!(app.search.tracks.loading);
        let (req_id, req) = expect_api_request(&mut cmd_rx);
        assert!(matches!(
            req,
            ApiRequest::Search { kind: SearchKind::Tracks, ref query, next: None } if query == "da"
        ));
        assert!(matches!(
            app.pending.get(&req_id),
            Some(PendingKind::Search { kind: SearchKind::Tracks, query, append: false }) if query == "da"
        ));

        respond_ok(
            &mut app,
            req_id,
            search_tracks_page(
                vec![sample_track(11, 180), sample_track(22, 200)],
                Some("cursor-2"),
                Some(12),
            ),
        );
        assert!(app.search.tracks.loaded);
        assert!(!app.search.tracks.loading);
        assert_eq!(app.search.tracks.error, None);
        assert_eq!(app.search.tracks.items.len(), 2);
        assert_eq!(app.search.tracks.next.as_deref(), Some("cursor-2"));
        assert_eq!(app.search.tracks.total, Some(12));
        assert!(
            !app.pending.contains_key(&req_id),
            "pending id removed on response"
        );

        // Immediate submit trims and starts a fresh search, resetting tabs.
        app.search.query = "  daft punk  ".into();
        let submitted = app.search.submit_now().expect("valid submit");
        assert_eq!(submitted, "daft punk");
        app.start_search(submitted);
        assert_eq!(app.search.last_searched.as_deref(), Some("daft punk"));
        assert!(app.search.tracks.loading);
        assert!(!app.search.tracks.loaded);
        assert!(app.search.tracks.items.is_empty());
        assert_eq!(app.search.tracks.total, None);
        let (_submit_req, req) = expect_api_request(&mut cmd_rx);
        assert!(matches!(
            req,
            ApiRequest::Search { kind: SearchKind::Tracks, ref query, next: None } if query == "daft punk"
        ));
    }

    #[test]
    fn search_lazy_tabs_abandon_inactive_loads_and_load_on_selection() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app_with_config(&dir, signed_in_config());
        app.open_view(View::Search);
        let _ = drain_search_preloads(&mut cmd_rx);
        app.start_search("daft".into());
        let (tracks_req, _) = expect_api_request(&mut cmd_rx);
        assert!(app.search.tracks.loading);

        // Switching tabs while Tracks is loading abandons that request and
        // lazily requests the newly selected tab.
        app.select_search_tab(SearchKind::Albums);
        assert_eq!(app.search.tab, SearchKind::Albums);
        assert!(!app.search.tracks.loading && !app.search.tracks.loaded);
        let (albums_req, req) = expect_api_request(&mut cmd_rx);
        assert!(matches!(
            req,
            ApiRequest::Search { kind: SearchKind::Albums, ref query, next: None } if query == "daft"
        ));
        assert!(app.search.albums.loading);

        // A late response for a tab that is no longer active is ignored and
        // does not disturb the active tab's loading state.
        respond_ok(
            &mut app,
            tracks_req,
            search_tracks_page(vec![sample_track(1, 100)], Some("t2"), Some(1)),
        );
        assert!(
            !app.search.tracks.loaded && app.search.tracks.items.is_empty(),
            "response for an inactive tab must be ignored"
        );
        assert!(app.search.albums.loading);

        respond_ok(
            &mut app,
            albums_req,
            search_albums_page(vec![sample_album(5, "Discovery")], None, Some(1)),
        );
        assert!(app.search.albums.loaded && !app.search.albums.loading);
        assert_eq!(app.search.albums.items.len(), 1);
        assert_eq!(app.search.albums.total, Some(1));

        // Switching back lazily loads Tracks now that it is active again.
        app.select_search_tab(SearchKind::Tracks);
        assert!(app.search.tracks.loading);
        let (tracks_req2, req) = expect_api_request(&mut cmd_rx);
        assert!(matches!(
            req,
            ApiRequest::Search {
                kind: SearchKind::Tracks,
                ..
            }
        ));
        respond_ok(
            &mut app,
            tracks_req2,
            search_tracks_page(vec![sample_track(2, 180)], None, Some(1)),
        );
        assert!(app.search.tracks.loaded && app.search.tracks.items.len() == 1);

        // Already loaded tabs are not requested again.
        app.select_search_tab(SearchKind::Albums);
        assert!(cmd_rx.try_recv().is_err());
        app.select_search_tab(SearchKind::Tracks);
        assert!(cmd_rx.try_recv().is_err());

        // A failed lazy tab shows its error and waits for explicit Retry.
        app.select_search_tab(SearchKind::Artists);
        let (artists_req, _) = expect_api_request(&mut cmd_rx);
        respond_err(
            &mut app,
            artists_req,
            ApiError::Api {
                status: 500,
                message: "boom".into(),
            },
        );
        assert!(!app.search.artists.loading && !app.search.artists.loaded);
        assert_eq!(
            app.search.artists.error.as_deref(),
            Some(i18n::strings(app.lang).search_load_failed)
        );
        app.select_search_tab(SearchKind::Playlists);
        let (_playlists_req, _) = expect_api_request(&mut cmd_rx);
        app.select_search_tab(SearchKind::Artists);
        assert!(
            cmd_rx.try_recv().is_err(),
            "errored tab must not auto-request again on select"
        );

        app.retry_search_tab(SearchKind::Artists);
        assert!(app.search.artists.loading && app.search.artists.error.is_none());
        let (artists_retry, req) = expect_api_request(&mut cmd_rx);
        assert!(matches!(
            req,
            ApiRequest::Search { kind: SearchKind::Artists, ref query, next: None } if query == "daft"
        ));
        respond_ok(
            &mut app,
            artists_retry,
            ApiPayload::SearchArtists(SearchPage {
                items: vec![sample_artist(8, "Justice")],
                next: None,
                total: Some(1),
            }),
        );
        assert!(app.search.artists.loaded && app.search.artists.items.len() == 1);
    }

    #[test]
    fn search_stale_query_responses_are_ignored_without_clearing_newer_loading() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app_with_config(&dir, signed_in_config());
        app.open_view(View::Search);
        let _ = drain_search_preloads(&mut cmd_rx);

        app.start_search("daft".into());
        let (req1, _) = expect_api_request(&mut cmd_rx);
        app.start_search("justice".into());
        let (req2, _) = expect_api_request(&mut cmd_rx);
        app.start_search("muse".into());
        let (req3, _) = expect_api_request(&mut cmd_rx);
        assert!(app.search.tracks.loading);
        assert_eq!(app.search.last_searched.as_deref(), Some("muse"));

        // Stale error for the first query must not touch the newest request.
        respond_err(&mut app, req1, ApiError::Transport("timeout".into()));
        assert!(app.search.tracks.loading);
        assert_eq!(app.search.tracks.error, None);

        // Stale success for the second query is dropped entirely.
        respond_ok(
            &mut app,
            req2,
            search_tracks_page(vec![sample_track(9, 100)], None, Some(1)),
        );
        assert!(
            app.search.tracks.loading,
            "stale query response must not clear newer loading"
        );
        assert!(!app.search.tracks.loaded && app.search.tracks.items.is_empty());
        assert_eq!(app.search.tracks.total, None);

        // The current query's response applies.
        respond_ok(
            &mut app,
            req3,
            search_tracks_page(vec![sample_track(3, 200)], None, Some(1)),
        );
        assert!(app.search.tracks.loaded && !app.search.tracks.loading);
        assert_eq!(app.search.tracks.items.len(), 1);
        assert_eq!(app.search.tracks.items[0].id, 3);
        assert!(
            !app.pending.contains_key(&req1)
                && !app.pending.contains_key(&req2)
                && !app.pending.contains_key(&req3),
            "search pending ids are released as their responses arrive"
        );
    }

    #[test]
    fn search_pagination_appends_keeps_total_and_guards_duplicate_load_more() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app_with_config(&dir, signed_in_config());
        app.open_view(View::Search);
        let _ = drain_search_preloads(&mut cmd_rx);
        app.start_search("daft".into());
        let (first_req, _) = expect_api_request(&mut cmd_rx);
        respond_ok(
            &mut app,
            first_req,
            search_tracks_page(
                vec![sample_track(1, 100), sample_track(2, 120)],
                Some("/cursor/2"),
                Some(5),
            ),
        );

        app.load_more_search(SearchKind::Tracks);
        let (more_req, req) = expect_api_request(&mut cmd_rx);
        assert!(matches!(
            req,
            ApiRequest::Search {
                kind: SearchKind::Tracks,
                ref query,
                next: Some(ref next),
            } if query == "daft" && next == "/cursor/2"
        ));
        assert!(matches!(
            app.pending.get(&more_req),
            Some(PendingKind::Search { kind: SearchKind::Tracks, query, append: true }) if query == "daft"
        ));
        assert!(app.search.tracks.loading && app.search.tracks.loaded);
        assert_eq!(app.search.tracks.items.len(), 2);
        assert_eq!(app.search.tracks.next.as_deref(), Some("/cursor/2"));

        // Duplicate clicks while the continuation is in flight are ignored.
        app.load_more_search(SearchKind::Tracks);
        assert!(cmd_rx.try_recv().is_err());

        // Continuation pages omit `total`: the first-page total is preserved.
        respond_ok(
            &mut app,
            more_req,
            search_tracks_page(vec![sample_track(3, 140), sample_track(4, 160)], None, None),
        );
        let ids: Vec<u64> = app.search.tracks.items.iter().map(|t| t.id).collect();
        assert_eq!(ids, vec![1, 2, 3, 4]);
        assert_eq!(app.search.tracks.total, Some(5));
        assert_eq!(app.search.tracks.next, None);
        assert!(app.search.tracks.loaded && !app.search.tracks.loading);
        assert_eq!(app.search.tracks.error, None);

        // No further page: load_more is a no-op.
        app.load_more_search(SearchKind::Tracks);
        assert!(cmd_rx.try_recv().is_err());

        // Only the active tab can paginate.
        app.select_search_tab(SearchKind::Albums);
        let (_albums_req, _) = expect_api_request(&mut cmd_rx);
        app.load_more_search(SearchKind::Tracks);
        assert!(cmd_rx.try_recv().is_err());
    }

    #[test]
    fn search_errors_retry_and_dispatch_failure_settle_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app_with_config(&dir, signed_in_config());
        let strings = i18n::strings(app.lang).search_load_failed.to_owned();
        app.open_view(View::Search);
        let _ = drain_search_preloads(&mut cmd_rx);
        app.start_search("daft".into());
        let (req1, _) = expect_api_request(&mut cmd_rx);

        // Initial failure: error state, Retry reissues from scratch.
        respond_err(&mut app, req1, ApiError::Transport("offline".into()));
        assert!(!app.search.tracks.loading && !app.search.tracks.loaded);
        assert_eq!(app.search.tracks.error.as_deref(), Some(strings.as_str()));

        app.retry_search_tab(SearchKind::Tracks);
        assert!(app.search.tracks.loading && app.search.tracks.error.is_none());
        let (req2, _) = expect_api_request(&mut cmd_rx);
        respond_ok(
            &mut app,
            req2,
            search_tracks_page(vec![sample_track(1, 100)], Some("next-2"), Some(3)),
        );
        assert!(app.search.tracks.loaded);

        // Payload variant mismatch on a continuation surfaces the error and
        // keeps the loaded rows and saved cursor.
        app.load_more_search(SearchKind::Tracks);
        let (req3, _) = expect_api_request(&mut cmd_rx);
        respond_ok(
            &mut app,
            req3,
            search_albums_page(vec![sample_album(9, "Wrong")], None, Some(1)),
        );
        assert!(!app.search.tracks.loading);
        assert_eq!(app.search.tracks.error.as_deref(), Some(strings.as_str()));
        assert!(app.search.tracks.loaded && app.search.tracks.items.len() == 1);
        assert_eq!(app.search.tracks.next.as_deref(), Some("next-2"));

        // Retry resumes the continuation with the saved cursor (append).
        app.retry_search_tab(SearchKind::Tracks);
        assert!(app.search.tracks.loading && app.search.tracks.error.is_none());
        let (req4, req) = expect_api_request(&mut cmd_rx);
        assert!(matches!(
            req,
            ApiRequest::Search {
                kind: SearchKind::Tracks,
                next: Some(ref next),
                ..
            } if next == "next-2"
        ));
        assert!(matches!(
            app.pending.get(&req4),
            Some(PendingKind::Search {
                kind: SearchKind::Tracks,
                append: true,
                ..
            })
        ));
        respond_ok(
            &mut app,
            req4,
            search_tracks_page(vec![sample_track(2, 120), sample_track(3, 140)], None, None),
        );
        assert_eq!(app.search.tracks.items.len(), 3);
        assert_eq!(app.search.tracks.total, Some(3));
        assert_eq!(app.search.tracks.next, None);
        assert_eq!(app.search.tracks.error, None);
        assert!(!app.search.tracks.loading && app.search.tracks.loaded);

        // Dispatch failure when the worker channel is closed must not leave a
        // spinner or a stale pending entry, for initial loads and load-more.
        let dir2 = tempfile::tempdir().unwrap();
        let (mut app2, cmd_rx2) = test_app_with_config(&dir2, signed_in_config());
        drop(cmd_rx2);
        app2.open_view(View::Search);
        app2.start_search("daft".into());
        assert!(!app2.search.tracks.loading && !app2.search.tracks.loaded);
        assert_eq!(app2.search.tracks.error.as_deref(), Some(strings.as_str()));
        assert!(app2.pending.is_empty());
        app2.retry_search_tab(SearchKind::Tracks);
        assert!(!app2.search.tracks.loading);
        assert_eq!(app2.search.tracks.error.as_deref(), Some(strings.as_str()));
        assert!(app2.pending.is_empty());

        app2.search.tracks = TabState {
            items: vec![sample_track(1, 100)],
            next: Some("next-2".into()),
            total: Some(2),
            loading: false,
            error: None,
            loaded: true,
        };
        app2.load_more_search(SearchKind::Tracks);
        assert!(!app2.search.tracks.loading);
        assert_eq!(app2.search.tracks.error.as_deref(), Some(strings.as_str()));
        assert!(app2.search.tracks.loaded);
        assert_eq!(app2.search.tracks.items.len(), 1);
        assert_eq!(app2.search.tracks.next.as_deref(), Some("next-2"));
        assert!(app2.pending.is_empty());
    }

    #[test]
    fn search_clear_results_and_session_end_clear_search_state() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _cmd_rx) = test_app_with_config(&dir, signed_in_config());

        // clear_search_results resets tabs, last_searched and active request
        // ids, keeps the typed query, active tab and focus flag.
        fill_search(&mut app);
        app.search_active[0] = Some(77);
        app.clear_search_results();
        assert_eq!(app.search_active, [None; 4]);
        assert_tab_default(&app.search.tracks);
        assert_tab_default(&app.search.albums);
        assert_tab_default(&app.search.artists);
        assert_tab_default(&app.search.playlists);
        assert_eq!(app.search.last_searched, None);
        assert_eq!(app.search.query, "daft");
        assert_eq!(app.search.tab, SearchKind::Albums);
        assert!(app.search.focused);

        // Sign-out clears the whole search state.
        fill_search(&mut app);
        app.sign_out();
        assert_search_cleared(&app);

        // Session expiry clears it as well (including pending search ids).
        let dir2 = tempfile::tempdir().unwrap();
        let (mut app2, _cmd_rx2) = test_app_with_config(&dir2, signed_in_config());
        fill_search(&mut app2);
        app2.pending.insert(
            999,
            PendingKind::Search {
                kind: SearchKind::Tracks,
                query: "daft".into(),
                append: false,
            },
        );
        app2.handle_api_event(ApiEvent::SessionExpired {
            session_generation: 1,
            detail: "invalid_grant".into(),
        });
        assert_search_cleared(&app2);

        // A fresh login must not expose the previous account's search state.
        fill_search(&mut app2);
        app2.pending.insert(
            1000,
            PendingKind::Search {
                kind: SearchKind::Albums,
                query: "daft".into(),
                append: true,
            },
        );
        app2.begin_login();
        let attempt = app2.login_attempt.expect("login attempt");
        app2.handle_api_event(ApiEvent::TokensUpdated {
            session_generation: 2,
            login_attempt: Some(attempt),
            update: login_token_update("new-access", "new-refresh"),
        });
        app2.handle_api_event(ApiEvent::LoginFinished {
            attempt_id: attempt,
            result: Ok(()),
        });
        wait_for_login_result(&mut app2);
        assert!(app2.signed_in());
        assert_search_cleared(&app2);
    }

    #[test]
    fn search_shortcut_opens_and_focuses_only_for_usable_session() {
        // Signed out: Ctrl+F is ignored and never hijacks the Login screen.
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _rx) = test_app(&dir);
        assert!(!app.handle_search_shortcut(true));
        assert_eq!(app.view, View::Home);
        assert!(!app.search.focused);
        assert!(app.nav_stack.is_empty());

        // Signed in with a usable session: Ctrl+F opens Search with focus.
        let dir2 = tempfile::tempdir().unwrap();
        let (mut app2, _rx2) = test_app_with_config(&dir2, signed_in_config());
        assert!(!app2.handle_search_shortcut(false));
        assert_eq!(app2.view, View::Home);
        assert!(!app2.search.focused);

        assert!(app2.handle_search_shortcut(true));
        assert_eq!(app2.view, View::Search);
        assert_eq!(app2.nav_stack, vec![View::Home]);
        assert!(app2.search.focused);

        // Pressing Ctrl+F again on Search does not grow history.
        assert!(app2.handle_search_shortcut(true));
        assert_eq!(app2.nav_stack, vec![View::Home]);
        assert!(app2.search.focused);

        // Leaving Search clears the focus flag; returning requests focus again.
        app2.open_view(View::Home);
        assert!(!app2.search.focused);
        app2.open_view(View::Search);
        assert!(app2.search.focused);
        app2.back();
        assert_eq!(app2.view, View::Home);
        assert!(!app2.search.focused);
    }

    #[test]
    fn worker_disconnect_and_session_gate_settle_or_ignore_search_loads() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_playback_env(&dir, signed_in_config());
        env.app.open_view(View::Search);
        let mut preloads = Vec::new();
        while let Ok(WorkerCmd::Request { req, .. }) = env.api_cmds.try_recv() {
            preloads.push(req);
        }
        assert!(
            preloads
                .iter()
                .any(|req| matches!(req, ApiRequest::FavoriteTracks))
                && preloads
                    .iter()
                    .any(|req| matches!(req, ApiRequest::OwnedPlaylistIds)),
            "entering Search preloads membership and ownership: {preloads:?}"
        );
        env.app.start_search("daft".into());
        let _ = expect_api_request(&mut env.api_cmds);
        assert!(env.app.search.tracks.loading);

        drop(env.api_tx);
        env.app.drain_api_events();
        let strings = i18n::strings(env.app.lang);
        assert!(!env.app.search.tracks.loading, "loading must not hang");
        assert!(!env.app.search.tracks.loaded);
        assert_eq!(
            env.app.search.tracks.error.as_deref(),
            Some(strings.search_load_failed)
        );
        assert!(env.app.pending.is_empty());

        // Retry still works through the live command channel.
        env.app.retry_search_tab(SearchKind::Tracks);
        assert!(env.app.search.tracks.loading && env.app.search.tracks.error.is_none());
        let (req_id, _) = expect_api_request(&mut env.api_cmds);
        respond_ok(
            &mut env.app,
            req_id,
            search_tracks_page(vec![sample_track(1, 100)], None, Some(1)),
        );
        assert!(env.app.search.tracks.loaded && env.app.search.tracks.items.len() == 1);

        // A response carrying a discarded session generation is ignored.
        let dir2 = tempfile::tempdir().unwrap();
        let (mut app2, mut cmd_rx2) = test_app_with_config(&dir2, signed_in_config());
        app2.open_view(View::Search);
        let _ = drain_search_preloads(&mut cmd_rx2);
        app2.start_search("daft".into());
        let (stale_id, _) = expect_api_request(&mut cmd_rx2);
        app2.handle_api_event(ApiEvent::Response {
            id: stale_id,
            session_generation: 99,
            result: Ok(search_tracks_page(
                vec![sample_track(1, 100)],
                None,
                Some(1),
            )),
        });
        assert!(
            app2.search.tracks.loading,
            "stale generation must not apply"
        );
        assert!(!app2.search.tracks.loaded);
        assert!(
            !app2.pending.contains_key(&stale_id),
            "pending id is still released"
        );
    }

    // ---------------------------------------------------------------------
    // CodeRabbit PR #10 fix round 1 tests
    // ---------------------------------------------------------------------

    fn drain_search_preloads(
        cmd_rx: &mut tokio::sync::mpsc::UnboundedReceiver<WorkerCmd>,
    ) -> Vec<(RequestId, ApiRequest)> {
        let mut out = Vec::new();
        while let Ok(WorkerCmd::Request { id, req }) = cmd_rx.try_recv() {
            out.push((id, req));
        }
        out
    }

    #[test]
    fn search_superseded_same_tab_request_ids_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app_with_config(&dir, signed_in_config());
        app.open_view(View::Search);
        let _ = drain_search_preloads(&mut cmd_rx);

        // Original Tracks request -> switch away -> return: a second Tracks
        // request is dispatched while the first is still in flight.
        app.start_search("daft".into());
        let (old_req, _) = expect_api_request(&mut cmd_rx);
        assert!(matches!(
            app.pending.get(&old_req),
            Some(PendingKind::Search {
                kind: SearchKind::Tracks,
                ..
            })
        ));
        app.select_search_tab(SearchKind::Albums);
        let (albums_req, _) = expect_api_request(&mut cmd_rx);
        app.select_search_tab(SearchKind::Tracks);
        let (new_req, _) = expect_api_request(&mut cmd_rx);
        assert_ne!(old_req, new_req);
        assert!(app.search.tracks.loading);

        // The superseded request's error must not settle the replacement.
        respond_err(&mut app, old_req, ApiError::Transport("timeout".into()));
        assert!(
            app.search.tracks.loading,
            "superseded error must not clear newer loading"
        );
        assert_eq!(app.search.tracks.error, None);
        assert!(!app.search.tracks.loaded);
        assert!(app.pending.contains_key(&new_req));
        assert!(
            !app.pending.contains_key(&old_req),
            "pending id is still cleaned up for superseded responses"
        );

        // The current request's success applies; the abandoned Albums
        // response arriving later is ignored.
        respond_ok(
            &mut app,
            new_req,
            search_tracks_page(vec![sample_track(21, 100)], None, Some(1)),
        );
        assert!(app.search.tracks.loaded && !app.search.tracks.loading);
        assert_eq!(app.search.tracks.items.len(), 1);
        assert_eq!(app.search.tracks.items[0].id, 21);
        assert!(!app.pending.contains_key(&new_req));
        respond_ok(
            &mut app,
            albums_req,
            search_albums_page(vec![sample_album(9, "Late")], None, Some(1)),
        );
        assert!(app.search.albums.items.is_empty() && !app.search.albums.loaded);

        // A superseded first-page success arriving while a newer continuation
        // is loading must not replace the rows or clear its loading flag.
        app.start_search("justice".into());
        let (abandoned_first, _) = expect_api_request(&mut cmd_rx);
        app.select_search_tab(SearchKind::Albums);
        let (_albums_req2, _) = expect_api_request(&mut cmd_rx);
        app.select_search_tab(SearchKind::Tracks);
        let (fresh_first, _) = expect_api_request(&mut cmd_rx);
        respond_ok(
            &mut app,
            fresh_first,
            search_tracks_page(
                vec![sample_track(1, 100), sample_track(2, 110)],
                Some("cursor-2"),
                Some(5),
            ),
        );
        app.load_more_search(SearchKind::Tracks);
        let (continuation_req, _) = expect_api_request(&mut cmd_rx);
        respond_ok(
            &mut app,
            abandoned_first,
            search_tracks_page(vec![sample_track(99, 100)], None, Some(1)),
        );
        assert!(
            app.search.tracks.loading,
            "superseded first page must not clear continuation loading"
        );
        let ids: Vec<u64> = app.search.tracks.items.iter().map(|t| t.id).collect();
        assert_eq!(ids, vec![1, 2]);
        assert_eq!(app.search.tracks.total, Some(5));
        assert_eq!(app.search.tracks.next.as_deref(), Some("cursor-2"));
        respond_ok(
            &mut app,
            continuation_req,
            search_tracks_page(vec![sample_track(3, 120)], None, None),
        );
        let ids: Vec<u64> = app.search.tracks.items.iter().map(|t| t.id).collect();
        assert_eq!(ids, vec![1, 2, 3]);
        assert!(!app.search.tracks.loading && app.search.tracks.loaded);
    }

    #[test]
    fn search_tab_switch_preserves_completed_pages_when_abandoning_continuation() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app_with_config(&dir, signed_in_config());
        app.open_view(View::Search);
        let _ = drain_search_preloads(&mut cmd_rx);

        app.start_search("daft".into());
        let (page1_req, _) = expect_api_request(&mut cmd_rx);
        respond_ok(
            &mut app,
            page1_req,
            search_tracks_page(
                vec![sample_track(1, 100), sample_track(2, 110)],
                Some("/cursor/2"),
                Some(5),
            ),
        );
        app.load_more_search(SearchKind::Tracks);
        let (more_req, _) = expect_api_request(&mut cmd_rx);
        assert!(app.search.tracks.loading);

        // Leaving Tracks abandons only the pending continuation: completed
        // rows, total and next cursor stay available.
        app.select_search_tab(SearchKind::Albums);
        assert_eq!(app.search.tab, SearchKind::Albums);
        assert!(!app.search.tracks.loading);
        assert!(app.search.tracks.loaded);
        let ids: Vec<u64> = app.search.tracks.items.iter().map(|t| t.id).collect();
        assert_eq!(ids, vec![1, 2]);
        assert_eq!(app.search.tracks.total, Some(5));
        assert_eq!(app.search.tracks.next.as_deref(), Some("/cursor/2"));
        let (_albums_req, _) = expect_api_request(&mut cmd_rx);
        assert!(app.search.albums.loading);

        // The late continuation response is ignored (inactive tab and
        // superseded request id).
        respond_ok(
            &mut app,
            more_req,
            search_tracks_page(vec![sample_track(3, 130)], None, None),
        );
        assert_eq!(app.search.tracks.items.len(), 2);
        assert_eq!(app.search.tracks.total, Some(5));
        assert_eq!(app.search.tracks.next.as_deref(), Some("/cursor/2"));

        // Returning to Tracks keeps the rows and does not refetch page one.
        app.select_search_tab(SearchKind::Tracks);
        assert!(
            cmd_rx.try_recv().is_err(),
            "loaded Tracks must not refetch page one"
        );
        assert!(app.search.tracks.loaded);
        assert_eq!(app.search.tracks.items.len(), 2);
        assert_eq!(app.search.tracks.next.as_deref(), Some("/cursor/2"));

        // Pagination resumes from the preserved cursor.
        app.load_more_search(SearchKind::Tracks);
        let (resume_req, req) = expect_api_request(&mut cmd_rx);
        assert!(matches!(
            req,
            ApiRequest::Search {
                kind: SearchKind::Tracks,
                next: Some(ref next),
                ..
            } if next == "/cursor/2"
        ));
        respond_ok(
            &mut app,
            resume_req,
            search_tracks_page(vec![sample_track(3, 130)], None, None),
        );
        let ids: Vec<u64> = app.search.tracks.items.iter().map(|t| t.id).collect();
        assert_eq!(ids, vec![1, 2, 3]);
        assert_eq!(app.search.tracks.total, Some(5));
        assert_eq!(app.search.tracks.next, None);

        // Abandoning an initial load (no completed rows) still re-requests on
        // return, and the abandoned response is ignored by request id.
        app.start_search("muse".into());
        let (tracks_initial, _) = expect_api_request(&mut cmd_rx);
        app.select_search_tab(SearchKind::Artists);
        assert!(!app.search.tracks.loading && !app.search.tracks.loaded);
        let (_artists_req, _) = expect_api_request(&mut cmd_rx);
        app.select_search_tab(SearchKind::Tracks);
        assert!(app.search.tracks.loading);
        let (fresh_req, req) = expect_api_request(&mut cmd_rx);
        assert!(matches!(
            req,
            ApiRequest::Search { kind: SearchKind::Tracks, ref query, next: None } if query == "muse"
        ));
        respond_err(&mut app, tracks_initial, ApiError::Transport("late".into()));
        assert!(app.search.tracks.loading && app.search.tracks.error.is_none());
        respond_ok(
            &mut app,
            fresh_req,
            search_tracks_page(vec![sample_track(9, 90)], None, Some(1)),
        );
        assert!(app.search.tracks.loaded && app.search.tracks.items.len() == 1);
    }

    #[test]
    fn search_entry_preloads_membership_and_ownership_state() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app_with_config(&dir, signed_in_config());
        assert!(app.library.owned_ids.is_empty());

        app.open_view(View::Search);
        let preloads = drain_search_preloads(&mut cmd_rx);
        assert_eq!(
            preloads.len(),
            4,
            "Search entry must load 3 membership sets + ownership ids: {preloads:?}"
        );
        let find = |pred: &dyn Fn(&ApiRequest) -> bool| {
            preloads
                .iter()
                .find(|(_, req)| pred(req))
                .map(|(id, _)| *id)
                .expect("expected preload request")
        };
        let fav_tracks = find(&|req| matches!(req, ApiRequest::FavoriteTracks));
        let fav_albums = find(&|req| matches!(req, ApiRequest::FavoriteAlbums));
        let fav_artists = find(&|req| matches!(req, ApiRequest::FavoriteArtists));
        let ownership = find(&|req| matches!(req, ApiRequest::OwnedPlaylistIds));
        assert!(matches!(
            app.pending.get(&ownership),
            Some(PendingKind::SearchOwnedPlaylistIds)
        ));

        // Re-entering Search (or a render frame) never duplicates in-flight
        // preloads.
        app.open_view(View::Search);
        assert!(cmd_rx.try_recv().is_err(), "preloads must not duplicate");

        respond_ok(&mut app, fav_tracks, fav_tracks_with_members(vec![], &[7]));
        respond_ok(&mut app, fav_albums, fav_albums_with_members(vec![], &[8]));
        respond_ok(
            &mut app,
            fav_artists,
            fav_artists_with_members(vec![], &[9]),
        );
        assert!(app.library.loaded[0] && app.library.loaded[1] && app.library.loaded[2]);
        assert!(app.is_track_favorite(7));
        assert!(app.is_album_favorite(8));
        assert!(app.is_artist_followed(9));

        respond_ok(
            &mut app,
            ownership,
            ApiPayload::OwnedPlaylistIds(HashSet::from(["owned-pl".to_owned()])),
        );
        assert!(app.library.owned_ids_loaded);
        assert!(app.library.owned_ids.contains("owned-pl"));
    }

    #[test]
    fn search_ownership_failure_is_retryable_without_looping() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app_with_config(&dir, signed_in_config());
        app.open_view(View::Search);
        let preloads = drain_search_preloads(&mut cmd_rx);
        let ownership = preloads
            .iter()
            .find(|(_, req)| matches!(req, ApiRequest::OwnedPlaylistIds))
            .map(|(id, _)| *id)
            .expect("ownership request");
        respond_err(
            &mut app,
            ownership,
            ApiError::Api {
                status: 500,
                message: "boom".into(),
            },
        );
        assert!(app.search_ownership_failed());
        assert!(!app.library.owned_ids_loaded);
        assert!(!app.search_ownership_loading());

        // Repeated ensure calls do not loop requests after a failure.
        app.ensure_search_ownership();
        app.ensure_search_ownership();
        while cmd_rx.try_recv().is_ok() {}
        app.ensure_search_ownership();
        assert!(cmd_rx.try_recv().is_err());

        // Retry reissues the dedicated ownership request.
        app.retry_search_ownership();
        let (retry_id, req) = expect_api_request(&mut cmd_rx);
        assert!(matches!(req, ApiRequest::OwnedPlaylistIds));
        assert!(matches!(
            app.pending.get(&retry_id),
            Some(PendingKind::SearchOwnedPlaylistIds)
        ));
        assert!(app.search_ownership_loading());
        respond_ok(
            &mut app,
            retry_id,
            ApiPayload::OwnedPlaylistIds(HashSet::from(["owned-pl".to_owned()])),
        );
        assert!(!app.search_ownership_failed() && !app.search_ownership_loading());
        assert!(app.library.owned_ids_loaded);
    }

    #[test]
    fn search_continuation_refusal_400_stays_online_and_retryable() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_playback_env(&dir, signed_in_config());
        env.app.open_view(View::Search);
        while env.api_cmds.try_recv().is_ok() {}
        env.app.start_search("daft".into());
        let (first_id, _) = expect_api_request(&mut env.api_cmds);
        respond_ok(
            &mut env.app,
            first_id,
            search_tracks_page(vec![sample_track(1, 100)], Some("/cursor/2"), Some(3)),
        );
        env.app.load_more_search(SearchKind::Tracks);
        let (more_id, _) = expect_api_request(&mut env.api_cmds);
        respond_err(
            &mut env.app,
            more_id,
            ApiError::Api {
                status: 400,
                message: "refusing authenticated continuation outside the configured API origin: https://evil.example".into(),
            },
        );
        let strings = i18n::strings(env.app.lang);
        assert!(
            !env.app.offline,
            "link refusal must not mark the app offline"
        );
        assert!(
            !env.app.session_reconnecting,
            "link refusal must not enter reconnect-pending"
        );
        assert!(env.app.session_usable(), "signed-in shell stays usable");
        assert!(env.app.signed_in());
        assert_eq!(
            env.app.search.tracks.error.as_deref(),
            Some(strings.search_load_failed)
        );
        assert!(env.app.search.tracks.loaded && !env.app.search.tracks.loading);
        assert_eq!(env.app.search.tracks.items.len(), 1);
        assert_eq!(env.app.search.tracks.next.as_deref(), Some("/cursor/2"));

        // Retry works and appends the continuation.
        env.app.retry_search_tab(SearchKind::Tracks);
        let (retry_id, req) = expect_api_request(&mut env.api_cmds);
        assert!(matches!(
            req,
            ApiRequest::Search {
                kind: SearchKind::Tracks,
                next: Some(ref next),
                ..
            } if next == "/cursor/2"
        ));
        respond_ok(
            &mut env.app,
            retry_id,
            search_tracks_page(vec![sample_track(2, 120)], None, None),
        );
        assert_eq!(env.app.search.tracks.items.len(), 2);
        assert_eq!(env.app.search.tracks.error, None);

        // A rejected continuation link is a definitive failure, never an
        // outcome-unknown mutation.
        assert!(!mutation_outcome_unknown(&ApiError::Api {
            status: 400,
            message: "refusing authenticated continuation outside the configured API origin".into(),
        }));
    }

    #[test]
    fn search_playlist_activation_requires_ownership_before_classifying() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app_with_config(&dir, signed_in_config());
        let owned = Playlist {
            uuid: "owned-pl".to_owned(),
            title: "My Mix".to_owned(),
            playlist_type: Some("USER".to_owned()),
            ..Default::default()
        };
        let other = Playlist {
            uuid: "other-pl".to_owned(),
            title: "Someone Else".to_owned(),
            playlist_type: Some("USER".to_owned()),
            ..Default::default()
        };

        app.open_view(View::Search);
        let preloads = drain_search_preloads(&mut cmd_rx);
        let ownership = preloads
            .iter()
            .find(|(_, req)| matches!(req, ApiRequest::OwnedPlaylistIds))
            .map(|(id, _)| *id)
            .expect("ownership request must be dispatched on Search entry");

        // Before ownership is known, activation cannot commit a wrong kind.
        assert!(!app.open_search_playlist(&owned));
        assert_eq!(app.view, View::Search);
        assert!(app.library.owned_ids.is_empty());

        respond_ok(
            &mut app,
            ownership,
            ApiPayload::OwnedPlaylistIds(HashSet::from(["owned-pl".to_owned()])),
        );

        // Owned playlist with playlistType USER is classified as Yours.
        assert!(app.open_search_playlist(&owned));
        assert_eq!(
            app.view,
            View::Playlist {
                uuid: "owned-pl".into(),
                kind: PlaylistKind::Yours,
                title: "My Mix".into(),
            }
        );
        app.back();
        assert_eq!(app.view, View::Search);
        // A non-owned USER playlist stays User.
        assert!(app.open_search_playlist(&other));
        assert_eq!(
            app.view,
            View::Playlist {
                uuid: "other-pl".into(),
                kind: PlaylistKind::User,
                title: "Someone Else".into(),
            }
        );
    }

    // ---------------------------------------------------------------------
    // CodeRabbit PR #10 fix round 2 (bounded final)
    // ---------------------------------------------------------------------

    #[test]
    fn search_stale_transport_does_not_change_connectivity_or_reconnect() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = signed_in_config();
        cfg.expires_at = Some((Utc::now() + TimeDelta::seconds(61)).to_rfc3339());
        let (mut app, mut cmd_rx) = test_app_with_config(&dir, cfg);
        assert!(app.session_usable());
        app.open_view(View::Search);
        let _ = drain_search_preloads(&mut cmd_rx);

        app.start_search("daft".into());
        let (stale_req, _) = expect_api_request(&mut cmd_rx);
        app.select_search_tab(SearchKind::Albums);
        let (_albums_req, _) = expect_api_request(&mut cmd_rx);
        app.select_search_tab(SearchKind::Tracks);
        let (fresh_req, _) = expect_api_request(&mut cmd_rx);
        respond_ok(
            &mut app,
            fresh_req,
            search_tracks_page(vec![sample_track(1, 100)], None, Some(1)),
        );
        assert!(!app.offline);

        // Abandoned request returns Transport after the newer request succeeded.
        respond_err(&mut app, stale_req, ApiError::Transport("timeout".into()));
        assert!(
            !app.offline,
            "abandoned Transport must not mark the app offline"
        );
        assert!(!app.session_reconnecting);
        assert!(app.session_active && app.session_usable());
        assert!(app.search.tracks.loaded && app.search.tracks.error.is_none());
        assert!(!app.pending.contains_key(&stale_req));

        // At/past the cached-token refresh boundary the stale failure must
        // still not move the shell into reconnect-pending.
        app.config.expires_at = Some((Utc::now() - TimeDelta::seconds(1)).to_rfc3339());
        assert!(app.poll_session_expiry().is_none());
        assert!(!app.session_reconnecting);
        assert!(app.session_active);
        assert!(app.session_usable());

        // Active request Transport still marks offline as before.
        app.config.expires_at = Some((Utc::now() + TimeDelta::seconds(61)).to_rfc3339());
        app.start_search("justice".into());
        let (active_req, _) = expect_api_request(&mut cmd_rx);
        respond_err(&mut app, active_req, ApiError::Transport("down".into()));
        assert!(app.offline, "active Transport marks offline");
        assert!(app.session_usable(), "still outside the refresh boundary");

        // A superseded success must not clear offline either.
        app.start_search("alpha".into());
        let (old_success, _) = expect_api_request(&mut cmd_rx);
        app.start_search("beta".into());
        let (new_active, _) = expect_api_request(&mut cmd_rx);
        respond_ok(
            &mut app,
            old_success,
            search_tracks_page(vec![sample_track(9, 90)], None, Some(1)),
        );
        assert!(app.offline, "superseded success must not clear offline");
        assert!(
            app.search.tracks.loading,
            "superseded success must not settle the newer request"
        );
        respond_err(
            &mut app,
            new_active,
            ApiError::Transport("still down".into()),
        );
        assert!(app.offline);
        assert_eq!(
            app.search.tracks.error.as_deref(),
            Some(i18n::strings(app.lang).search_load_failed)
        );
    }

    #[test]
    fn ownership_snapshots_keep_only_latest_request() {
        // Case A: Search ownership id1 issued first, Library ownership id2
        // issued second; older completes first, then newer.
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app_with_config(&dir, signed_in_config());
        app.open_view(View::Search);
        let preloads = drain_search_preloads(&mut cmd_rx);
        let search_owned = preloads
            .iter()
            .find(|(_, req)| matches!(req, ApiRequest::OwnedPlaylistIds))
            .map(|(id, _)| *id)
            .expect("search ownership request");

        app.load_library_tab(LibraryTab::Playlists);
        let (first_lib, first_req) = expect_api_request(&mut cmd_rx);
        let (second_lib, second_req) = expect_api_request(&mut cmd_rx);
        let (user_playlists, library_owned) = match (&first_req, &second_req) {
            (ApiRequest::UserPlaylists, ApiRequest::OwnedPlaylistIds) => (first_lib, second_lib),
            (ApiRequest::OwnedPlaylistIds, ApiRequest::UserPlaylists) => (second_lib, first_lib),
            other => panic!("unexpected Playlists load requests: {other:?}"),
        };
        assert_ne!(search_owned, library_owned);

        // Stale (older) Search success must not publish its snapshot.
        respond_ok(
            &mut app,
            search_owned,
            ApiPayload::OwnedPlaylistIds(HashSet::from(["old".to_owned()])),
        );
        assert!(
            !app.library.owned_ids_loaded,
            "stale ownership snapshot must not become authoritative"
        );
        assert!(app.library.owned_ids.is_empty());
        assert!(!app.search_ownership_failed());
        // ensure_search_ownership must defer while the newer Library request
        // is still pending.
        app.ensure_search_ownership();
        assert!(
            cmd_rx.try_recv().is_err(),
            "must not start a third ownership request while latest is pending"
        );

        // Newer Library success publishes the new snapshot.
        respond_ok(
            &mut app,
            library_owned,
            ApiPayload::OwnedPlaylistIds(HashSet::from(["new".to_owned()])),
        );
        assert!(app.library.owned_ids_loaded);
        assert!(app.library.owned_ids.contains("new") && !app.library.owned_ids.contains("old"));
        // Task 12 Playlists load finishes coherently once both requests settle.
        respond_ok(&mut app, user_playlists, ApiPayload::Playlists(vec![]));
        assert!(!app.library.loading[3] && app.library.loaded[3]);

        // Case B: newer completes first, then older stale success arrives.
        let dir2 = tempfile::tempdir().unwrap();
        let (mut app2, mut cmd_rx2) = test_app_with_config(&dir2, signed_in_config());
        app2.open_view(View::Search);
        let preloads = drain_search_preloads(&mut cmd_rx2);
        let search_owned2 = preloads
            .iter()
            .find(|(_, req)| matches!(req, ApiRequest::OwnedPlaylistIds))
            .unwrap()
            .0;
        app2.load_library_tab(LibraryTab::Playlists);
        let (_user2, _) = expect_api_request(&mut cmd_rx2);
        let (library_owned2, _) = expect_api_request(&mut cmd_rx2);
        respond_ok(
            &mut app2,
            library_owned2,
            ApiPayload::OwnedPlaylistIds(HashSet::from(["fresh".to_owned()])),
        );
        assert!(app2.library.owned_ids_loaded);
        respond_ok(
            &mut app2,
            search_owned2,
            ApiPayload::OwnedPlaylistIds(HashSet::from(["stale".to_owned()])),
        );
        assert!(
            app2.library.owned_ids.contains("fresh") && !app2.library.owned_ids.contains("stale")
        );
        assert!(!app2.search_ownership_failed());

        // Case C: stale failure must not overwrite newer status or offline.
        let dir3 = tempfile::tempdir().unwrap();
        let (mut app3, mut cmd_rx3) = test_app_with_config(&dir3, signed_in_config());
        app3.open_view(View::Search);
        let preloads = drain_search_preloads(&mut cmd_rx3);
        let search_owned3 = preloads
            .iter()
            .find(|(_, req)| matches!(req, ApiRequest::OwnedPlaylistIds))
            .unwrap()
            .0;
        app3.load_library_tab(LibraryTab::Playlists);
        let (_user3, _) = expect_api_request(&mut cmd_rx3);
        let (library_owned3, _) = expect_api_request(&mut cmd_rx3);
        respond_ok(
            &mut app3,
            library_owned3,
            ApiPayload::OwnedPlaylistIds(HashSet::from(["fresh".to_owned()])),
        );
        respond_err(
            &mut app3,
            search_owned3,
            ApiError::Transport("stale failure".into()),
        );
        assert!(app3.library.owned_ids_loaded && app3.library.owned_ids.contains("fresh"));
        assert!(
            !app3.search_ownership_failed(),
            "stale failure must not mark ownership failed"
        );
        assert!(
            !app3.offline,
            "stale ownership failure must not mark offline"
        );

        // Case D: Library-first then Search-second defers while Library's
        // ownership request is pending; after Library failure, Search's own
        // request recovers.
        let dir4 = tempfile::tempdir().unwrap();
        let (mut app4, mut cmd_rx4) = test_app_with_config(&dir4, signed_in_config());
        app4.load_library_tab(LibraryTab::Playlists);
        let (first4, first4_req) = expect_api_request(&mut cmd_rx4);
        let (second4, second4_req) = expect_api_request(&mut cmd_rx4);
        let (user4, library_owned4) = match (&first4_req, &second4_req) {
            (ApiRequest::UserPlaylists, ApiRequest::OwnedPlaylistIds) => (first4, second4),
            (ApiRequest::OwnedPlaylistIds, ApiRequest::UserPlaylists) => (second4, first4),
            other => panic!("unexpected Playlists load requests: {other:?}"),
        };
        app4.open_view(View::Search);
        let preloads4 = drain_search_preloads(&mut cmd_rx4);
        assert!(
            preloads4
                .iter()
                .all(|(_, req)| !matches!(req, ApiRequest::OwnedPlaylistIds)),
            "Search must defer to pending Library ownership request: {preloads4:?}"
        );
        app4.ensure_search_ownership();
        assert!(cmd_rx4.try_recv().is_err());
        respond_err(
            &mut app4,
            library_owned4,
            ApiError::Api {
                status: 500,
                message: "boom".into(),
            },
        );
        assert!(!app4.library.owned_ids_loaded);
        app4.ensure_search_ownership();
        let (search_owned4, req) = expect_api_request(&mut cmd_rx4);
        assert!(matches!(req, ApiRequest::OwnedPlaylistIds));
        assert!(matches!(
            app4.pending.get(&search_owned4),
            Some(PendingKind::SearchOwnedPlaylistIds)
        ));
        respond_ok(
            &mut app4,
            search_owned4,
            ApiPayload::OwnedPlaylistIds(HashSet::from(["recovered".to_owned()])),
        );
        assert!(app4.library.owned_ids_loaded && app4.library.owned_ids.contains("recovered"));
        respond_ok(&mut app4, user4, ApiPayload::Playlists(vec![]));
        assert!(!app4.library.loading[3]);
    }

    // ---------------------------------------------------------------------
    // Task 14: album/artist detail views, radio and toasts
    // ---------------------------------------------------------------------

    /// Marks all Home sections loaded (empty) so navigating Home in tests
    /// focused on other views never queues mix requests.
    fn mark_home_loaded(app: &mut App) {
        app.home = HomeState {
            daily: LoadState {
                data: Some(Vec::new()),
                loading: false,
                error: None,
            },
            discovery: LoadState {
                data: Some(Vec::new()),
                loading: false,
                error: None,
            },
            new_releases: LoadState {
                data: Some(Vec::new()),
                loading: false,
                error: None,
            },
        };
    }

    /// Asserts the worker channel carries no login/sign-out control command;
    /// Home mix requests triggered by entering the signed-in Home view are the
    /// only commands these tests tolerate.
    fn assert_no_login_or_signout_cmd(rx: &mut tokio::sync::mpsc::UnboundedReceiver<WorkerCmd>) {
        while let Ok(cmd) = rx.try_recv() {
            match &cmd {
                WorkerCmd::Request { req, .. }
                    if matches!(
                        req,
                        ApiRequest::DailyMixes
                            | ApiRequest::DiscoveryMixes
                            | ApiRequest::NewReleaseMixes
                    ) => {}
                other => panic!("unexpected worker command: {other:?}"),
            }
        }
    }

    fn requests_since(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<WorkerCmd>,
    ) -> Vec<(RequestId, ApiRequest)> {
        let mut out = Vec::new();
        while let Ok(WorkerCmd::Request { id, req }) = rx.try_recv() {
            // Automatic per-track lyrics requests are covered by dedicated
            // tests; feature tests inspect their own domain requests only.
            if matches!(req, ApiRequest::Lyrics { .. }) {
                continue;
            }
            out.push((id, req));
        }
        out
    }

    fn req_id_for(
        requests: &[(RequestId, ApiRequest)],
        pred: impl Fn(&ApiRequest) -> bool,
    ) -> RequestId {
        requests
            .iter()
            .find(|(_, req)| pred(req))
            .map(|(id, _)| *id)
            .expect("expected worker request was not dispatched")
    }

    fn assert_detail_state_cleared(app: &App) {
        assert!(app.album_detail.album.is_none());
        assert!(app.album_detail.cover.is_none());
        assert!(app.album_detail.tracks.is_empty());
        assert!(!app.album_detail.loading);
        assert!(app.album_detail.error.is_none());
        assert!(app.album_detail.tracks_error.is_none());
        assert_eq!(app.artist_detail.id, 0);
        assert!(app.artist_detail.name.is_empty());
        assert!(app.artist_detail.picture.is_none());
        assert!(app.artist_detail.bio.is_none());
        assert_eq!(app.artist_detail.tab, ArtistTab::Popular);
        assert!(app.artist_detail.top_tracks.is_empty());
        assert!(app.artist_detail.albums.is_empty());
        assert!(app.artist_detail.eps.is_empty());
        assert!(app.artist_detail.singles.is_empty());
        assert!(!app.artist_detail.loading);
        assert!(app.artist_detail.error.is_none());
        assert!(!app.artist_detail.following);
        assert!(app.pending_add_to_playlist.is_none());
        assert!(app.toasts.items.is_empty());
        assert!(!app.album_detail_matches(42));
        assert!(!app.artist_detail_matches(77));
        assert!(app.album_requests.is_none());
        assert!(app.artist_requests.is_none());
        assert!(app.radio_intent.is_none());
        assert!(app.radio_confirm_attempt.is_none());
    }

    #[test]
    fn artist_album_buckets_split_by_kind() {
        let mut state = ArtistDetailState::default();
        state.set_albums_for_kind(
            AlbumKind::Albums,
            vec![sample_album(1, "Album A"), sample_album(2, "Album B")],
        );
        state.set_albums_for_kind(AlbumKind::Eps, vec![sample_album(3, "EP One")]);
        state.set_albums_for_kind(AlbumKind::Singles, vec![sample_album(4, "Single One")]);

        let ids = |albums: &[Album]| albums.iter().map(|album| album.id).collect::<Vec<_>>();
        assert_eq!(ids(state.albums_for_kind(AlbumKind::Albums)), vec![1, 2]);
        assert_eq!(ids(state.albums_for_kind(AlbumKind::Eps)), vec![3]);
        assert_eq!(ids(state.albums_for_kind(AlbumKind::Singles)), vec![4]);
        assert_eq!(ids(&state.albums), vec![1, 2]);
        assert_eq!(ids(&state.eps), vec![3]);
        assert_eq!(ids(&state.singles), vec![4]);

        // Replacing one bucket never disturbs the other two.
        state.set_albums_for_kind(AlbumKind::Eps, vec![sample_album(5, "EP Two")]);
        assert_eq!(ids(&state.albums), vec![1, 2]);
        assert_eq!(ids(&state.eps), vec![5]);
        assert_eq!(ids(&state.singles), vec![4]);
    }

    #[test]
    fn open_album_dispatches_detail_tracks_and_membership_loads() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_playback_env(&dir, signed_in_config());
        env.app.open_album(42);
        assert_eq!(env.app.view, View::Album(42));
        assert_eq!(env.app.nav_stack, vec![View::Home]);
        assert!(env.app.album_detail_matches(42));
        assert!(env.app.album_detail.loading);
        assert!(env.app.album_detail.album.is_none());

        let requests = requests_since(&mut env.api_cmds);
        let album_req = req_id_for(&requests, |req| matches!(req, ApiRequest::Album { id: 42 }));
        let tracks_req = req_id_for(&requests, |req| {
            matches!(req, ApiRequest::AlbumTracks { id: 42 })
        });
        let albums_membership =
            req_id_for(&requests, |req| matches!(req, ApiRequest::FavoriteAlbums));
        let tracks_membership =
            req_id_for(&requests, |req| matches!(req, ApiRequest::FavoriteTracks));
        assert_eq!(requests.len(), 4, "unexpected requests: {requests:?}");
        assert!(matches!(
            env.app.pending.get(&album_req),
            Some(PendingKind::AlbumDetail(42))
        ));
        assert!(matches!(
            env.app.pending.get(&tracks_req),
            Some(PendingKind::AlbumTracks(42))
        ));

        // Header arrives first: tracks spinner remains, loading stays true.
        respond_ok(
            &mut env.app,
            album_req,
            ApiPayload::AlbumDetail {
                album: Album {
                    id: 42,
                    title: "Discovery".to_owned(),
                    ..Album::default()
                },
                cover: Some("cover-42".to_owned()),
            },
        );
        assert_eq!(
            env.app
                .album_detail
                .album
                .as_ref()
                .map(|a| a.title.as_str()),
            Some("Discovery")
        );
        assert_eq!(env.app.album_detail.cover.as_deref(), Some("cover-42"));
        assert!(env.app.album_detail.loading, "tracks still pending");
        assert!(env.app.album_detail.error.is_none());

        let tracks = vec![sample_track(1, 180), sample_track(2, 200)];
        respond_ok(&mut env.app, tracks_req, ApiPayload::Tracks(tracks.clone()));
        assert_eq!(
            env.app
                .album_detail
                .tracks
                .iter()
                .map(|t| t.id)
                .collect::<Vec<_>>(),
            vec![1, 2]
        );
        assert!(!env.app.album_detail.loading);
        assert!(env.app.album_detail.tracks_error.is_none());

        // Membership responses populate the favorites tabs backing the hearts.
        respond_ok(
            &mut env.app,
            albums_membership,
            ApiPayload::FavoriteAlbums(FavoriteAlbums::default()),
        );
        respond_ok(
            &mut env.app,
            tracks_membership,
            ApiPayload::FavoriteTracks(FavoriteTracks::default()),
        );
        assert!(env.app.library.loaded[LibraryTab::Albums.index()]);
        assert!(env.app.library.loaded[LibraryTab::Tracks.index()]);
    }

    #[test]
    fn album_detail_responses_ignore_wrong_view_stale_ids_and_generation() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_playback_env(&dir, signed_in_config());
        env.app.open_album(42);
        let first = requests_since(&mut env.api_cmds);
        let old_album = req_id_for(&first, |req| matches!(req, ApiRequest::Album { id: 42 }));
        let old_tracks = req_id_for(&first, |req| {
            matches!(req, ApiRequest::AlbumTracks { id: 42 })
        });

        // Opening another album replaces the state and records new request ids.
        env.app.open_album(43);
        assert_eq!(env.app.view, View::Album(43));
        assert_eq!(env.app.nav_stack, vec![View::Home, View::Album(42)]);
        assert!(env.app.album_detail.album.is_none());
        assert!(env.app.album_detail_matches(43));
        let second = requests_since(&mut env.api_cmds);
        let new_album = req_id_for(&second, |req| matches!(req, ApiRequest::Album { id: 43 }));
        let _new_tracks = req_id_for(&second, |req| {
            matches!(req, ApiRequest::AlbumTracks { id: 43 })
        });

        // Late responses for the old album id are ignored entirely.
        respond_ok(
            &mut env.app,
            old_album,
            ApiPayload::AlbumDetail {
                album: sample_album(42, "Old Album"),
                cover: None,
            },
        );
        respond_ok(&mut env.app, old_tracks, ApiPayload::Tracks(vec![]));
        assert!(env.app.album_detail.album.is_none());
        assert!(env.app.album_detail.tracks.is_empty());
        assert!(env.app.album_detail.loading);
        assert!(env.app.album_detail.tracks_error.is_none());

        // A response carrying a discarded session generation is ignored (the
        // pending id is still released).
        env.app.handle_api_event(ApiEvent::Response {
            id: new_album,
            session_generation: 99,
            result: Ok(ApiPayload::AlbumDetail {
                album: sample_album(43, "Stale Generation"),
                cover: None,
            }),
        });
        assert!(env.app.album_detail.album.is_none());
        assert!(env.app.album_detail.loading);
        assert!(!env.app.pending.contains_key(&new_album));

        // A fresh album reload gets fresh request ids and applies normally.
        env.app.open_album(45);
        let fresh = requests_since(&mut env.api_cmds);
        let album_45 = req_id_for(&fresh, |req| matches!(req, ApiRequest::Album { id: 45 }));
        let tracks_45 = req_id_for(&fresh, |req| {
            matches!(req, ApiRequest::AlbumTracks { id: 45 })
        });
        respond_ok(
            &mut env.app,
            album_45,
            ApiPayload::AlbumDetail {
                album: sample_album(45, "Current Album"),
                cover: None,
            },
        );
        respond_ok(
            &mut env.app,
            tracks_45,
            ApiPayload::Tracks(vec![sample_track(9, 100)]),
        );
        assert_eq!(
            env.app
                .album_detail
                .album
                .as_ref()
                .map(|a| a.title.as_str()),
            Some("Current Album")
        );
        assert_eq!(env.app.album_detail.tracks.len(), 1);
        assert!(!env.app.album_detail.loading);

        // Opening a different album before the old responses arrive discards
        // them without touching the newly retained target's state.
        env.app.open_album(44);
        let third = requests_since(&mut env.api_cmds);
        let album_44 = req_id_for(&third, |req| matches!(req, ApiRequest::Album { id: 44 }));
        let tracks_44 = req_id_for(&third, |req| {
            matches!(req, ApiRequest::AlbumTracks { id: 44 })
        });
        env.app.open_album(46);
        let fourth = requests_since(&mut env.api_cmds);
        let album_46 = req_id_for(&fourth, |req| matches!(req, ApiRequest::Album { id: 46 }));
        let _tracks_46 = req_id_for(&fourth, |req| {
            matches!(req, ApiRequest::AlbumTracks { id: 46 })
        });
        respond_ok(
            &mut env.app,
            album_44,
            ApiPayload::AlbumDetail {
                album: sample_album(44, "Stale Album"),
                cover: None,
            },
        );
        respond_ok(
            &mut env.app,
            tracks_44,
            ApiPayload::Tracks(vec![sample_track(10, 90)]),
        );
        assert!(env.app.album_detail.album.is_none());
        assert!(env.app.album_detail.tracks.is_empty());
        assert!(env.app.album_detail.loading, "album 46 is still pending");
        assert!(env.app.album_detail_matches(46));
        respond_ok(
            &mut env.app,
            album_46,
            ApiPayload::AlbumDetail {
                album: sample_album(46, "Current 46"),
                cover: None,
            },
        );
        assert_eq!(
            env.app
                .album_detail
                .album
                .as_ref()
                .map(|a| a.title.as_str()),
            Some("Current 46")
        );
    }

    #[test]
    fn album_errors_are_independent_and_retry_tracks_only() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_playback_env(&dir, signed_in_config());
        env.app.open_album(50);
        let requests = requests_since(&mut env.api_cmds);
        let album_req = req_id_for(&requests, |req| matches!(req, ApiRequest::Album { id: 50 }));
        let tracks_req = req_id_for(&requests, |req| {
            matches!(req, ApiRequest::AlbumTracks { id: 50 })
        });
        let strings = i18n::strings(env.app.lang);

        respond_err(
            &mut env.app,
            tracks_req,
            ApiError::Api {
                status: 500,
                message: "boom".into(),
            },
        );
        assert_eq!(
            env.app.album_detail.tracks_error.as_deref(),
            Some(strings.album_tracks_load_failed)
        );
        assert!(env.app.album_detail.error.is_none());
        assert!(
            env.app.album_detail.loading,
            "album header is still in flight"
        );

        respond_ok(
            &mut env.app,
            album_req,
            ApiPayload::AlbumDetail {
                album: sample_album(50, "Partial"),
                cover: None,
            },
        );
        assert!(!env.app.album_detail.loading);
        assert_eq!(
            env.app
                .album_detail
                .album
                .as_ref()
                .map(|a| a.title.as_str()),
            Some("Partial")
        );
        assert_eq!(
            env.app.album_detail.tracks_error.as_deref(),
            Some(strings.album_tracks_load_failed),
            "tracks error survives the album header response"
        );

        // Retry tracks only: exactly one AlbumTracks request, no Album request.
        env.app.retry_album_tracks(50);
        assert!(env.app.album_detail.loading);
        assert!(env.app.album_detail.tracks_error.is_none());
        let retry = requests_since(&mut env.api_cmds);
        assert_eq!(retry.len(), 1, "unexpected retry requests: {retry:?}");
        assert!(matches!(retry[0].1, ApiRequest::AlbumTracks { id: 50 }));
        respond_ok(
            &mut env.app,
            retry[0].0,
            ApiPayload::Tracks(vec![sample_track(1, 100)]),
        );
        assert_eq!(env.app.album_detail.tracks.len(), 1);
        assert!(!env.app.album_detail.loading);
        assert!(env.app.album_detail.tracks_error.is_none());

        // A failed header keeps the tracks error independent and full Retry
        // reloads both pieces via open_album.
        env.app.open_album(51);
        let requests = requests_since(&mut env.api_cmds);
        let album_req = req_id_for(&requests, |req| matches!(req, ApiRequest::Album { id: 51 }));
        let tracks_req = req_id_for(&requests, |req| {
            matches!(req, ApiRequest::AlbumTracks { id: 51 })
        });
        respond_err(
            &mut env.app,
            album_req,
            ApiError::Api {
                status: 404,
                message: "missing".into(),
            },
        );
        assert_eq!(
            env.app.album_detail.error.as_deref(),
            Some(strings.album_load_failed)
        );
        respond_ok(
            &mut env.app,
            tracks_req,
            ApiPayload::Tracks(vec![sample_track(2, 120)]),
        );
        assert!(!env.app.album_detail.loading);
        assert_eq!(
            env.app.album_detail.error.as_deref(),
            Some(strings.album_load_failed)
        );
        assert_eq!(env.app.album_detail.tracks.len(), 1);
    }

    #[test]
    fn open_artist_dispatches_all_sections_and_assembles_responses() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_playback_env(&dir, signed_in_config());
        env.app.open_artist(77, "Daft Punk".to_owned());
        assert_eq!(
            env.app.view,
            View::Artist {
                id: 77,
                name: "Daft Punk".to_owned()
            }
        );
        assert_eq!(env.app.nav_stack, vec![View::Home]);
        assert!(env.app.artist_detail_matches(77));
        assert!(env.app.artist_detail.loading);
        assert_eq!(env.app.artist_detail.tab, ArtistTab::Popular);
        assert!(!env.app.artist_detail.following);

        let requests = requests_since(&mut env.api_cmds);
        assert_eq!(requests.len(), 8, "unexpected requests: {requests:?}");
        let profile_req = req_id_for(&requests, |req| {
            matches!(req, ApiRequest::Artist { id: 77 })
        });
        let top_req = req_id_for(&requests, |req| {
            matches!(req, ApiRequest::ArtistTopTracks { id: 77 })
        });
        let albums_req = req_id_for(&requests, |req| {
            matches!(
                req,
                ApiRequest::ArtistAlbums {
                    id: 77,
                    kind: AlbumKind::Albums
                }
            )
        });
        let eps_req = req_id_for(&requests, |req| {
            matches!(
                req,
                ApiRequest::ArtistAlbums {
                    id: 77,
                    kind: AlbumKind::Eps
                }
            )
        });
        let singles_req = req_id_for(&requests, |req| {
            matches!(
                req,
                ApiRequest::ArtistAlbums {
                    id: 77,
                    kind: AlbumKind::Singles
                }
            )
        });
        let bio_req = req_id_for(&requests, |req| {
            matches!(req, ApiRequest::ArtistBio { id: 77 })
        });
        let fav_artists_req =
            req_id_for(&requests, |req| matches!(req, ApiRequest::FavoriteArtists));
        let fav_tracks_req = req_id_for(&requests, |req| matches!(req, ApiRequest::FavoriteTracks));

        assert!(matches!(
            env.app.pending.get(&profile_req),
            Some(PendingKind::ArtistProfile(77))
        ));
        assert!(matches!(
            env.app.pending.get(&top_req),
            Some(PendingKind::ArtistTopTracks(77))
        ));
        assert!(matches!(
            env.app.pending.get(&albums_req),
            Some(PendingKind::ArtistAlbums {
                artist_id: 77,
                kind: AlbumKind::Albums
            })
        ));
        assert!(matches!(
            env.app.pending.get(&eps_req),
            Some(PendingKind::ArtistAlbums {
                artist_id: 77,
                kind: AlbumKind::Eps
            })
        ));
        assert!(matches!(
            env.app.pending.get(&singles_req),
            Some(PendingKind::ArtistAlbums {
                artist_id: 77,
                kind: AlbumKind::Singles
            })
        ));
        assert!(matches!(
            env.app.pending.get(&bio_req),
            Some(PendingKind::ArtistBio(77))
        ));

        // The optional biography failing never sets the page-level error.
        respond_err(
            &mut env.app,
            bio_req,
            ApiError::Api {
                status: 404,
                message: "no bio".into(),
            },
        );
        assert!(env.app.artist_detail.bio.is_none());
        assert!(env.app.artist_detail.error.is_none());
        assert!(env.app.artist_detail.loading);

        respond_ok(
            &mut env.app,
            profile_req,
            ApiPayload::ArtistProfile(ArtistProfile {
                id: 77,
                name: "Daft Punk (Canonical)".to_owned(),
                picture: Some("artist-pic".to_owned()),
            }),
        );
        assert_eq!(env.app.artist_detail.name, "Daft Punk (Canonical)");
        assert_eq!(env.app.artist_detail.picture.as_deref(), Some("artist-pic"));
        assert_eq!(
            env.app.view,
            View::Artist {
                id: 77,
                name: "Daft Punk (Canonical)".to_owned()
            },
            "the view title follows the canonical profile name"
        );
        assert!(env.app.artist_detail.loading);

        respond_ok(
            &mut env.app,
            top_req,
            ApiPayload::Tracks(vec![sample_track(1, 200)]),
        );
        assert_eq!(env.app.artist_detail.top_tracks.len(), 1);
        assert!(env.app.artist_detail.loading);

        respond_ok(
            &mut env.app,
            albums_req,
            ApiPayload::Albums(vec![sample_album(10, "Discovery")]),
        );
        respond_ok(
            &mut env.app,
            eps_req,
            ApiPayload::Albums(vec![sample_album(11, "EP One")]),
        );
        // Still loading until the singles request settles.
        assert!(env.app.artist_detail.loading);
        assert_eq!(env.app.artist_detail.albums.len(), 1);
        assert_eq!(env.app.artist_detail.eps.len(), 1);
        assert!(env.app.artist_detail.singles.is_empty());

        respond_ok(
            &mut env.app,
            singles_req,
            ApiPayload::Albums(vec![sample_album(12, "Single One")]),
        );
        assert!(!env.app.artist_detail.loading);
        assert!(env.app.artist_detail.error.is_none());
        assert_eq!(env.app.artist_detail.singles.len(), 1);

        // Membership snapshots do not disturb the detail state.
        respond_ok(
            &mut env.app,
            fav_artists_req,
            ApiPayload::FavoriteArtists(FavoriteArtists::default()),
        );
        respond_ok(
            &mut env.app,
            fav_tracks_req,
            ApiPayload::FavoriteTracks(FavoriteTracks::default()),
        );
        assert!(env.app.library.loaded[LibraryTab::Artists.index()]);
        assert!(env.app.library.loaded[LibraryTab::Tracks.index()]);
        assert!(!env.app.artist_detail.following);
    }

    #[test]
    fn artist_detail_responses_ignore_stale_requests_and_wrong_artist() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_playback_env(&dir, signed_in_config());
        env.app.open_artist(7, "Artist A".to_owned());
        let first = requests_since(&mut env.api_cmds);
        let old_profile = req_id_for(&first, |req| matches!(req, ApiRequest::Artist { id: 7 }));
        let old_top = req_id_for(&first, |req| {
            matches!(req, ApiRequest::ArtistTopTracks { id: 7 })
        });

        // Re-opening the same artist replaces the active request ids without
        // growing navigation history.
        env.app.open_artist(7, "Artist A".to_owned());
        assert_eq!(env.app.nav_stack, vec![View::Home]);
        let second = requests_since(&mut env.api_cmds);
        let new_profile = req_id_for(&second, |req| matches!(req, ApiRequest::Artist { id: 7 }));
        let new_bio = req_id_for(&second, |req| {
            matches!(req, ApiRequest::ArtistBio { id: 7 })
        });
        assert_ne!(old_profile, new_profile);

        // Responses for the superseded requests are ignored.
        respond_ok(
            &mut env.app,
            old_profile,
            ApiPayload::ArtistProfile(ArtistProfile {
                id: 7,
                name: "Stale Name".to_owned(),
                picture: Some("stale-pic".to_owned()),
            }),
        );
        respond_ok(
            &mut env.app,
            old_top,
            ApiPayload::Tracks(vec![sample_track(1, 100)]),
        );
        assert_eq!(env.app.artist_detail.name, "Artist A");
        assert!(env.app.artist_detail.picture.is_none());
        assert!(env.app.artist_detail.top_tracks.is_empty());
        assert!(env.app.artist_detail.loading);

        // The fresh profile applies; the bio request stays in flight.
        respond_ok(
            &mut env.app,
            new_profile,
            ApiPayload::ArtistProfile(ArtistProfile {
                id: 7,
                name: "Real Name".to_owned(),
                picture: Some("good-pic".to_owned()),
            }),
        );
        assert_eq!(env.app.artist_detail.name, "Real Name");
        assert_eq!(env.app.artist_detail.picture.as_deref(), Some("good-pic"));
        assert!(env.app.artist_detail.loading);

        // Switching artists replaces the request ids: a late artist-7 bio is
        // ignored by the active artist-8 request table.
        env.app.open_artist(8, "Artist B".to_owned());
        let third = requests_since(&mut env.api_cmds);
        let profile_b = req_id_for(&third, |req| matches!(req, ApiRequest::Artist { id: 8 }));
        let bio_b = req_id_for(&third, |req| matches!(req, ApiRequest::ArtistBio { id: 8 }));
        respond_ok(
            &mut env.app,
            new_bio,
            ApiPayload::Bio("late bio 7".to_owned()),
        );
        assert!(env.app.artist_detail.bio.is_none());
        assert_eq!(env.app.artist_detail.name, "Artist B");
        assert!(env.app.artist_detail.loading);

        // A response carrying a discarded session generation is ignored.
        env.app.handle_api_event(ApiEvent::Response {
            id: profile_b,
            session_generation: 99,
            result: Ok(ApiPayload::ArtistProfile(ArtistProfile {
                id: 8,
                name: "Wrong Generation".to_owned(),
                picture: Some("bad-pic".to_owned()),
            })),
        });
        assert_eq!(env.app.artist_detail.name, "Artist B");
        assert!(env.app.artist_detail.picture.is_none());
        assert!(env.app.artist_detail.loading);
        assert!(!env.app.pending.contains_key(&profile_b));

        // The genuine bio for artist 8 applies (optional section).
        respond_ok(&mut env.app, bio_b, ApiPayload::Bio("bio 8".to_owned()));
        assert_eq!(env.app.artist_detail.bio.as_deref(), Some("bio 8"));
        assert!(env.app.artist_detail.loading);

        // Opening a third artist discards artist 8's still in-flight requests.
        let old_top_8 = req_id_for(&third, |req| {
            matches!(req, ApiRequest::ArtistTopTracks { id: 8 })
        });
        env.app.open_artist(9, "Artist C".to_owned());
        let _ = requests_since(&mut env.api_cmds);
        respond_ok(
            &mut env.app,
            old_top_8,
            ApiPayload::Tracks(vec![sample_track(3, 100)]),
        );
        assert!(env.app.artist_detail.top_tracks.is_empty());
        assert_eq!(env.app.artist_detail.id, 9);
        assert_eq!(env.app.artist_detail.name, "Artist C");
    }

    #[test]
    fn artist_follow_toggle_reuses_coordinator_and_syncs_detail_following() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_playback_env(&dir, signed_in_config());
        env.app.library.loaded[LibraryTab::Artists.index()] = true;
        env.app.open_artist(77, "Daft Punk".to_owned());
        let _ = requests_since(&mut env.api_cmds);
        let strings = i18n::strings(env.app.lang);
        assert!(!env.app.artist_detail.following);

        // Definite rejection: optimistic follow reverts and an error toast shows.
        env.app.set_artist_follow(77, true);
        assert!(env.app.is_artist_followed(77));
        assert!(env.app.artist_detail.following);
        let queued = requests_since(&mut env.api_cmds);
        let follow_req = req_id_for(&queued, |req| {
            matches!(
                req,
                ApiRequest::SetFollowArtist {
                    artist_id: 77,
                    follow: true
                }
            )
        });
        respond_err(
            &mut env.app,
            follow_req,
            ApiError::Api {
                status: 400,
                message: "rejected".into(),
            },
        );
        assert!(!env.app.is_artist_followed(77));
        assert!(!env.app.artist_detail.following);
        assert_eq!(
            env.app
                .toasts
                .items
                .last()
                .map(|t| (t.level, t.text.as_str())),
            Some((
                crate::ui::toast::ToastLevel::Error,
                strings.toast_follow_failed
            ))
        );

        // Unknown outcome (transport): keeps the optimistic follow, schedules
        // an authoritative reload and settles once the snapshot confirms it.
        env.app.set_artist_follow(77, true);
        assert!(env.app.is_artist_followed(77));
        assert!(env.app.artist_detail.following);
        let queued = requests_since(&mut env.api_cmds);
        let follow_req = req_id_for(&queued, |req| {
            matches!(
                req,
                ApiRequest::SetFollowArtist {
                    artist_id: 77,
                    follow: true
                }
            )
        });
        respond_err(
            &mut env.app,
            follow_req,
            ApiError::Transport("timeout".into()),
        );
        assert!(
            env.app.is_artist_followed(77),
            "unknown outcome must not roll back optimistically"
        );
        assert!(env.app.artist_detail.following);
        let reload = requests_since(&mut env.api_cmds);
        let reload_req = req_id_for(&reload, |req| matches!(req, ApiRequest::FavoriteArtists));
        respond_ok(
            &mut env.app,
            reload_req,
            ApiPayload::FavoriteArtists(FavoriteArtists {
                artists: vec![sample_artist(77, "Daft Punk")],
                member_ids: HashSet::from([77]),
            }),
        );
        assert!(env.app.is_artist_followed(77));
        assert!(env.app.artist_detail.following);
        assert_eq!(
            env.app.toasts.items.last().map(|t| t.text.as_str()),
            Some(strings.toast_follow_failed),
            "the synthetic transport failure must not add a second error toast"
        );
    }

    #[test]
    fn radio_track_and_artist_play_queue_or_toast_errors() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_playback_env(&dir, signed_in_config());
        let strings = i18n::strings(env.app.lang);

        // Track radio success: plays the returned tracks from index 0 and toasts.
        env.app.start_radio_track(5);
        let requests = requests_since(&mut env.api_cmds);
        assert_eq!(requests.len(), 1);
        assert!(matches!(
            requests[0].1,
            ApiRequest::RadioTrack { track_id: 5 }
        ));
        assert!(matches!(
            env.app.pending.get(&requests[0].0),
            Some(PendingKind::RadioTracks)
        ));
        let radio_tracks = vec![sample_track(11, 100), sample_track(12, 120)];
        respond_ok(
            &mut env.app,
            requests[0].0,
            ApiPayload::Tracks(radio_tracks.clone()),
        );
        assert_eq!(
            env.app
                .queue
                .playback_order()
                .iter()
                .map(|t| t.id)
                .collect::<Vec<_>>(),
            vec![11, 12]
        );
        assert_eq!(env.app.queue.current().map(|t| t.id), Some(11));
        assert_eq!(env.app.playback.status, PlaybackStatus::Loading);
        assert_eq!(env.app.playback.track.as_ref().map(|t| t.id), Some(11));
        assert!(
            !env.app
                .toasts
                .items
                .iter()
                .any(|t| t.text == strings.radio_started),
            "queue acceptance is not playback confirmation: no success toast before Started"
        );
        let (resolve_id, resolve_req) = expect_api_request(&mut env.api_cmds);
        assert!(matches!(
            resolve_req,
            ApiRequest::ResolveStream { track_id: 11, .. }
        ));
        respond_stream(&mut env, resolve_id, sample_stream(StreamCodec::Flac));
        let _ = drain_player_cmds(&mut env.player_cmds);
        assert!(
            !env.app
                .toasts
                .items
                .iter()
                .any(|t| t.text == strings.radio_started),
            "Play dispatch is still unconfirmed until mpv reports Started"
        );
        env.app.handle_player_event(PlayerEvent::Started {
            token: env.app.playback.attempt,
        });
        assert_eq!(env.app.playback.status, PlaybackStatus::Playing);
        assert_eq!(
            env.app
                .toasts
                .items
                .last()
                .map(|t| (t.level, t.text.as_str())),
            Some((crate::ui::toast::ToastLevel::Success, strings.radio_started)),
            "radio_started success toast fires when Started confirms the radio attempt"
        );
        // Discard any prefetch request issued for the next radio entry.
        let prefetch = requests_since(&mut env.api_cmds);
        for (id, _) in prefetch {
            env.app.pending.remove(&id);
        }

        // Empty radio result: error toast and the current queue is untouched.
        env.app.start_radio_artist(9);
        let requests = requests_since(&mut env.api_cmds);
        assert_eq!(requests.len(), 1);
        assert!(matches!(
            requests[0].1,
            ApiRequest::RadioArtist { artist_id: 9 }
        ));
        respond_ok(&mut env.app, requests[0].0, ApiPayload::Tracks(vec![]));
        assert_eq!(env.app.queue.current().map(|t| t.id), Some(11));
        assert_eq!(env.app.queue.len(), 2);
        assert_eq!(
            env.app
                .toasts
                .items
                .last()
                .map(|t| (t.level, t.text.as_str())),
            Some((crate::ui::toast::ToastLevel::Error, strings.radio_empty))
        );

        // Request error: localized error toast, queue untouched.
        env.app.start_radio_track(6);
        let requests = requests_since(&mut env.api_cmds);
        respond_err(
            &mut env.app,
            requests[0].0,
            ApiError::Api {
                status: 500,
                message: "boom".into(),
            },
        );
        assert_eq!(env.app.queue.current().map(|t| t.id), Some(11));
        assert_eq!(
            env.app
                .toasts
                .items
                .last()
                .map(|t| (t.level, t.text.as_str())),
            Some((crate::ui::toast::ToastLevel::Error, strings.radio_error))
        );

        // Unexpected payload maps to the localized error toast too.
        env.app.start_radio_track(7);
        let requests = requests_since(&mut env.api_cmds);
        respond_ok(&mut env.app, requests[0].0, ApiPayload::Unit);
        assert_eq!(
            env.app.toasts.items.last().map(|t| t.text.as_str()),
            Some(strings.radio_error)
        );

        // Stale generation radio response is ignored (no playback, no toast).
        let toast_count = env.app.toasts.items.len();
        env.app.start_radio_track(8);
        let requests = requests_since(&mut env.api_cmds);
        env.app.handle_api_event(ApiEvent::Response {
            id: requests[0].0,
            session_generation: 99,
            result: Ok(ApiPayload::Tracks(vec![sample_track(99, 100)])),
        });
        assert_eq!(env.app.queue.current().map(|t| t.id), Some(11));
        assert_eq!(env.app.toasts.items.len(), toast_count);

        // Closed worker channel: dispatch failure surfaces the error toast.
        drop(env.api_cmds);
        env.app.start_radio_artist(10);
        assert_eq!(
            env.app
                .toasts
                .items
                .last()
                .map(|t| (t.level, t.text.as_str())),
            Some((crate::ui::toast::ToastLevel::Error, strings.radio_error))
        );
    }

    #[test]
    fn detail_opens_do_not_retry_failed_membership_loads() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_playback_env(&dir, signed_in_config());
        env.app.open_album(1);
        let first = requests_since(&mut env.api_cmds);
        let fav_albums = req_id_for(&first, |req| matches!(req, ApiRequest::FavoriteAlbums));
        let fav_tracks = req_id_for(&first, |req| matches!(req, ApiRequest::FavoriteTracks));
        respond_err(
            &mut env.app,
            fav_albums,
            ApiError::Api {
                status: 500,
                message: "boom".into(),
            },
        );
        respond_err(
            &mut env.app,
            fav_tracks,
            ApiError::Api {
                status: 500,
                message: "boom".into(),
            },
        );
        assert!(env.app.library.errors[LibraryTab::Albums.index()].is_some());
        assert!(env.app.library.errors[LibraryTab::Tracks.index()].is_some());

        // Opening another album only sends the album detail requests.
        env.app.open_album(2);
        let second = requests_since(&mut env.api_cmds);
        assert!(
            second.iter().all(|(_, req)| !matches!(
                req,
                ApiRequest::FavoriteAlbums | ApiRequest::FavoriteTracks
            )),
            "failed membership lookups must wait for an explicit Retry: {second:?}"
        );
        assert!(
            second
                .iter()
                .any(|(_, req)| matches!(req, ApiRequest::Album { id: 2 }))
                && second
                    .iter()
                    .any(|(_, req)| matches!(req, ApiRequest::AlbumTracks { id: 2 }))
        );

        // Artist detail fetches its own Artists membership once (the failed
        // Tracks lookup above is not retried) plus the six artist requests.
        env.app.open_artist(5, "Artist".to_owned());
        let third = requests_since(&mut env.api_cmds);
        assert!(
            third
                .iter()
                .any(|(_, req)| matches!(req, ApiRequest::FavoriteArtists)),
            "the Artists membership tab loads for the first time: {third:?}"
        );
        assert!(
            third.iter().all(|(_, req)| !matches!(
                req,
                ApiRequest::FavoriteAlbums | ApiRequest::FavoriteTracks
            )),
            "failed membership lookups must not be retried: {third:?}"
        );
        assert_eq!(third.len(), 7, "artist detail requests: {third:?}");
    }

    #[test]
    fn worker_disconnect_settles_detail_loading_and_releases_pending() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_playback_env(&dir, signed_in_config());
        let strings = i18n::strings(env.app.lang);
        env.app.open_album(42);
        drop(env.api_tx);
        env.app.drain_api_events();
        assert!(!env.app.album_detail.loading);
        assert_eq!(
            env.app.album_detail.error.as_deref(),
            Some(strings.album_load_failed)
        );
        assert_eq!(
            env.app.album_detail.tracks_error.as_deref(),
            Some(strings.album_tracks_load_failed)
        );
        assert!(env.app.album_requests.is_none());
        assert!(env.app.pending.is_empty());

        // Partial load (header applied, tracks still pending): only the
        // tracks error is surfaced and the loaded header is preserved.
        let dir2 = tempfile::tempdir().unwrap();
        let mut env2 = test_playback_env(&dir2, signed_in_config());
        env2.app.open_album(43);
        let requests = requests_since(&mut env2.api_cmds);
        let album_req = req_id_for(&requests, |req| matches!(req, ApiRequest::Album { id: 43 }));
        respond_ok(
            &mut env2.app,
            album_req,
            ApiPayload::AlbumDetail {
                album: sample_album(43, "Kept Header"),
                cover: None,
            },
        );
        drop(env2.api_tx);
        env2.app.drain_api_events();
        assert_eq!(
            env2.app
                .album_detail
                .album
                .as_ref()
                .map(|a| a.title.as_str()),
            Some("Kept Header")
        );
        assert!(!env2.app.album_detail.loading);
        assert!(env2.app.album_detail.error.is_none());
        assert_eq!(
            env2.app.album_detail.tracks_error.as_deref(),
            Some(strings.album_tracks_load_failed)
        );
        assert!(env2.app.pending.is_empty());

        let dir3 = tempfile::tempdir().unwrap();
        let mut env3 = test_playback_env(&dir3, signed_in_config());
        env3.app.open_artist(7, "Artist".to_owned());
        drop(env3.api_tx);
        env3.app.drain_api_events();
        assert!(!env3.app.artist_detail.loading);
        assert_eq!(
            env3.app.artist_detail.error.as_deref(),
            Some(strings.artist_load_failed)
        );
        assert!(env3.app.artist_requests.is_none());
        assert!(env3.app.pending.is_empty());
    }

    #[test]
    fn session_end_clears_detail_state_pending_playlist_and_toasts() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut rx) = test_app_with_config(&dir, signed_in_config());
        app.open_album(42);
        let _ = requests_since(&mut rx);
        app.pending_add_to_playlist = Some(5);
        app.toast(crate::ui::toast::ToastLevel::Info, "visible toast");
        app.radio_intent = Some(900);
        app.radio_confirm_attempt = Some(901);
        app.artist_detail.id = 77;
        app.artist_detail.loading = true;
        app.sign_out();
        assert_detail_state_cleared(&app);
        assert_eq!(app.view, View::Home);
        assert!(app.nav_stack.is_empty());
        assert!(
            app.pending.values().all(|kind| !matches!(
                kind,
                PendingKind::AlbumDetail(_)
                    | PendingKind::AlbumTracks(_)
                    | PendingKind::ArtistProfile(_)
                    | PendingKind::ArtistTopTracks(_)
                    | PendingKind::ArtistAlbums { .. }
                    | PendingKind::ArtistBio(_)
                    | PendingKind::RadioTracks
            )),
            "detail/radio pending entries must be cleared"
        );

        // Session expiry clears the same state (no cross-account detail leak).
        let dir2 = tempfile::tempdir().unwrap();
        let (mut app2, mut rx2) = test_app_with_config(&dir2, signed_in_config());
        app2.open_artist(77, "Daft Punk".to_owned());
        let _ = requests_since(&mut rx2);
        app2.open_album(42);
        let _ = requests_since(&mut rx2);
        app2.pending_add_to_playlist = Some(9);
        app2.radio_intent = Some(902);
        app2.radio_confirm_attempt = Some(903);
        app2.toast(crate::ui::toast::ToastLevel::Success, "radio started");
        app2.handle_api_event(ApiEvent::SessionExpired {
            session_generation: 1,
            detail: "invalid_grant".into(),
        });
        assert_detail_state_cleared(&app2);
        assert!(app2.pending.is_empty());
    }

    #[test]
    fn stale_detail_responses_do_not_update_connectivity() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_playback_env(&dir, signed_in_config());
        env.app.open_album(42);
        let first = requests_since(&mut env.api_cmds);
        let old_album = req_id_for(&first, |req| matches!(req, ApiRequest::Album { id: 42 }));
        env.app.open_album(43);
        let second = requests_since(&mut env.api_cmds);
        let current_album = req_id_for(&second, |req| matches!(req, ApiRequest::Album { id: 43 }));

        // A transport failure from the abandoned album must not mark offline.
        respond_err(
            &mut env.app,
            old_album,
            ApiError::Transport("timeout".into()),
        );
        assert!(
            !env.app.offline,
            "stale album failure must not update connectivity"
        );

        // The active album's transport failure does mark offline.
        respond_err(
            &mut env.app,
            current_album,
            ApiError::Transport("offline".into()),
        );
        assert!(env.app.offline);

        // Stale artist responses are gated the same way.
        let dir2 = tempfile::tempdir().unwrap();
        let mut env2 = test_playback_env(&dir2, signed_in_config());
        env2.app.open_artist(7, "A".to_owned());
        let first = requests_since(&mut env2.api_cmds);
        let old_profile = req_id_for(&first, |req| matches!(req, ApiRequest::Artist { id: 7 }));
        env2.app.open_artist(8, "B".to_owned());
        let _ = requests_since(&mut env2.api_cmds);
        respond_err(
            &mut env2.app,
            old_profile,
            ApiError::Transport("timeout".into()),
        );
        assert!(
            !env2.app.offline,
            "stale artist failure must not update connectivity"
        );
    }

    #[test]
    fn album_responses_while_away_apply_to_retained_detail_and_settle() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_playback_env(&dir, signed_in_config());
        mark_home_loaded(&mut env.app);
        let strings = i18n::strings(env.app.lang);

        // A: both responses land while on Home; Back shows loaded data with
        // no reload request and no spinner.
        env.app.open_album(42);
        let requests = requests_since(&mut env.api_cmds);
        let album_req = req_id_for(&requests, |r| matches!(r, ApiRequest::Album { id: 42 }));
        let tracks_req = req_id_for(&requests, |r| {
            matches!(r, ApiRequest::AlbumTracks { id: 42 })
        });
        env.app.open_view(View::Home);
        assert_eq!(env.app.view, View::Home);
        respond_ok(
            &mut env.app,
            album_req,
            ApiPayload::AlbumDetail {
                album: sample_album(42, "Discovery"),
                cover: Some("cover-42".into()),
            },
        );
        assert_eq!(
            env.app
                .album_detail
                .album
                .as_ref()
                .map(|a| a.title.as_str()),
            Some("Discovery")
        );
        assert!(
            env.app.album_detail.loading,
            "tracks are still pending while away"
        );
        respond_ok(
            &mut env.app,
            tracks_req,
            ApiPayload::Tracks(vec![sample_track(1, 180), sample_track(2, 200)]),
        );
        assert_eq!(
            env.app.view,
            View::Home,
            "applying a retained response must not navigate"
        );
        assert_eq!(env.app.album_detail.tracks.len(), 2);
        assert!(!env.app.album_detail.loading);
        assert!(env.app.album_detail.error.is_none());
        assert!(env.app.album_detail.tracks_error.is_none());
        assert!(env.app.album_requests.is_none());
        env.app.back();
        assert_eq!(env.app.view, View::Album(42));
        assert!(env.app.album_detail_matches(42));
        assert_eq!(env.app.album_detail.tracks.len(), 2);
        assert!(!env.app.album_detail.loading);
        assert!(
            requests_since(&mut env.api_cmds).is_empty(),
            "Back to a settled retained album must not reload"
        );

        // Re-opening the same album from Home also keeps the settled data.
        env.app.open_view(View::Home);
        env.app.open_album(42);
        assert_eq!(env.app.view, View::Album(42));
        assert_eq!(env.app.album_detail.tracks.len(), 2);
        assert!(!env.app.album_detail.loading);
        assert!(
            requests_since(&mut env.api_cmds).is_empty(),
            "re-opening the same retained album must not reload"
        );

        // B: header arrives before leaving, tracks arrive after leaving.
        env.app.open_album(43);
        let requests = requests_since(&mut env.api_cmds);
        let album_req = req_id_for(&requests, |r| matches!(r, ApiRequest::Album { id: 43 }));
        let tracks_req = req_id_for(&requests, |r| {
            matches!(r, ApiRequest::AlbumTracks { id: 43 })
        });
        env.app.open_view(View::Home);
        respond_ok(
            &mut env.app,
            album_req,
            ApiPayload::AlbumDetail {
                album: sample_album(43, "Header First"),
                cover: None,
            },
        );
        assert_eq!(
            env.app
                .album_detail
                .album
                .as_ref()
                .map(|a| a.title.as_str()),
            Some("Header First")
        );
        assert!(
            env.app.album_detail.loading,
            "tracks are still pending after the header lands"
        );
        respond_ok(
            &mut env.app,
            tracks_req,
            ApiPayload::Tracks(vec![sample_track(3, 90)]),
        );
        assert!(!env.app.album_detail.loading);
        assert_eq!(env.app.album_detail.tracks.len(), 1);
        env.app.back();
        assert_eq!(env.app.view, View::Album(43));
        assert_eq!(env.app.album_detail.tracks.len(), 1);
        assert!(requests_since(&mut env.api_cmds).is_empty());

        // C: tracks fail while away -> retryable tracks_error, loading false,
        // and tracks-only Retry works after returning.
        env.app.open_album(44);
        let requests = requests_since(&mut env.api_cmds);
        let album_req = req_id_for(&requests, |r| matches!(r, ApiRequest::Album { id: 44 }));
        let tracks_req = req_id_for(&requests, |r| {
            matches!(r, ApiRequest::AlbumTracks { id: 44 })
        });
        env.app.open_view(View::Home);
        respond_ok(
            &mut env.app,
            album_req,
            ApiPayload::AlbumDetail {
                album: sample_album(44, "Tracks Failed"),
                cover: None,
            },
        );
        respond_err(
            &mut env.app,
            tracks_req,
            ApiError::Api {
                status: 500,
                message: "boom".into(),
            },
        );
        assert_eq!(
            env.app
                .album_detail
                .album
                .as_ref()
                .map(|a| a.title.as_str()),
            Some("Tracks Failed")
        );
        assert_eq!(
            env.app.album_detail.tracks_error.as_deref(),
            Some(strings.album_tracks_load_failed)
        );
        assert!(env.app.album_detail.error.is_none());
        assert!(!env.app.album_detail.loading);
        assert!(env.app.album_requests.is_none());
        env.app.back();
        assert_eq!(env.app.view, View::Album(44));
        env.app.retry_album_tracks(44);
        let retry = requests_since(&mut env.api_cmds);
        assert_eq!(retry.len(), 1);
        assert!(matches!(retry[0].1, ApiRequest::AlbumTracks { id: 44 }));
        respond_ok(
            &mut env.app,
            retry[0].0,
            ApiPayload::Tracks(vec![sample_track(4, 80)]),
        );
        assert_eq!(env.app.album_detail.tracks.len(), 1);
        assert!(!env.app.album_detail.loading);
        assert!(env.app.album_detail.tracks_error.is_none());

        // D: all requests fail while away -> errors settle retryably (loading false).
        env.app.open_album(45);
        let requests = requests_since(&mut env.api_cmds);
        let album_req = req_id_for(&requests, |r| matches!(r, ApiRequest::Album { id: 45 }));
        let tracks_req = req_id_for(&requests, |r| {
            matches!(r, ApiRequest::AlbumTracks { id: 45 })
        });
        env.app.open_view(View::Home);
        respond_err(
            &mut env.app,
            album_req,
            ApiError::Api {
                status: 500,
                message: "boom".into(),
            },
        );
        assert_eq!(
            env.app.album_detail.error.as_deref(),
            Some(strings.album_load_failed)
        );
        assert!(
            env.app.album_detail.loading,
            "tracks are still pending after the header fails"
        );
        respond_err(
            &mut env.app,
            tracks_req,
            ApiError::Api {
                status: 500,
                message: "boom".into(),
            },
        );
        assert_eq!(
            env.app.album_detail.tracks_error.as_deref(),
            Some(strings.album_tracks_load_failed)
        );
        assert!(!env.app.album_detail.loading);
        assert!(env.app.album_requests.is_none());
        env.app.back();
        assert_eq!(env.app.view, View::Album(45));
    }

    #[test]
    fn artist_responses_while_away_apply_to_retained_detail_and_settle() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_playback_env(&dir, signed_in_config());
        mark_home_loaded(&mut env.app);
        let strings = i18n::strings(env.app.lang);

        // A: all six responses land while on Home; Back shows data with no reload.
        env.app.open_artist(77, "Daft Punk".to_owned());
        let requests = requests_since(&mut env.api_cmds);
        let profile = req_id_for(&requests, |r| matches!(r, ApiRequest::Artist { id: 77 }));
        let top = req_id_for(&requests, |r| {
            matches!(r, ApiRequest::ArtistTopTracks { id: 77 })
        });
        let albums = req_id_for(&requests, |r| {
            matches!(
                r,
                ApiRequest::ArtistAlbums {
                    id: 77,
                    kind: AlbumKind::Albums
                }
            )
        });
        let eps = req_id_for(&requests, |r| {
            matches!(
                r,
                ApiRequest::ArtistAlbums {
                    id: 77,
                    kind: AlbumKind::Eps
                }
            )
        });
        let singles = req_id_for(&requests, |r| {
            matches!(
                r,
                ApiRequest::ArtistAlbums {
                    id: 77,
                    kind: AlbumKind::Singles
                }
            )
        });
        let bio = req_id_for(&requests, |r| matches!(r, ApiRequest::ArtistBio { id: 77 }));
        env.app.open_view(View::Home);
        respond_ok(
            &mut env.app,
            profile,
            ApiPayload::ArtistProfile(ArtistProfile {
                id: 77,
                name: "Daft Punk (Canonical)".to_owned(),
                picture: Some("pic-77".to_owned()),
            }),
        );
        assert_eq!(env.app.artist_detail.name, "Daft Punk (Canonical)");
        assert!(env.app.artist_detail.loading);
        respond_ok(
            &mut env.app,
            top,
            ApiPayload::Tracks(vec![sample_track(1, 100)]),
        );
        respond_ok(
            &mut env.app,
            albums,
            ApiPayload::Albums(vec![sample_album(10, "Discovery")]),
        );
        respond_ok(
            &mut env.app,
            eps,
            ApiPayload::Albums(vec![sample_album(11, "EP One")]),
        );
        respond_ok(
            &mut env.app,
            singles,
            ApiPayload::Albums(vec![sample_album(12, "Single One")]),
        );
        assert!(
            env.app.artist_detail.loading,
            "bio is still pending while away"
        );
        respond_ok(&mut env.app, bio, ApiPayload::Bio("French duo".to_owned()));
        assert_eq!(env.app.view, View::Home);
        assert_eq!(env.app.artist_detail.picture.as_deref(), Some("pic-77"));
        assert_eq!(env.app.artist_detail.bio.as_deref(), Some("French duo"));
        assert_eq!(env.app.artist_detail.top_tracks.len(), 1);
        assert_eq!(env.app.artist_detail.albums.len(), 1);
        assert_eq!(env.app.artist_detail.eps.len(), 1);
        assert_eq!(env.app.artist_detail.singles.len(), 1);
        assert!(!env.app.artist_detail.loading);
        assert!(env.app.artist_detail.error.is_none());
        assert!(env.app.artist_requests.is_none());
        env.app.back();
        assert_eq!(
            env.app.view,
            View::Artist {
                id: 77,
                name: "Daft Punk".to_owned()
            }
        );
        assert!(env.app.artist_detail_matches(77));
        assert!(!env.app.artist_detail.loading);
        assert_eq!(env.app.artist_detail.bio.as_deref(), Some("French duo"));
        assert!(
            requests_since(&mut env.api_cmds).is_empty(),
            "Back to a settled retained artist must not reload"
        );

        // B: partial responses land while away; one section fails. Loading
        // settles once every section settles and errors stay retryable.
        env.app.open_artist(78, "Artist B".to_owned());
        let requests = requests_since(&mut env.api_cmds);
        let profile_b = req_id_for(&requests, |r| matches!(r, ApiRequest::Artist { id: 78 }));
        let top_b = req_id_for(&requests, |r| {
            matches!(r, ApiRequest::ArtistTopTracks { id: 78 })
        });
        let albums_b = req_id_for(&requests, |r| {
            matches!(
                r,
                ApiRequest::ArtistAlbums {
                    id: 78,
                    kind: AlbumKind::Albums
                }
            )
        });
        let eps_b = req_id_for(&requests, |r| {
            matches!(
                r,
                ApiRequest::ArtistAlbums {
                    id: 78,
                    kind: AlbumKind::Eps
                }
            )
        });
        let singles_b = req_id_for(&requests, |r| {
            matches!(
                r,
                ApiRequest::ArtistAlbums {
                    id: 78,
                    kind: AlbumKind::Singles
                }
            )
        });
        let bio_b = req_id_for(&requests, |r| matches!(r, ApiRequest::ArtistBio { id: 78 }));
        env.app.open_view(View::Home);
        respond_ok(
            &mut env.app,
            profile_b,
            ApiPayload::ArtistProfile(ArtistProfile {
                id: 78,
                name: "Artist B".to_owned(),
                picture: None,
            }),
        );
        respond_ok(
            &mut env.app,
            top_b,
            ApiPayload::Tracks(vec![sample_track(2, 110)]),
        );
        respond_err(
            &mut env.app,
            albums_b,
            ApiError::Api {
                status: 500,
                message: "boom".into(),
            },
        );
        assert_eq!(
            env.app.artist_detail.error.as_deref(),
            Some(strings.artist_load_failed)
        );
        assert!(
            env.app.artist_detail.loading,
            "remaining sections are still pending"
        );
        respond_ok(
            &mut env.app,
            eps_b,
            ApiPayload::Albums(vec![sample_album(21, "EP B")]),
        );
        respond_ok(
            &mut env.app,
            singles_b,
            ApiPayload::Albums(vec![sample_album(22, "Single B")]),
        );
        respond_ok(&mut env.app, bio_b, ApiPayload::Bio("Bio B".to_owned()));
        assert!(!env.app.artist_detail.loading);
        assert!(env.app.artist_requests.is_none());
        assert_eq!(
            env.app.artist_detail.error.as_deref(),
            Some(strings.artist_load_failed)
        );
        assert!(env.app.artist_detail.albums.is_empty());
        assert_eq!(env.app.artist_detail.eps.len(), 1);
        assert_eq!(env.app.artist_detail.singles.len(), 1);
        assert_eq!(env.app.artist_detail.top_tracks.len(), 1);
        env.app.back();
        assert_eq!(
            env.app.view,
            View::Artist {
                id: 78,
                name: "Artist B".to_owned()
            }
        );
        assert!(!env.app.artist_detail.loading);
        assert!(env.app.artist_detail.error.is_some());
        assert!(requests_since(&mut env.api_cmds).is_empty());

        // C: only the optional bio fails while away -> no page error, settled loading.
        env.app.open_artist(79, "Artist C".to_owned());
        let requests = requests_since(&mut env.api_cmds);
        let profile_c = req_id_for(&requests, |r| matches!(r, ApiRequest::Artist { id: 79 }));
        let top_c = req_id_for(&requests, |r| {
            matches!(r, ApiRequest::ArtistTopTracks { id: 79 })
        });
        let albums_c = req_id_for(&requests, |r| {
            matches!(
                r,
                ApiRequest::ArtistAlbums {
                    id: 79,
                    kind: AlbumKind::Albums
                }
            )
        });
        let eps_c = req_id_for(&requests, |r| {
            matches!(
                r,
                ApiRequest::ArtistAlbums {
                    id: 79,
                    kind: AlbumKind::Eps
                }
            )
        });
        let singles_c = req_id_for(&requests, |r| {
            matches!(
                r,
                ApiRequest::ArtistAlbums {
                    id: 79,
                    kind: AlbumKind::Singles
                }
            )
        });
        let bio_c = req_id_for(&requests, |r| matches!(r, ApiRequest::ArtistBio { id: 79 }));
        env.app.open_view(View::Home);
        respond_err(
            &mut env.app,
            bio_c,
            ApiError::Api {
                status: 404,
                message: "no bio".into(),
            },
        );
        respond_ok(
            &mut env.app,
            profile_c,
            ApiPayload::ArtistProfile(ArtistProfile {
                id: 79,
                name: "Artist C".to_owned(),
                picture: None,
            }),
        );
        respond_ok(
            &mut env.app,
            top_c,
            ApiPayload::Tracks(vec![sample_track(3, 120)]),
        );
        respond_ok(&mut env.app, albums_c, ApiPayload::Albums(vec![]));
        respond_ok(&mut env.app, eps_c, ApiPayload::Albums(vec![]));
        respond_ok(&mut env.app, singles_c, ApiPayload::Albums(vec![]));
        assert!(!env.app.artist_detail.loading);
        assert!(env.app.artist_detail.error.is_none());
        assert!(env.app.artist_detail.bio.is_none());
        assert!(env.app.artist_requests.is_none());
        env.app.back();
        assert_eq!(
            env.app.view,
            View::Artist {
                id: 79,
                name: "Artist C".to_owned()
            }
        );
        assert!(!env.app.artist_detail.loading);
        assert!(env.app.artist_detail.error.is_none());
    }

    #[test]
    fn artist_dispatch_failure_on_closed_worker_surfaces_error_and_no_spinner() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_playback_env(&dir, signed_in_config());
        let strings = i18n::strings(env.app.lang);
        drop(env.api_cmds);
        env.app.open_artist(77, "Daft Punk".to_owned());
        assert_eq!(
            env.app.view,
            View::Artist {
                id: 77,
                name: "Daft Punk".to_owned()
            }
        );
        assert!(
            !env.app.artist_detail.loading,
            "closed worker must not leave a loading spinner"
        );
        assert_eq!(
            env.app.artist_detail.error.as_deref(),
            Some(strings.artist_load_failed)
        );
        assert!(env.app.artist_requests.is_none());
        assert!(env.app.artist_detail.picture.is_none());
        assert!(env.app.artist_detail.top_tracks.is_empty());
    }

    #[test]
    fn radio_stream_failure_or_mpv_error_before_started_never_toasts_radio_started() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_playback_env(&dir, signed_in_config());
        let strings = i18n::strings(env.app.lang);
        let radio_started = strings.radio_started;
        let stream_error = strings.stream_error;

        // Stream resolution fails for the radio's first track.
        env.app.start_radio_track(5);
        let requests = requests_since(&mut env.api_cmds);
        respond_ok(
            &mut env.app,
            requests[0].0,
            ApiPayload::Tracks(vec![sample_track(11, 100), sample_track(12, 120)]),
        );
        assert_eq!(env.app.queue.current().map(|t| t.id), Some(11));
        let (resolve_id, resolve_req) = expect_api_request(&mut env.api_cmds);
        assert!(matches!(
            resolve_req,
            ApiRequest::ResolveStream { track_id: 11, .. }
        ));
        respond_err(
            &mut env.app,
            resolve_id,
            ApiError::Api {
                status: 500,
                message: "boom".into(),
            },
        );
        assert!(
            env.app.toasts.items.iter().any(|t| t.text == stream_error),
            "the stream failure itself is surfaced"
        );
        assert!(
            !env.app.toasts.items.iter().any(|t| t.text == radio_started),
            "a failed stream before Started must never toast radio_started"
        );

        // Even when the fallback next radio track later resolves and starts,
        // the unconfirmed radio attempt never produces the success toast.
        let (next_resolve_id, next_req) = expect_api_request(&mut env.api_cmds);
        assert!(matches!(
            next_req,
            ApiRequest::ResolveStream { track_id: 12, .. }
        ));
        respond_stream(&mut env, next_resolve_id, sample_stream(StreamCodec::Flac));
        let _ = drain_player_cmds(&mut env.player_cmds);
        env.app.handle_player_event(PlayerEvent::Started {
            token: env.app.playback.attempt,
        });
        assert_eq!(env.app.playback.status, PlaybackStatus::Playing);
        assert!(
            !env.app.toasts.items.iter().any(|t| t.text == radio_started),
            "radio_started must stay cleared after a pre-Started failure"
        );

        // mpv reports an error after Play dispatch but before Started.
        let dir2 = tempfile::tempdir().unwrap();
        let mut env2 = test_playback_env(&dir2, signed_in_config());
        env2.app.start_radio_artist(3);
        let requests = requests_since(&mut env2.api_cmds);
        respond_ok(
            &mut env2.app,
            requests[0].0,
            ApiPayload::Tracks(vec![sample_track(21, 100)]),
        );
        let (resolve_id, _) = expect_api_request(&mut env2.api_cmds);
        respond_stream(&mut env2, resolve_id, sample_stream(StreamCodec::Flac));
        let _ = drain_player_cmds(&mut env2.player_cmds);
        assert!(
            !env2
                .app
                .toasts
                .items
                .iter()
                .any(|t| t.text == radio_started)
        );
        env2.app
            .handle_player_event(PlayerEvent::Error("decode failed".into()));
        assert!(matches!(env2.app.playback.status, PlaybackStatus::Error(_)));
        let _ = drain_player_cmds(&mut env2.player_cmds);
        env2.app.handle_player_event(PlayerEvent::Started {
            token: env2.app.playback.attempt,
        });
        assert!(
            !env2
                .app
                .toasts
                .items
                .iter()
                .any(|t| t.text == radio_started),
            "mpv error before Started must never show radio_started"
        );
    }

    #[test]
    fn radio_intent_superseded_by_user_playback_or_newer_radio_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_playback_env(&dir, signed_in_config());
        let strings = i18n::strings(env.app.lang);
        let radio_started = strings.radio_started;

        // 1. User play_now while the radio request is pending: the delayed
        //    radio success must not replace the user's selection or toast.
        let user_track = sample_track(50, 90);
        env.app.start_radio_track(1);
        let requests = requests_since(&mut env.api_cmds);
        let radio1 = requests[0].0;
        env.app.play_now(&[user_track.clone()], 0, false);
        let _ = requests_since(&mut env.api_cmds);
        respond_ok(
            &mut env.app,
            radio1,
            ApiPayload::Tracks(vec![sample_track(101, 100)]),
        );
        assert_eq!(
            env.app.queue.current().map(|t| t.id),
            Some(50),
            "stale radio must not replace the user's play_now queue"
        );
        assert_eq!(env.app.queue.len(), 1);
        assert_eq!(env.app.playback.track.as_ref().map(|t| t.id), Some(50));
        assert!(
            env.app.toasts.items.is_empty(),
            "stale radio success must not toast: {:?}",
            env.app
                .toasts
                .items
                .iter()
                .map(|t| t.text.as_str())
                .collect::<Vec<_>>()
        );

        // 2. Enqueuing tracks while radio is pending also invalidates it;
        //    a delayed error/empty response is ignored too (no error toast).
        let _ = requests_since(&mut env.api_cmds);
        env.app.start_radio_track(2);
        let requests = requests_since(&mut env.api_cmds);
        let radio2 = requests[0].0;
        env.app.enqueue_tracks(&[sample_track(51, 80)]);
        respond_err(
            &mut env.app,
            radio2,
            ApiError::Api {
                status: 500,
                message: "boom".into(),
            },
        );
        assert!(
            env.app.toasts.items.is_empty(),
            "stale radio error must not toast"
        );
        assert_eq!(
            env.app.queue.len(),
            2,
            "the user's enqueued tracks must survive"
        );

        // 3. play_next_track also invalidates a pending radio request.
        let _ = requests_since(&mut env.api_cmds);
        env.app.start_radio_track(21);
        let requests = requests_since(&mut env.api_cmds);
        let radio21 = requests[0].0;
        env.app.play_next_track(&sample_track(52, 70));
        respond_ok(
            &mut env.app,
            radio21,
            ApiPayload::Tracks(vec![sample_track(102, 100)]),
        );
        assert_eq!(
            env.app
                .queue
                .playback_order()
                .iter()
                .map(|t| t.id)
                .collect::<Vec<_>>(),
            vec![50, 52, 51]
        );
        assert!(env.app.toasts.items.is_empty());

        // 4. Manual next invalidates the pending radio request.
        let _ = requests_since(&mut env.api_cmds);
        env.app.start_radio_track(22);
        let requests = requests_since(&mut env.api_cmds);
        let radio22 = requests[0].0;
        env.app.next_manual();
        let _ = requests_since(&mut env.api_cmds);
        respond_ok(
            &mut env.app,
            radio22,
            ApiPayload::Tracks(vec![sample_track(103, 100)]),
        );
        assert_eq!(env.app.queue.current().map(|t| t.id), Some(52));
        assert!(
            !env.app.toasts.items.iter().any(|t| t.text == radio_started),
            "superseded radio must not toast"
        );

        // 5. Newer radio supersedes older radio; the older response is
        //    ignored and the newer one replaces the queue and plays.
        let dir2 = tempfile::tempdir().unwrap();
        let mut env2 = test_playback_env(&dir2, signed_in_config());
        env2.app.start_radio_track(3);
        let requests = requests_since(&mut env2.api_cmds);
        let radio_a = requests[0].0;
        env2.app.start_radio_artist(4);
        let requests = requests_since(&mut env2.api_cmds);
        let radio_b = requests[0].0;
        respond_ok(
            &mut env2.app,
            radio_a,
            ApiPayload::Tracks(vec![sample_track(201, 100)]),
        );
        assert!(
            env2.app.queue.is_empty(),
            "superseded radio A must not replace the queue"
        );
        assert!(env2.app.toasts.items.is_empty());
        respond_ok(
            &mut env2.app,
            radio_b,
            ApiPayload::Tracks(vec![sample_track(202, 100), sample_track(203, 110)]),
        );
        assert_eq!(
            env2.app
                .queue
                .playback_order()
                .iter()
                .map(|t| t.id)
                .collect::<Vec<_>>(),
            vec![202, 203],
            "the current radio replaces the queue"
        );
        assert_eq!(env2.app.queue.current().map(|t| t.id), Some(202));
        assert_eq!(env2.app.playback.status, PlaybackStatus::Loading);
        assert!(
            !env2
                .app
                .toasts
                .items
                .iter()
                .any(|t| t.text == radio_started),
            "no success toast before playback is confirmed"
        );
        let (resolve_id, _) = expect_api_request(&mut env2.api_cmds);
        respond_stream(&mut env2, resolve_id, sample_stream(StreamCodec::Flac));
        let _ = drain_player_cmds(&mut env2.player_cmds);
        env2.app.handle_player_event(PlayerEvent::Started {
            token: env2.app.playback.attempt,
        });
        assert_eq!(env2.app.playback.status, PlaybackStatus::Playing);
        assert_eq!(
            env2.app
                .toasts
                .items
                .last()
                .map(|t| (t.level, t.text.as_str())),
            Some((crate::ui::toast::ToastLevel::Success, strings.radio_started))
        );
        let toast_count = env2.app.toasts.items.len();
        env2.app.handle_player_event(PlayerEvent::Started {
            token: env2.app.playback.attempt,
        });
        assert_eq!(
            env2.app.toasts.items.len(),
            toast_count,
            "a duplicate Started must not repeat radio_started"
        );

        // 6. A newer radio request on top of playing playback is still
        //    current and replaces the queue when it returns.
        let _ = requests_since(&mut env2.api_cmds);
        env2.app.start_radio_track(6);
        let requests = requests_since(&mut env2.api_cmds);
        respond_ok(
            &mut env2.app,
            requests[0].0,
            ApiPayload::Tracks(vec![sample_track(204, 90)]),
        );
        assert_eq!(
            env2.app
                .queue
                .playback_order()
                .iter()
                .map(|t| t.id)
                .collect::<Vec<_>>(),
            vec![204]
        );
        assert_eq!(env2.app.queue.current().map(|t| t.id), Some(204));
        assert_eq!(env2.app.playback.status, PlaybackStatus::Loading);
        assert_eq!(env2.app.playback.track.as_ref().map(|t| t.id), Some(204));
    }

    #[test]
    fn starting_new_radio_clears_previous_radio_confirmation() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_playback_env(&dir, signed_in_config());
        let strings = i18n::strings(env.app.lang);
        let radio_started = strings.radio_started;

        // Radio A returns tracks and arms its playback confirmation.
        env.app.start_radio_track(1);
        let requests = requests_since(&mut env.api_cmds);
        respond_ok(
            &mut env.app,
            requests[0].0,
            ApiPayload::Tracks(vec![sample_track(11, 100)]),
        );
        assert_eq!(env.app.queue.current().map(|t| t.id), Some(11));
        let (resolve_a, _) = expect_api_request(&mut env.api_cmds);

        // Requesting radio B before A emits Started must clear A's pending
        // confirmation without stopping the current playback.
        env.app.start_radio_artist(2);
        let requests = requests_since(&mut env.api_cmds);
        assert!(matches!(
            requests[0].1,
            ApiRequest::RadioArtist { artist_id: 2 }
        ));
        let radio_b = requests[0].0;

        // A's stream resolves and A emits Started while B is still pending:
        // this must NOT show the radio success toast.
        respond_stream(&mut env, resolve_a, sample_stream(StreamCodec::Flac));
        let _ = drain_player_cmds(&mut env.player_cmds);
        env.app.handle_player_event(PlayerEvent::Started {
            token: env.app.playback.attempt,
        });
        assert!(
            !env.app.toasts.items.iter().any(|t| t.text == radio_started),
            "requesting radio B must clear radio A's pending confirmation"
        );

        // B's response replaces the queue and B's own Started toasts normally.
        respond_ok(
            &mut env.app,
            radio_b,
            ApiPayload::Tracks(vec![sample_track(21, 120)]),
        );
        assert_eq!(env.app.queue.current().map(|t| t.id), Some(21));
        let (resolve_b, _) = expect_api_request(&mut env.api_cmds);
        respond_stream(&mut env, resolve_b, sample_stream(StreamCodec::Flac));
        let _ = drain_player_cmds(&mut env.player_cmds);
        env.app.handle_player_event(PlayerEvent::Started {
            token: env.app.playback.attempt,
        });
        assert_eq!(env.app.playback.status, PlaybackStatus::Playing);
        assert_eq!(
            env.app
                .toasts
                .items
                .last()
                .map(|t| (t.level, t.text.as_str())),
            Some((crate::ui::toast::ToastLevel::Success, strings.radio_started)),
            "radio B confirmation still works after clearing A"
        );

        // Same clearing behavior when the replacement is dispatched through
        // `start_radio_track` (the artist dispatcher was exercised above).
        let dir2 = tempfile::tempdir().unwrap();
        let mut env2 = test_playback_env(&dir2, signed_in_config());
        env2.app.start_radio_artist(9);
        let requests = requests_since(&mut env2.api_cmds);
        respond_ok(
            &mut env2.app,
            requests[0].0,
            ApiPayload::Tracks(vec![sample_track(31, 100)]),
        );
        let (resolve_a2, _) = expect_api_request(&mut env2.api_cmds);
        env2.app.start_radio_track(10);
        let requests = requests_since(&mut env2.api_cmds);
        assert!(matches!(
            requests[0].1,
            ApiRequest::RadioTrack { track_id: 10 }
        ));
        let radio_b2 = requests[0].0;
        respond_stream(&mut env2, resolve_a2, sample_stream(StreamCodec::Flac));
        let _ = drain_player_cmds(&mut env2.player_cmds);
        env2.app.handle_player_event(PlayerEvent::Started {
            token: env2.app.playback.attempt,
        });
        assert!(
            !env2
                .app
                .toasts
                .items
                .iter()
                .any(|t| t.text == radio_started),
            "requesting track radio must clear the previous station's confirmation"
        );
        respond_ok(
            &mut env2.app,
            radio_b2,
            ApiPayload::Tracks(vec![sample_track(41, 110)]),
        );
        let (resolve_b2, _) = expect_api_request(&mut env2.api_cmds);
        respond_stream(&mut env2, resolve_b2, sample_stream(StreamCodec::Flac));
        let _ = drain_player_cmds(&mut env2.player_cmds);
        env2.app.handle_player_event(PlayerEvent::Started {
            token: env2.app.playback.attempt,
        });
        assert_eq!(env2.app.playback.status, PlaybackStatus::Playing);
        assert_eq!(
            env2.app
                .toasts
                .items
                .last()
                .map(|t| (t.level, t.text.as_str())),
            Some((crate::ui::toast::ToastLevel::Success, strings.radio_started)),
            "the replacement track radio still confirms on its own Started"
        );
    }

    #[test]
    fn radio_responses_only_update_connectivity_while_current() {
        // Stale transport failure after the user selected other playback must
        // not mark the app offline.
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_playback_env(&dir, signed_in_config());
        let user_track = sample_track(50, 90);
        env.app.start_radio_track(1);
        let requests = requests_since(&mut env.api_cmds);
        let radio1 = requests[0].0;
        env.app.play_now(&[user_track], 0, false);
        let _ = requests_since(&mut env.api_cmds);
        respond_err(&mut env.app, radio1, ApiError::Transport("timeout".into()));
        assert!(
            !env.app.offline,
            "a superseded radio failure must not mark the app offline"
        );
        assert_eq!(env.app.queue.current().map(|t| t.id), Some(50));

        // A current radio failure still updates connectivity as before; a
        // stale success must not clear that newer offline state.
        let dir2 = tempfile::tempdir().unwrap();
        let mut env2 = test_playback_env(&dir2, signed_in_config());
        env2.app.start_radio_track(2);
        let requests = requests_since(&mut env2.api_cmds);
        respond_err(
            &mut env2.app,
            requests[0].0,
            ApiError::Transport("offline".into()),
        );
        assert!(
            env2.app.offline,
            "the current radio request still updates connectivity"
        );

        env2.app.start_radio_track(3);
        let requests = requests_since(&mut env2.api_cmds);
        let stale_ok = requests[0].0;
        env2.app.play_now(&[sample_track(51, 90)], 0, false);
        let _ = requests_since(&mut env2.api_cmds);
        respond_ok(
            &mut env2.app,
            stale_ok,
            ApiPayload::Tracks(vec![sample_track(52, 100)]),
        );
        assert!(
            env2.app.offline,
            "a superseded radio success must not clear a newer offline state"
        );
        assert_eq!(env2.app.queue.current().map(|t| t.id), Some(51));

        // The current radio request's success still clears offline.
        env2.app.start_radio_track(4);
        let requests = requests_since(&mut env2.api_cmds);
        respond_ok(
            &mut env2.app,
            requests[0].0,
            ApiPayload::Tracks(vec![sample_track(53, 100)]),
        );
        assert!(
            !env2.app.offline,
            "the current radio success still updates connectivity"
        );
        assert_eq!(env2.app.queue.current().map(|t| t.id), Some(53));
    }

    #[test]
    fn artist_disconnect_with_bio_only_pending_keeps_content_without_page_error() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_playback_env(&dir, signed_in_config());
        let strings = i18n::strings(env.app.lang);
        env.app.open_artist(77, "Daft Punk".to_owned());
        let requests = requests_since(&mut env.api_cmds);
        let profile = req_id_for(&requests, |r| matches!(r, ApiRequest::Artist { id: 77 }));
        let top = req_id_for(&requests, |r| {
            matches!(r, ApiRequest::ArtistTopTracks { id: 77 })
        });
        let albums = req_id_for(&requests, |r| {
            matches!(
                r,
                ApiRequest::ArtistAlbums {
                    id: 77,
                    kind: AlbumKind::Albums
                }
            )
        });
        let eps = req_id_for(&requests, |r| {
            matches!(
                r,
                ApiRequest::ArtistAlbums {
                    id: 77,
                    kind: AlbumKind::Eps
                }
            )
        });
        let singles = req_id_for(&requests, |r| {
            matches!(
                r,
                ApiRequest::ArtistAlbums {
                    id: 77,
                    kind: AlbumKind::Singles
                }
            )
        });
        let bio = req_id_for(&requests, |r| matches!(r, ApiRequest::ArtistBio { id: 77 }));

        respond_ok(
            &mut env.app,
            profile,
            ApiPayload::ArtistProfile(ArtistProfile {
                id: 77,
                name: "Daft Punk".to_owned(),
                picture: Some("pic-77".to_owned()),
            }),
        );
        respond_ok(
            &mut env.app,
            top,
            ApiPayload::Tracks(vec![sample_track(1, 100)]),
        );
        respond_ok(
            &mut env.app,
            albums,
            ApiPayload::Albums(vec![sample_album(10, "Discovery")]),
        );
        respond_ok(&mut env.app, eps, ApiPayload::Albums(vec![]));
        respond_ok(&mut env.app, singles, ApiPayload::Albums(vec![]));
        assert!(
            env.app.artist_detail.loading,
            "only the optional biography is still pending"
        );
        assert!(env.app.artist_detail.error.is_none());
        assert!(env.app.pending.contains_key(&bio));

        // Worker disconnects while only the nonfatal biography is pending.
        drop(env.api_tx);
        env.app.drain_api_events();
        assert!(
            !env.app.artist_detail.loading,
            "bio-only pending state must settle loading on disconnect"
        );
        assert!(
            env.app.artist_detail.error.is_none(),
            "optional biography pending must not raise the artist page error"
        );
        assert_eq!(env.app.artist_detail.picture.as_deref(), Some("pic-77"));
        assert_eq!(env.app.artist_detail.top_tracks.len(), 1);
        assert_eq!(env.app.artist_detail.albums.len(), 1);
        assert!(env.app.artist_requests.is_none());
        assert!(env.app.pending.is_empty());

        // Required sections still pending + bio settled: disconnect DOES set
        // the retryable page error.
        let dir2 = tempfile::tempdir().unwrap();
        let mut env2 = test_playback_env(&dir2, signed_in_config());
        env2.app.open_artist(78, "Artist B".to_owned());
        let requests = requests_since(&mut env2.api_cmds);
        let bio2 = req_id_for(&requests, |r| matches!(r, ApiRequest::ArtistBio { id: 78 }));
        respond_ok(&mut env2.app, bio2, ApiPayload::Bio("Bio B".to_owned()));
        assert!(env2.app.artist_detail.loading);
        drop(env2.api_tx);
        env2.app.drain_api_events();
        assert!(!env2.app.artist_detail.loading);
        assert_eq!(
            env2.app.artist_detail.error.as_deref(),
            Some(strings.artist_load_failed),
            "required sections pending at disconnect must still surface Retry"
        );
        assert!(env2.app.artist_requests.is_none());
        assert!(env2.app.pending.is_empty());
    }

    #[test]
    fn radio_old_started_token_cannot_confirm_new_radio_attempt() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_playback_env(&dir, signed_in_config());
        let strings = i18n::strings(env.app.lang);
        let radio_started = strings.radio_started;

        // Initial playback: Play token A is dispatched and awaits Started.
        env.app.play_now(&[sample_track(50, 90)], 0, false);
        let token_a = env.app.playback.attempt;
        let (req_a, _) = expect_api_request(&mut env.api_cmds);
        let _ = drain_player_cmds(&mut env.player_cmds); // Stop + ClearNext
        respond_stream(&mut env, req_a, sample_stream(StreamCodec::Flac));
        let cmds = drain_player_cmds(&mut env.player_cmds);
        assert!(
            matches!(cmds.as_slice(), [PlayerCmd::Play { token, .. }] if *token == token_a),
            "initial Play carries token A: {cmds:?}"
        );
        assert!(env.app.playback.awaiting_start);

        // Radio response replaces the queue and dispatches Play token B.
        env.app.start_radio_track(5);
        let requests = requests_since(&mut env.api_cmds);
        respond_ok(
            &mut env.app,
            requests[0].0,
            ApiPayload::Tracks(vec![sample_track(11, 100), sample_track(12, 110)]),
        );
        let token_b = env.app.playback.attempt;
        assert_ne!(token_a, token_b);
        let (resolve_b, _) = expect_api_request(&mut env.api_cmds);
        let _ = drain_player_cmds(&mut env.player_cmds); // radio Stop + ClearNext
        respond_stream(&mut env, resolve_b, sample_stream(StreamCodec::Flac));
        let cmds = drain_player_cmds(&mut env.player_cmds);
        assert!(
            matches!(cmds.as_slice(), [PlayerCmd::Play { token, .. }] if *token == token_b),
            "radio Play carries token B: {cmds:?}"
        );

        // The previous track's acknowledgment (token A) was already queued:
        // it must neither confirm B nor announce the radio station.
        env.app
            .handle_player_event(PlayerEvent::Started { token: token_a });
        assert_eq!(env.app.playback.status, PlaybackStatus::Loading);
        assert!(
            env.app.playback.awaiting_start,
            "stale Started A must not clear B's await"
        );
        assert_eq!(env.app.queue.current().map(|t| t.id), Some(11));
        assert!(
            !env.app.toasts.items.iter().any(|t| t.text == radio_started),
            "stale Started A must not show radio_started"
        );

        // The matching acknowledgment (token B) confirms playback and toasts.
        env.app
            .handle_player_event(PlayerEvent::Started { token: token_b });
        assert_eq!(env.app.playback.status, PlaybackStatus::Playing);
        assert!(!env.app.playback.awaiting_start);
        assert_eq!(
            env.app
                .toasts
                .items
                .last()
                .map(|t| (t.level, t.text.as_str())),
            Some((crate::ui::toast::ToastLevel::Success, strings.radio_started)),
            "Started with token B confirms the radio attempt"
        );
    }

    // ---------------------------------------------------------------------
    // Task 15: Home view (daily, discovery and new-release mixes)
    // ---------------------------------------------------------------------

    fn mix_playlist(uuid: &str, title: &str) -> Playlist {
        Playlist {
            uuid: uuid.to_owned(),
            title: title.to_owned(),
            ..Default::default()
        }
    }

    fn assert_home_cleared(app: &App) {
        for section in HomeSection::ALL {
            let state = app.home_section(section);
            assert!(state.data.is_none(), "{section:?} data must be cleared");
            assert!(!state.loading, "{section:?} must not stay loading");
            assert!(state.error.is_none(), "{section:?} error must be cleared");
            assert!(!state.is_loaded(), "{section:?} must not read as loaded");
        }
        assert!(app.home_active.iter().all(Option::is_none));
        assert!(app.pending.values().all(|kind| !matches!(
            kind,
            PendingKind::DailyMixes | PendingKind::DiscoveryMixes | PendingKind::NewReleaseMixes
        )));
    }

    #[test]
    fn load_state_is_loaded_only_with_data() {
        let mut state: LoadState<Vec<Playlist>> = LoadState::default();
        assert!(!state.is_loaded(), "default state has no data");
        state.loading = true;
        assert!(!state.is_loaded(), "loading alone is not loaded");
        state.loading = false;
        state.error = Some("failed".to_owned());
        assert!(!state.is_loaded(), "an error without data is not loaded");
        state.data = Some(Vec::new());
        assert!(
            state.is_loaded(),
            "empty Some(Vec) counts as loaded data; only data presence matters"
        );
        state.loading = true;
        state.error = Some("stale".to_owned());
        assert!(
            state.is_loaded(),
            "is_loaded depends only on data being Some"
        );
        let home = HomeState::default();
        assert!(!home.daily.is_loaded());
        assert!(!home.discovery.is_loaded());
        assert!(!home.new_releases.is_loaded());
    }

    #[test]
    fn open_home_view_loads_missing_mix_sections_once_and_handles_responses() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_playback_env(&dir, signed_in_config());
        let strings = i18n::strings(env.app.lang);

        env.app.open_view(View::Home);
        let requests = requests_since(&mut env.api_cmds);
        assert_eq!(requests.len(), 3, "unexpected requests: {requests:?}");
        let daily_req = req_id_for(&requests, |r| matches!(r, ApiRequest::DailyMixes));
        let discovery_req = req_id_for(&requests, |r| matches!(r, ApiRequest::DiscoveryMixes));
        let releases_req = req_id_for(&requests, |r| matches!(r, ApiRequest::NewReleaseMixes));
        assert!(matches!(
            env.app.pending.get(&daily_req),
            Some(PendingKind::DailyMixes)
        ));
        assert!(matches!(
            env.app.pending.get(&discovery_req),
            Some(PendingKind::DiscoveryMixes)
        ));
        assert!(matches!(
            env.app.pending.get(&releases_req),
            Some(PendingKind::NewReleaseMixes)
        ));
        assert!(env.app.home.daily.loading);
        assert!(env.app.home.discovery.loading);
        assert!(env.app.home.new_releases.loading);
        assert!(!env.app.home.daily.is_loaded());

        // Re-entering/loading while in flight never duplicates requests.
        env.app.open_view(View::Home);
        env.app.load_home();
        assert!(requests_since(&mut env.api_cmds).is_empty());

        // Daily loads with data; Discovery loads an empty list (still loaded).
        respond_ok(
            &mut env.app,
            daily_req,
            ApiPayload::Playlists(vec![mix_playlist("d1", "Daily Mix 1")]),
        );
        let daily = &env.app.home.daily;
        assert!(!daily.loading);
        assert!(daily.is_loaded());
        assert!(daily.error.is_none());
        assert_eq!(daily.data.as_ref().unwrap()[0].title, "Daily Mix 1");
        assert!(
            env.app.home.discovery.loading,
            "other sections stay pending"
        );
        respond_ok(&mut env.app, discovery_req, ApiPayload::Playlists(vec![]));
        assert!(
            env.app.home.discovery.is_loaded(),
            "empty list counts as loaded"
        );
        assert!(env.app.home.discovery.data.as_ref().unwrap().is_empty());
        assert!(!env.app.home.discovery.loading);

        // New releases fails: localized error, loading settles, no data.
        respond_err(
            &mut env.app,
            releases_req,
            ApiError::Api {
                status: 500,
                message: "boom".into(),
            },
        );
        let releases = &env.app.home.new_releases;
        assert!(!releases.loading);
        assert!(releases.data.is_none());
        assert!(!releases.is_loaded());
        assert_eq!(releases.error.as_deref(), Some(strings.home_load_failed));
        assert!(env.app.pending.is_empty(), "every pending entry settles");

        // Re-entering Home retries only the failed section.
        env.app.open_view(View::Home);
        let retry = requests_since(&mut env.api_cmds);
        assert_eq!(
            retry.len(),
            1,
            "only the missing section reloads: {retry:?}"
        );
        assert!(matches!(retry[0].1, ApiRequest::NewReleaseMixes));
        assert_eq!(
            env.app.home.new_releases.error, None,
            "retry clears previous error"
        );
        assert!(env.app.home.new_releases.loading);
        respond_ok(
            &mut env.app,
            retry[0].0,
            ApiPayload::Playlists(vec![mix_playlist("n1", "New Arrivals")]),
        );
        assert_eq!(
            env.app.home.new_releases.data.as_ref().unwrap()[0].title,
            "New Arrivals"
        );
        assert!(env.app.home.new_releases.error.is_none());
        assert!(!env.app.home.new_releases.loading);

        // All sections loaded: entering Home again sends nothing.
        env.app.open_view(View::Home);
        assert!(requests_since(&mut env.api_cmds).is_empty());
        assert!(env.app.pending.is_empty());
    }

    #[test]
    fn reload_home_section_forces_only_that_section_and_preserves_cached_data() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_playback_env(&dir, signed_in_config());
        let strings = i18n::strings(env.app.lang);

        env.app.load_home();
        let initial = requests_since(&mut env.api_cmds);
        let daily_req = req_id_for(&initial, |r| matches!(r, ApiRequest::DailyMixes));
        let discovery_req = req_id_for(&initial, |r| matches!(r, ApiRequest::DiscoveryMixes));
        let releases_req = req_id_for(&initial, |r| matches!(r, ApiRequest::NewReleaseMixes));

        // Retry while already loading is a no-op.
        env.app.reload_home_section(HomeSection::Daily);
        assert!(requests_since(&mut env.api_cmds).is_empty());

        respond_ok(
            &mut env.app,
            daily_req,
            ApiPayload::Playlists(vec![mix_playlist("d1", "Daily Mix 1")]),
        );
        respond_ok(
            &mut env.app,
            discovery_req,
            ApiPayload::Playlists(vec![mix_playlist("x1", "Discovery 1")]),
        );
        respond_ok(
            &mut env.app,
            releases_req,
            ApiPayload::Playlists(vec![mix_playlist("n1", "New 1")]),
        );

        // Forced retry of Daily: only Daily is dispatched and cached data
        // stays visible while loading.
        env.app.reload_home_section(HomeSection::Daily);
        let retry = requests_since(&mut env.api_cmds);
        assert_eq!(retry.len(), 1, "only Daily reloads: {retry:?}");
        assert!(matches!(retry[0].1, ApiRequest::DailyMixes));
        assert!(env.app.home.daily.loading);
        assert!(env.app.home.daily.error.is_none());
        assert_eq!(env.app.home.daily.data.as_ref().unwrap()[0].uuid, "d1");
        assert!(!env.app.home.discovery.loading);
        assert!(!env.app.home.new_releases.loading);

        // A failed retry keeps the cached data and records the error.
        respond_err(
            &mut env.app,
            retry[0].0,
            ApiError::Transport("offline".into()),
        );
        assert!(!env.app.home.daily.loading);
        assert_eq!(env.app.home.daily.data.as_ref().unwrap()[0].uuid, "d1");
        assert_eq!(
            env.app.home.daily.error.as_deref(),
            Some(strings.home_load_failed)
        );
        assert!(env.app.home.discovery.error.is_none());
        assert!(env.app.home.new_releases.error.is_none());

        // Retry again succeeds and replaces the cached data.
        env.app.reload_home_section(HomeSection::Daily);
        let retry2 = requests_since(&mut env.api_cmds);
        assert_eq!(retry2.len(), 1);
        assert_eq!(
            env.app.home.daily.error, None,
            "retry clears the previous error as it starts"
        );
        respond_ok(
            &mut env.app,
            retry2[0].0,
            ApiPayload::Playlists(vec![mix_playlist("d2", "Daily Mix 2")]),
        );
        assert_eq!(env.app.home.daily.data.as_ref().unwrap()[0].uuid, "d2");
        assert!(env.app.home.daily.error.is_none());
        assert!(!env.app.home.daily.loading);
        assert!(env.app.home.daily.is_loaded());
    }

    #[test]
    fn home_response_errors_and_unexpected_payloads_are_localized_without_driving_connectivity() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_playback_env(&dir, signed_in_config());
        let strings = i18n::strings(env.app.lang);

        env.app.load_home();
        let requests = requests_since(&mut env.api_cmds);
        let daily_req = req_id_for(&requests, |r| matches!(r, ApiRequest::DailyMixes));
        let discovery_req = req_id_for(&requests, |r| matches!(r, ApiRequest::DiscoveryMixes));
        let releases_req = req_id_for(&requests, |r| matches!(r, ApiRequest::NewReleaseMixes));

        // Home kinds are excluded from session-wide connectivity entirely:
        // neither active nor superseded/stale ids may flip the shared flag.
        for (id, kind) in [
            (daily_req, PendingKind::DailyMixes),
            (discovery_req, PendingKind::DiscoveryMixes),
            (releases_req, PendingKind::NewReleaseMixes),
            (999, PendingKind::DailyMixes),
            (999, PendingKind::DiscoveryMixes),
            (999, PendingKind::NewReleaseMixes),
        ] {
            assert!(
                !env.app.response_updates_connectivity(id, &Some(kind)),
                "Home kinds must never update connectivity (id={id})"
            );
        }

        // Unexpected payload: localized error, loading settles, not offline.
        respond_ok(&mut env.app, daily_req, ApiPayload::Unit);
        assert!(!env.app.home.daily.loading);
        assert!(env.app.home.daily.data.is_none());
        assert_eq!(
            env.app.home.daily.error.as_deref(),
            Some(strings.home_load_failed)
        );
        assert!(!env.app.offline);

        // Transport failure on a Home mix is section-local: localized error,
        // no data, and the shared offline flag stays false.
        respond_err(
            &mut env.app,
            discovery_req,
            ApiError::Transport("offline".into()),
        );
        assert_eq!(
            env.app.home.discovery.error.as_deref(),
            Some(strings.home_load_failed)
        );
        assert!(!env.app.home.discovery.loading);
        assert!(env.app.home.discovery.data.is_none());
        assert!(
            !env.app.offline,
            "Home transport errors must not mark the shell offline"
        );

        // A non-transport API error also leaves connectivity untouched.
        respond_err(
            &mut env.app,
            releases_req,
            ApiError::Api {
                status: 401,
                message: "nope".into(),
            },
        );
        assert_eq!(
            env.app.home.new_releases.error.as_deref(),
            Some(strings.home_load_failed)
        );
        assert!(!env.app.offline);

        // A successful section retry populates it and stays section-local.
        env.app.reload_home_section(HomeSection::Daily);
        let retry = requests_since(&mut env.api_cmds);
        assert_eq!(retry.len(), 1);
        respond_ok(
            &mut env.app,
            retry[0].0,
            ApiPayload::Playlists(vec![mix_playlist("d1", "Daily Mix 1")]),
        );
        assert!(!env.app.offline);
        assert_eq!(env.app.home.daily.error, None);
        assert!(env.app.home.daily.is_loaded());

        // Even when another endpoint genuinely marked the shell offline, a
        // Home success must not clear it.
        env.app.handle_api_event(ApiEvent::Connectivity {
            session_generation: 1,
            offline: true,
        });
        assert!(env.app.offline);
        env.app.reload_home_section(HomeSection::Discovery);
        let discovery_retry = requests_since(&mut env.api_cmds);
        assert_eq!(discovery_retry.len(), 1);
        respond_ok(
            &mut env.app,
            discovery_retry[0].0,
            ApiPayload::Playlists(vec![mix_playlist("x1", "Discovery 1")]),
        );
        assert!(
            env.app.offline,
            "a Home success must not clear a genuine offline state"
        );
        assert!(env.app.home.discovery.is_loaded());
        assert!(env.app.home.discovery.error.is_none());

        // Non-Home endpoints keep their existing connectivity behavior:
        // a Library transport failure marks offline and its success clears it.
        let dir2 = tempfile::tempdir().unwrap();
        let mut env2 = test_playback_env(&dir2, signed_in_config());
        env2.app.open_library_tab(LibraryTab::Tracks);
        let lib = requests_since(&mut env2.api_cmds);
        let fav_req = req_id_for(&lib, |r| matches!(r, ApiRequest::FavoriteTracks));
        respond_err(
            &mut env2.app,
            fav_req,
            ApiError::Transport("library down".into()),
        );
        assert!(
            env2.app.offline,
            "non-Home transport failures still update connectivity"
        );
        assert!(env2.app.library.errors[LibraryTab::Tracks.index()].is_some());
        env2.app.retry_library_tab(LibraryTab::Tracks);
        let lib_retry = requests_since(&mut env2.api_cmds);
        let fav_retry = req_id_for(&lib_retry, |r| matches!(r, ApiRequest::FavoriteTracks));
        respond_ok(
            &mut env2.app,
            fav_retry,
            ApiPayload::FavoriteTracks(FavoriteTracks::default()),
        );
        assert!(
            !env2.app.offline,
            "non-Home success still clears a transport offline state"
        );
        assert!(env2.app.library.loaded[LibraryTab::Tracks.index()]);
    }

    #[test]
    fn home_transport_error_does_not_mark_offline_or_enter_reconnect_pending_in_refresh_margin() {
        use std::sync::{Arc, Mutex as StdMutex};

        let dir = tempfile::tempdir().unwrap();
        let start = Utc::now();
        let mut cfg = signed_in_config();
        cfg.expires_at = Some((start + TimeDelta::seconds(120)).to_rfc3339());
        let mut env = test_playback_env(&dir, cfg);
        let clock_now = Arc::new(StdMutex::new(start));
        let clock_value = clock_now.clone();
        let clock: ClockFn = Arc::new(move || {
            *clock_value
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
        });
        env.app.set_clock_for_tests(clock);
        let strings = i18n::strings(env.app.lang);

        env.app.load_home();
        let requests = requests_since(&mut env.api_cmds);
        assert_eq!(requests.len(), 3);
        let daily_req = req_id_for(&requests, |r| matches!(r, ApiRequest::DailyMixes));
        let _discovery_req = req_id_for(&requests, |r| matches!(r, ApiRequest::DiscoveryMixes));
        let _releases_req = req_id_for(&requests, |r| matches!(r, ApiRequest::NewReleaseMixes));

        // Advance the clock inside the stored token's 60 s refresh margin:
        // online usage remains valid, but an offline flip would now move the
        // app to reconnect-pending (Login) on the next poll.
        *clock_now
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = start + TimeDelta::seconds(90);
        assert!(env.app.signed_in());
        assert!(env.app.session_usable());
        assert!(!env.app.offline);

        // An active Home mix timing out is a section-local failure only.
        respond_err(
            &mut env.app,
            daily_req,
            ApiError::Transport("mix endpoint timeout".into()),
        );
        assert!(
            !env.app.offline,
            "Home transport failure must not set the shared offline flag"
        );
        assert!(env.app.session_active, "session stays active");
        assert!(!env.app.session_reconnecting);
        assert!(env.app.session_usable());
        assert!(!crate::ui::shell::shows_login(
            &env.app.view,
            env.app.session_usable()
        ));
        assert!(!env.app.home.daily.loading);
        assert_eq!(
            env.app.home.daily.error.as_deref(),
            Some(strings.home_load_failed)
        );
        assert!(env.app.home.daily.data.is_none());

        // Rendering the full shell runs poll_session_expiry: the Home failure
        // must not replace signed-in Home with reconnect-pending Login, and
        // the section's localized error + Retry stay visible.
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1280.0, 1000.0),
            )),
            ..Default::default()
        };
        let output = ctx.run_ui(input, |ui| {
            crate::ui::shell::show(ui, &mut env.app);
        });
        let texts = {
            fn walk(shape: &egui::Shape, out: &mut Vec<String>) {
                match shape {
                    egui::Shape::Text(text) => out.push(text.galley.text().to_owned()),
                    egui::Shape::Vec(shapes) => {
                        for shape in shapes {
                            walk(shape, out);
                        }
                    }
                    _ => {}
                }
            }
            let mut out = Vec::new();
            for clipped in &output.shapes {
                walk(&clipped.shape, &mut out);
            }
            out
        };
        output.drop_without_applying_deltas();
        assert!(
            texts.iter().any(|text| text == strings.home_greeting),
            "shell must keep rendering signed-in Home: {texts:?}"
        );
        assert!(
            texts.iter().any(|text| text == strings.home_load_failed),
            "section-local error must stay visible: {texts:?}"
        );
        assert!(
            texts.iter().any(|text| text == strings.common_retry),
            "section Retry must stay reachable: {texts:?}"
        );
        assert!(
            !texts.iter().any(|text| text == strings.login_title),
            "reconnect-pending Login must not replace Home: {texts:?}"
        );
        assert!(!env.app.offline);
        assert!(env.app.session_active);
        assert!(!env.app.session_reconnecting);
        assert!(env.app.session_usable());
        assert_eq!(env.app.login, LoginUiState::Idle);

        // The section-local Retry works without any session recovery flow.
        env.app.reload_home_section(HomeSection::Daily);
        let retry = requests_since(&mut env.api_cmds);
        assert_eq!(retry.len(), 1);
        assert!(matches!(retry[0].1, ApiRequest::DailyMixes));
        assert!(env.app.home.daily.loading);
        assert_eq!(env.app.home.daily.error, None);
        respond_ok(
            &mut env.app,
            retry[0].0,
            ApiPayload::Playlists(vec![mix_playlist("d1", "Daily Mix 1")]),
        );
        assert!(env.app.home.daily.is_loaded());
        assert!(!env.app.home.daily.loading);
        assert!(env.app.home.daily.error.is_none());
        assert!(!env.app.offline);
        assert!(env.app.session_usable());
    }

    #[test]
    fn home_ignores_stale_generation_and_superseded_responses() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_playback_env(&dir, signed_in_config());

        env.app.load_home();
        let requests = requests_since(&mut env.api_cmds);
        let daily_req = req_id_for(&requests, |r| matches!(r, ApiRequest::DailyMixes));
        let discovery_req = req_id_for(&requests, |r| matches!(r, ApiRequest::DiscoveryMixes));
        let releases_req = req_id_for(&requests, |r| matches!(r, ApiRequest::NewReleaseMixes));

        // Stale session generation: the payload is ignored (no data, no
        // error, connectivity untouched) and the pending Home entry released
        // by the gate settles its section instead of leaving it stuck loading.
        env.app.handle_api_event(ApiEvent::Response {
            id: daily_req,
            session_generation: 99,
            result: Ok(ApiPayload::Playlists(vec![mix_playlist("stale", "Stale")])),
        });
        assert!(!env.app.home.daily.loading);
        assert_eq!(env.app.home_active[HomeSection::Daily.index()], None);
        assert!(env.app.home.daily.data.is_none());
        assert!(env.app.home.daily.error.is_none());
        assert!(!env.app.offline);
        // Only the dropped section settles; other in-flight sections stay so.
        assert!(env.app.home.discovery.loading);
        assert_eq!(
            env.app.home_active[HomeSection::Discovery.index()],
            Some(discovery_req)
        );
        assert!(env.app.home.new_releases.loading);
        assert_eq!(
            env.app.home_active[HomeSection::NewReleases.index()],
            Some(releases_req)
        );

        // Fresh env: Home kinds never update session-wide connectivity, whether
        // active or superseded/stale, while state updates stay gated by the
        // active request ids.
        let dir2 = tempfile::tempdir().unwrap();
        let mut env2 = test_playback_env(&dir2, signed_in_config());
        env2.app.load_home();
        let active = requests_since(&mut env2.api_cmds);
        let daily2 = req_id_for(&active, |r| matches!(r, ApiRequest::DailyMixes));
        let discovery2 = req_id_for(&active, |r| matches!(r, ApiRequest::DiscoveryMixes));
        let releases2 = req_id_for(&active, |r| matches!(r, ApiRequest::NewReleaseMixes));

        assert!(
            !env2
                .app
                .response_updates_connectivity(daily2, &Some(PendingKind::DailyMixes))
        );
        assert!(
            !env2
                .app
                .response_updates_connectivity(999, &Some(PendingKind::DailyMixes))
        );
        assert!(
            !env2
                .app
                .response_updates_connectivity(discovery2, &Some(PendingKind::DiscoveryMixes))
        );
        assert!(
            !env2
                .app
                .response_updates_connectivity(999, &Some(PendingKind::DiscoveryMixes))
        );
        assert!(
            !env2
                .app
                .response_updates_connectivity(releases2, &Some(PendingKind::NewReleaseMixes))
        );
        assert!(
            !env2
                .app
                .response_updates_connectivity(999, &Some(PendingKind::NewReleaseMixes))
        );

        // Generation-1 replies populate the sections.
        respond_ok(
            &mut env2.app,
            daily2,
            ApiPayload::Playlists(vec![mix_playlist("d1", "Daily One")]),
        );
        respond_ok(
            &mut env2.app,
            discovery2,
            ApiPayload::Playlists(vec![mix_playlist("x1", "Discovery One")]),
        );
        // A late duplicate for an already-settled section is not dispatched
        // again: original data stays and no error is raised.
        env2.app.handle_api_event(ApiEvent::Response {
            id: daily2,
            session_generation: 1,
            result: Ok(ApiPayload::Playlists(vec![mix_playlist("late", "Late")])),
        });
        env2.app.handle_api_event(ApiEvent::Response {
            id: discovery2,
            session_generation: 1,
            result: Err(ApiError::Api {
                status: 500,
                message: "late".into(),
            }),
        });
        assert_eq!(env2.app.home.daily.data.as_ref().unwrap()[0].uuid, "d1");
        assert!(env2.app.home.daily.error.is_none());
        assert_eq!(env2.app.home.discovery.data.as_ref().unwrap()[0].uuid, "x1");
        assert!(env2.app.home.discovery.error.is_none());
        assert!(env2.app.home.new_releases.loading);
        assert!(!env2.app.offline);
        let _ = (daily_req, discovery_req, releases_req);
    }

    #[test]
    fn sign_out_expiry_and_fresh_login_reset_home_and_login_reloads_it() {
        // Sign-out clears cached mixes and cannot trigger a load signed out.
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_playback_env(&dir, signed_in_config());
        env.app.load_home();
        let requests = requests_since(&mut env.api_cmds);
        for (id, _) in &requests {
            let payload = match env.app.pending.get(id) {
                Some(PendingKind::DailyMixes) => {
                    ApiPayload::Playlists(vec![mix_playlist("d1", "Daily Mix 1")])
                }
                Some(PendingKind::DiscoveryMixes) => {
                    ApiPayload::Playlists(vec![mix_playlist("x1", "Discovery 1")])
                }
                _ => ApiPayload::Playlists(vec![mix_playlist("n1", "New 1")]),
            };
            respond_ok(&mut env.app, *id, payload);
        }
        assert!(env.app.home.daily.is_loaded());
        env.app.sign_out();
        assert_home_cleared(&env.app);
        assert_eq!(env.app.view, View::Home);
        while let Ok(WorkerCmd::SignOut) = env.api_cmds.try_recv() {}
        assert!(
            requests_since(&mut env.api_cmds).is_empty(),
            "replace_view(Home) on sign-out must not load mixes"
        );
        env.app.open_view(View::Home);
        assert!(requests_since(&mut env.api_cmds).is_empty());

        // Session expiry clears home and ignores in-flight mix responses.
        let dir2 = tempfile::tempdir().unwrap();
        let mut env2 = test_playback_env(&dir2, signed_in_config());
        env2.app.load_home();
        let reqs2 = requests_since(&mut env2.api_cmds);
        let daily2 = req_id_for(&reqs2, |r| matches!(r, ApiRequest::DailyMixes));
        let discovery2 = req_id_for(&reqs2, |r| matches!(r, ApiRequest::DiscoveryMixes));
        respond_ok(
            &mut env2.app,
            discovery2,
            ApiPayload::Playlists(vec![mix_playlist("x1", "Discovery 1")]),
        );
        env2.app.handle_api_event(ApiEvent::SessionExpired {
            session_generation: 1,
            detail: "invalid_grant".to_owned(),
        });
        assert_home_cleared(&env2.app);
        env2.app.handle_api_event(ApiEvent::Response {
            id: daily2,
            session_generation: 1,
            result: Ok(ApiPayload::Playlists(vec![mix_playlist("late", "Late")])),
        });
        assert_home_cleared(&env2.app);
        env2.app.open_view(View::Home);
        assert!(requests_since(&mut env2.api_cmds).is_empty());

        // Fresh login clears the previous account's mixes, then loads Home for
        // the new session exactly once.
        let dir3 = tempfile::tempdir().unwrap();
        let mut env3 = test_playback_env(&dir3, signed_in_config());
        env3.app.load_home();
        let old = requests_since(&mut env3.api_cmds);
        for (id, _) in &old {
            let payload = match env3.app.pending.get(id) {
                Some(PendingKind::DailyMixes) => {
                    ApiPayload::Playlists(vec![mix_playlist("old-d", "Old Daily")])
                }
                Some(PendingKind::DiscoveryMixes) => {
                    ApiPayload::Playlists(vec![mix_playlist("old-x", "Old Discovery")])
                }
                _ => ApiPayload::Playlists(vec![mix_playlist("old-n", "Old New")]),
            };
            respond_ok(&mut env3.app, *id, payload);
        }
        assert!(env3.app.home.daily.is_loaded());
        env3.app.view = View::Album(5);
        env3.app.login = LoginUiState::Requesting;
        env3.app.login_attempt = Some(1);
        env3.app.handle_api_event(ApiEvent::TokensUpdated {
            session_generation: 2,
            login_attempt: Some(1),
            update: login_token_update("new-access", "new-refresh"),
        });
        env3.app.handle_api_event(ApiEvent::LoginFinished {
            attempt_id: 1,
            result: Ok(()),
        });
        wait_for_login_result(&mut env3.app);
        assert_eq!(env3.app.view, View::Home);
        assert!(env3.app.nav_stack.is_empty());
        assert!(env3.app.signed_in());
        assert_eq!(env3.app.session_generation, Some(2));
        let fresh = requests_since(&mut env3.api_cmds);
        assert_eq!(
            fresh.len(),
            3,
            "fresh login loads all three Home sections once: {fresh:?}"
        );
        assert!(
            fresh
                .iter()
                .any(|(_, r)| matches!(r, ApiRequest::DailyMixes))
        );
        assert!(
            fresh
                .iter()
                .any(|(_, r)| matches!(r, ApiRequest::DiscoveryMixes))
        );
        assert!(
            fresh
                .iter()
                .any(|(_, r)| matches!(r, ApiRequest::NewReleaseMixes))
        );
        for section in HomeSection::ALL {
            let state = env3.app.home_section(section);
            assert!(state.loading, "{section:?} loads for the new session");
            assert!(
                state.data.is_none(),
                "previous account's {section:?} data is gone"
            );
            assert!(state.error.is_none());
        }
        let fresh_daily = req_id_for(&fresh, |r| matches!(r, ApiRequest::DailyMixes));
        env3.app.handle_api_event(ApiEvent::Response {
            id: fresh_daily,
            session_generation: 2,
            result: Ok(ApiPayload::Playlists(vec![mix_playlist(
                "new-d",
                "New Daily",
            )])),
        });
        assert_eq!(env3.app.home.daily.data.as_ref().unwrap()[0].uuid, "new-d");
        assert!(!env3.app.home.daily.loading);
    }

    #[test]
    fn gate_dropped_home_responses_settle_loading_and_allow_redispatch() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_playback_env(&dir, signed_in_config());

        // Initial load: Daily gets cached data while Discovery and New
        // Releases stay in flight.
        env.app.open_view(View::Home);
        let initial = requests_since(&mut env.api_cmds);
        assert_eq!(initial.len(), 3);
        let daily_initial = req_id_for(&initial, |r| matches!(r, ApiRequest::DailyMixes));
        let discovery_initial = req_id_for(&initial, |r| matches!(r, ApiRequest::DiscoveryMixes));
        let releases_initial = req_id_for(&initial, |r| matches!(r, ApiRequest::NewReleaseMixes));
        respond_ok(
            &mut env.app,
            daily_initial,
            ApiPayload::Playlists(vec![mix_playlist("cached", "Cached Daily")]),
        );
        assert!(env.app.home.daily.is_loaded());

        // A forced Daily reload is in flight alongside the other two pending
        // sections (cached data stays visible while reloading).
        env.app.reload_home_section(HomeSection::Daily);
        let reload = requests_since(&mut env.api_cmds);
        assert_eq!(reload.len(), 1);
        let daily_reload = reload[0].0;
        assert!(matches!(reload[0].1, ApiRequest::DailyMixes));
        assert!(env.app.home.daily.loading);
        assert_eq!(env.app.home.daily.data.as_ref().unwrap()[0].uuid, "cached");
        assert!(env.app.home.discovery.loading);
        assert!(env.app.home.new_releases.loading);

        // Starting a device login while the session still exists makes
        // `signed_in()` false (unresolved login form) without changing the
        // session generation: every Home response now hits the gate.
        env.app.begin_login();
        assert!(
            !env.app.signed_in(),
            "an unresolved device-login form gates signed-in content"
        );
        assert!(matches!(
            env.api_cmds.try_recv(),
            Ok(WorkerCmd::StartLogin { attempt_id: 1 })
        ));
        let active_before = env.app.home_active;
        assert!(active_before.iter().all(Option::is_some));

        // A dropped response with no released pending kind (unknown/stale id)
        // must not touch the active Home slots.
        env.app.handle_api_event(ApiEvent::Response {
            id: 98_765,
            session_generation: 99,
            result: Ok(ApiPayload::Playlists(vec![mix_playlist("ghost", "Ghost")])),
        });
        assert_eq!(
            env.app.home_active, active_before,
            "an unknown dropped response must not clear Home active ids"
        );
        assert!(env.app.home.daily.loading);
        assert!(env.app.home.discovery.loading);
        assert!(env.app.home.new_releases.loading);

        let strings = i18n::strings(env.app.lang);

        // Daily reload dropped by the gate: pending released, active slot
        // cleared, loading settled, cached data preserved, dropped payload not
        // applied, and a retryable error keeps the inline Retry reachable for
        // the cached section.
        env.app.handle_api_event(ApiEvent::Response {
            id: daily_reload,
            session_generation: 1,
            result: Ok(ApiPayload::Playlists(vec![mix_playlist(
                "dropped",
                "Dropped Daily",
            )])),
        });
        assert!(!env.app.pending.contains_key(&daily_reload));
        assert_eq!(env.app.home_active[HomeSection::Daily.index()], None);
        assert!(!env.app.home.daily.loading);
        assert_eq!(
            env.app.home.daily.error.as_deref(),
            Some(strings.home_load_failed),
            "a cached section dropped by the gate must keep an inline Retry path"
        );
        assert_eq!(env.app.home.daily.data.as_ref().unwrap()[0].uuid, "cached");
        assert!(env.app.home.daily.is_loaded());

        // Discovery initial load dropped by the gate: no data, and no error so
        // it stays eligible for automatic loading once the session is usable.
        env.app.handle_api_event(ApiEvent::Response {
            id: discovery_initial,
            session_generation: 1,
            result: Ok(ApiPayload::Playlists(vec![mix_playlist(
                "dropped-x",
                "Dropped Discovery",
            )])),
        });
        assert!(!env.app.pending.contains_key(&discovery_initial));
        assert_eq!(env.app.home_active[HomeSection::Discovery.index()], None);
        assert!(!env.app.home.discovery.loading);
        assert!(env.app.home.discovery.error.is_none());
        assert!(
            env.app.home.discovery.data.is_none(),
            "dropped payload is not applied"
        );

        // New Releases initial load dropped with a transport error: without
        // data it stays error-free and eligible for automatic retry, and the
        // gate drop does not change connectivity either.
        env.app.handle_api_event(ApiEvent::Response {
            id: releases_initial,
            session_generation: 1,
            result: Err(ApiError::Transport("dropped".into())),
        });
        assert!(!env.app.pending.contains_key(&releases_initial));
        assert_eq!(env.app.home_active[HomeSection::NewReleases.index()], None);
        assert!(!env.app.home.new_releases.loading);
        assert!(
            env.app.home.new_releases.error.is_none(),
            "an uncached gate drop must not record an error"
        );
        assert!(env.app.home.new_releases.data.is_none());
        assert!(
            !env.app.offline,
            "dropped response must not change connectivity"
        );
        assert!(env.app.home_active.iter().all(Option::is_none));

        // Restoring a usable signed-in state (cancel the login form) lets the
        // render-time guard automatically re-dispatch the error-free uncached
        // sections, while the cached section keeps its inline error for Retry.
        env.app.cancel_login();
        assert!(matches!(
            env.api_cmds.try_recv(),
            Ok(WorkerCmd::CancelLogin { attempt_id: 1 })
        ));
        let attempt = env.app.login_attempt.expect("login attempt");
        env.app.handle_api_event(ApiEvent::LoginFinished {
            attempt_id: attempt,
            result: Err(LOGIN_CANCELLED_CODE.to_owned()),
        });
        assert!(env.app.signed_in());
        env.app.ensure_home_loaded();
        let retry = requests_since(&mut env.api_cmds);
        assert_eq!(retry.len(), 2, "missing sections re-dispatch: {retry:?}");
        let discovery_retry = req_id_for(&retry, |r| matches!(r, ApiRequest::DiscoveryMixes));
        let releases_retry = req_id_for(&retry, |r| matches!(r, ApiRequest::NewReleaseMixes));
        assert!(env.app.home.discovery.loading);
        assert!(env.app.home.new_releases.loading);
        assert!(
            !env.app.home.daily.loading,
            "cached section stays settled until explicitly retried"
        );
        assert_eq!(
            env.app.home.daily.error.as_deref(),
            Some(strings.home_load_failed),
            "inline Retry remains available for the cached section"
        );
        assert!(env.app.home.discovery.error.is_none());
        assert!(env.app.home.new_releases.error.is_none());

        // Forced Retry on the cached section clears its error, reloads while
        // keeping cached data, and works again (not stuck loading).
        env.app.reload_home_section(HomeSection::Daily);
        let daily_retry = requests_since(&mut env.api_cmds);
        assert_eq!(daily_retry.len(), 1);
        assert!(matches!(daily_retry[0].1, ApiRequest::DailyMixes));
        assert!(env.app.home.daily.loading);
        assert!(
            env.app.home.daily.error.is_none(),
            "starting Retry clears the inline error"
        );
        assert_eq!(env.app.home.daily.data.as_ref().unwrap()[0].uuid, "cached");

        respond_ok(
            &mut env.app,
            discovery_retry,
            ApiPayload::Playlists(vec![mix_playlist("x2", "Discovery Fresh")]),
        );
        respond_ok(
            &mut env.app,
            releases_retry,
            ApiPayload::Playlists(vec![mix_playlist("n2", "Releases Fresh")]),
        );
        respond_ok(
            &mut env.app,
            daily_retry[0].0,
            ApiPayload::Playlists(vec![mix_playlist("d2", "Daily Fresh")]),
        );
        assert!(env.app.home.daily.is_loaded() && !env.app.home.daily.loading);
        assert_eq!(env.app.home.daily.data.as_ref().unwrap()[0].uuid, "d2");
        assert_eq!(env.app.home.discovery.data.as_ref().unwrap()[0].uuid, "x2");
        assert_eq!(
            env.app.home.new_releases.data.as_ref().unwrap()[0].uuid,
            "n2"
        );
        assert!(env.app.home.daily.error.is_none());
        assert!(env.app.home.discovery.error.is_none());
        assert!(env.app.home.new_releases.error.is_none());
        assert!(env.app.home_active.iter().all(Option::is_none));
        assert!(env.app.pending.is_empty());
    }

    #[test]
    fn home_dispatch_failure_and_worker_disconnect_settle_without_stuck_spinners() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_playback_env(&dir, signed_in_config());
        let strings = i18n::strings(env.app.lang);

        // Closed worker at entry: every section settles with the localized
        // error, no pending entries and no spinner.
        drop(env.api_cmds);
        env.app.open_view(View::Home);
        for section in HomeSection::ALL {
            let state = env.app.home_section(section);
            assert!(
                !state.loading,
                "{section:?} must not spin after dispatch failure"
            );
            assert!(state.data.is_none());
            assert_eq!(
                state.error.as_deref(),
                Some(strings.home_load_failed),
                "{section:?}"
            );
            assert!(!state.is_loaded());
        }
        assert!(env.app.pending.is_empty());
        assert!(env.app.home_active.iter().all(Option::is_none));
        // Retrying on the dead channel stays settled and surfaces the error.
        env.app.reload_home_section(HomeSection::Daily);
        assert!(!env.app.home.daily.loading);
        assert_eq!(
            env.app.home.daily.error.as_deref(),
            Some(strings.home_load_failed)
        );
        assert!(env.app.pending.is_empty());

        // Worker disconnect mid-flight settles loading sections with errors,
        // keeps cached data and releases pending home entries.
        let dir2 = tempfile::tempdir().unwrap();
        let mut env2 = test_playback_env(&dir2, signed_in_config());
        env2.app.load_home();
        let requests = requests_since(&mut env2.api_cmds);
        let daily_req = req_id_for(&requests, |r| matches!(r, ApiRequest::DailyMixes));
        let discovery_req = req_id_for(&requests, |r| matches!(r, ApiRequest::DiscoveryMixes));
        respond_ok(
            &mut env2.app,
            daily_req,
            ApiPayload::Playlists(vec![mix_playlist("d1", "Daily Mix 1")]),
        );
        drop(env2.api_tx);
        env2.app.drain_api_events();
        assert!(
            env2.app.home.daily.is_loaded(),
            "cached section survives disconnect"
        );
        assert!(env2.app.home.daily.error.is_none());
        assert!(!env2.app.home.discovery.loading);
        assert_eq!(
            env2.app.home.discovery.error.as_deref(),
            Some(strings.home_load_failed)
        );
        assert!(env2.app.home.discovery.data.is_none());
        assert!(!env2.app.home.new_releases.loading);
        assert_eq!(
            env2.app.home.new_releases.error.as_deref(),
            Some(strings.home_load_failed)
        );
        assert!(env2.app.pending.is_empty());
        assert!(env2.app.home_active.iter().all(Option::is_none));
        // A late response for a released section cannot resurrect it.
        env2.app.handle_api_event(ApiEvent::Response {
            id: discovery_req,
            session_generation: 1,
            result: Ok(ApiPayload::Playlists(vec![mix_playlist("late", "Late")])),
        });
        assert!(env2.app.home.discovery.data.is_none());
        assert!(!env2.app.home.discovery.loading);
        assert_eq!(
            env2.app.home.discovery.error.as_deref(),
            Some(strings.home_load_failed)
        );

        // Forced reload dispatch failure keeps cached data and surfaces a
        // retryable error.
        let dir3 = tempfile::tempdir().unwrap();
        let mut env3 = test_playback_env(&dir3, signed_in_config());
        env3.app.load_home();
        let reqs3 = requests_since(&mut env3.api_cmds);
        let daily3 = req_id_for(&reqs3, |r| matches!(r, ApiRequest::DailyMixes));
        respond_ok(
            &mut env3.app,
            daily3,
            ApiPayload::Playlists(vec![mix_playlist("d1", "Daily Mix 1")]),
        );
        drop(env3.api_cmds);
        env3.app.reload_home_section(HomeSection::Daily);
        assert!(!env3.app.home.daily.loading);
        assert_eq!(
            env3.app.home.daily.error.as_deref(),
            Some(strings.home_load_failed)
        );
        assert_eq!(env3.app.home.daily.data.as_ref().unwrap()[0].uuid, "d1");
        assert!(
            env3.app.home_active[HomeSection::Daily.index()].is_none(),
            "failed Daily dispatch releases its active request slot"
        );
        assert!(
            !env3
                .app
                .pending
                .values()
                .any(|kind| matches!(kind, PendingKind::DailyMixes)),
            "failed reload registers no pending Daily entry"
        );
    }

    // ---------------------------------------------------------------------
    // Task 16: playlists list/detail, editing and add-to-playlist picker
    // ---------------------------------------------------------------------

    fn item_track(id: u64, item: &str) -> Track {
        let mut track = sample_track(id, 180);
        track.playlist_item_id = Some(item.to_owned());
        track
    }

    fn playlist_page(tracks: Vec<Track>, total: u32, next: Option<&str>) -> ApiPayload {
        ApiPayload::PlaylistPage(PlaylistPage {
            tracks,
            total,
            next: next.map(str::to_owned),
            description: None,
            cover: None,
        })
    }

    fn playlist_meta(uuid: &str, title: &str) -> Playlist {
        Playlist {
            uuid: uuid.to_owned(),
            title: title.to_owned(),
            number_of_tracks: Some(3),
            playlist_type: Some("USER".to_owned()),
            ..Playlist::default()
        }
    }

    fn fill_playlists_library(app: &mut App, playlists: Vec<Playlist>, owned: &[&str]) {
        app.library.playlists = playlists;
        app.library.owned_ids = owned.iter().map(|id| (*id).to_owned()).collect();
        app.library.owned_ids_loaded = true;
        app.library.loaded[LibraryTab::Playlists.index()] = true;
        app.playlists_collection_loaded = true;
    }

    fn assert_playlist_detail_cleared(state: &PlaylistDetailState) {
        assert!(state.uuid.is_empty());
        assert!(state.kind.is_none());
        assert!(state.title.is_empty());
        assert!(state.cover.is_none());
        assert!(state.description.is_none());
        assert_eq!(state.total, 0);
        assert!(state.tracks.is_empty());
        assert!(state.next.is_none());
        assert!(!state.loading);
        assert!(!state.loading_more);
        assert!(state.error.is_none());
        assert!(!state.owned);
        assert!(!state.saved);
    }

    fn playlist_membership_requests(
        requests: &[(RequestId, ApiRequest)],
    ) -> (Option<RequestId>, Option<RequestId>) {
        (
            requests
                .iter()
                .find(|(_, req)| matches!(req, ApiRequest::UserPlaylists))
                .map(|(id, _)| *id),
            requests
                .iter()
                .find(|(_, req)| matches!(req, ApiRequest::OwnedPlaylistIds))
                .map(|(id, _)| *id),
        )
    }

    #[test]
    fn open_playlist_non_mix_dispatches_metadata_and_tracks_and_loads_membership() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app_with_config(&dir, signed_in_config());

        app.open_playlist(
            "uuid-1".to_owned(),
            PlaylistKind::User,
            "Road Trip".to_owned(),
        );
        assert_eq!(
            app.view,
            View::Playlist {
                uuid: "uuid-1".to_owned(),
                kind: PlaylistKind::User,
                title: "Road Trip".to_owned(),
            }
        );
        assert_eq!(app.nav_stack, vec![View::Home]);
        assert_eq!(app.playlist_detail.uuid, "uuid-1");
        assert_eq!(app.playlist_detail.kind, Some(PlaylistKind::User));
        assert_eq!(app.playlist_detail.title, "Road Trip");
        assert!(app.playlist_detail.loading);
        assert!(!app.playlist_detail.owned);
        assert!(!app.playlist_detail.saved);

        let requests = requests_since(&mut cmd_rx);
        let meta_id = req_id_for(
            &requests,
            |req| matches!(req, ApiRequest::Playlist { uuid } if uuid == "uuid-1"),
        );
        let tracks_id = req_id_for(
            &requests,
            |req| matches!(req, ApiRequest::PlaylistTracks { uuid, next: None } if uuid == "uuid-1"),
        );
        let (playlists_id, owned_id) = playlist_membership_requests(&requests);
        let playlists_id = playlists_id.expect("non-mix open must request user playlists");
        let owned_id = owned_id.expect("non-mix open must request owned playlist ids");
        assert_eq!(requests.len(), 4, "unexpected requests: {requests:?}");
        assert!(matches!(
            app.pending.get(&meta_id),
            Some(PendingKind::PlaylistDetail { uuid }) if uuid == "uuid-1"
        ));
        assert!(matches!(
            app.pending.get(&tracks_id),
            Some(PendingKind::PlaylistTracks { uuid, append: false }) if uuid == "uuid-1"
        ));

        respond_ok(
            &mut app,
            meta_id,
            ApiPayload::Playlist(Playlist {
                uuid: "uuid-1".to_owned(),
                title: "Road Trip".to_owned(),
                number_of_tracks: Some(3),
                description: Some("Windows down".to_owned()),
                cover: Some("cover-meta".to_owned()),
                playlist_type: Some("USER".to_owned()),
                ..Playlist::default()
            }),
        );
        assert_eq!(app.playlist_detail.title, "Road Trip");
        assert_eq!(
            app.playlist_detail.description.as_deref(),
            Some("Windows down")
        );
        assert_eq!(app.playlist_detail.cover.as_deref(), Some("cover-meta"));
        assert!(app.playlist_detail.loading, "tracks are still pending");

        respond_ok(
            &mut app,
            tracks_id,
            ApiPayload::PlaylistPage(PlaylistPage {
                tracks: vec![item_track(11, "item-1"), item_track(12, "item-2")],
                total: 3,
                next: Some("/playlists/uuid-1/relationships/items?cursor=n1".to_owned()),
                description: Some("Evening mix".to_owned()),
                cover: Some("cover-page".to_owned()),
            }),
        );
        assert!(!app.playlist_detail.loading);
        assert!(app.playlist_detail.error.is_none());
        assert_eq!(app.playlist_detail.tracks.len(), 2);
        assert_eq!(app.playlist_detail.total, 3);
        assert_eq!(
            app.playlist_detail.next.as_deref(),
            Some("/playlists/uuid-1/relationships/items?cursor=n1")
        );
        assert_eq!(
            app.playlist_detail.description.as_deref(),
            Some("Evening mix")
        );
        assert_eq!(app.playlist_detail.cover.as_deref(), Some("cover-page"));

        respond_ok(
            &mut app,
            playlists_id,
            ApiPayload::Playlists(vec![playlist_meta("uuid-1", "Road Trip")]),
        );
        assert!(
            app.playlist_detail.owned == false && app.playlist_detail.saved == false,
            "membership only settles once owned ids arrive too"
        );
        respond_ok(
            &mut app,
            owned_id,
            ApiPayload::OwnedPlaylistIds(HashSet::from(["uuid-1".to_owned()])),
        );
        assert!(app.library.loaded[LibraryTab::Playlists.index()]);
        assert!(
            app.playlist_detail.owned,
            "owned ids mark the detail as editable"
        );
        assert!(
            app.playlist_detail.saved,
            "collection membership marks the detail as saved"
        );

        // With the library already loaded, opening a saved non-owned playlist
        // reads `saved` without issuing membership requests.
        let dir2 = tempfile::tempdir().unwrap();
        let (mut app2, mut cmd_rx2) = test_app_with_config(&dir2, signed_in_config());
        fill_playlists_library(&mut app2, vec![playlist_meta("uuid-2", "Saved List")], &[]);
        app2.open_playlist(
            "uuid-2".to_owned(),
            PlaylistKind::User,
            "Saved List".to_owned(),
        );
        assert!(app2.playlist_detail.saved);
        assert!(!app2.playlist_detail.owned);
        let requests2 = requests_since(&mut cmd_rx2);
        assert_eq!(requests2.len(), 2, "unexpected requests: {requests2:?}");
        assert!(requests2.iter().all(|(_, req)| matches!(
            req,
            ApiRequest::Playlist { .. } | ApiRequest::PlaylistTracks { .. }
        )));
    }

    #[test]
    fn open_playlist_mix_only_requests_mix_tracks_and_applies_page() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app_with_config(&dir, signed_in_config());

        app.open_playlist(
            "mix-1".to_owned(),
            PlaylistKind::Mix,
            "Daily Mix 1".to_owned(),
        );
        assert_eq!(
            app.view,
            View::Playlist {
                uuid: "mix-1".to_owned(),
                kind: PlaylistKind::Mix,
                title: "Daily Mix 1".to_owned(),
            }
        );
        assert_eq!(app.playlist_detail.kind, Some(PlaylistKind::Mix));
        assert!(app.playlist_detail.loading);
        let requests = requests_since(&mut cmd_rx);
        assert_eq!(requests.len(), 1, "unexpected requests: {requests:?}");
        let (mix_id, req) = &requests[0];
        assert!(matches!(req, ApiRequest::MixTracks { mix_id } if mix_id == "mix-1"));
        assert!(matches!(
            app.pending.get(mix_id),
            Some(PendingKind::MixTracks { mix_id, append: false }) if mix_id == "mix-1"
        ));
        let mix_req = *mix_id;

        respond_ok(
            &mut app,
            mix_req,
            ApiPayload::PlaylistPage(PlaylistPage {
                tracks: vec![item_track(1, "mix-item-1"), item_track(2, "mix-item-2")],
                total: 2,
                next: Some("/playlists/mix-1/relationships/items?cursor=m2".to_owned()),
                description: Some("Made for you".to_owned()),
                cover: Some("cover-mix".to_owned()),
            }),
        );
        assert!(!app.playlist_detail.loading);
        assert!(app.playlist_detail.error.is_none());
        assert_eq!(app.playlist_detail.tracks.len(), 2);
        assert_eq!(app.playlist_detail.total, 2);
        assert_eq!(
            app.playlist_detail.description.as_deref(),
            Some("Made for you")
        );
        assert_eq!(app.playlist_detail.cover.as_deref(), Some("cover-mix"));
        assert_eq!(app.playlist_detail.title, "Daily Mix 1");
        assert!(!app.playlist_detail.owned);
        assert!(!app.playlist_detail.saved);
        assert!(
            app.pending.is_empty(),
            "Mix opens without Playlist metadata or membership requests"
        );

        // The Mix request carries no cursor, so load-more is a no-op for Mix.
        app.load_more_playlist_tracks();
        assert!(
            requests_since(&mut cmd_rx).is_empty(),
            "Mix continuation is not supported by the worker request shape"
        );
        assert!(!app.playlist_detail.loading_more);
    }

    #[test]
    fn playlist_detail_responses_are_gated_by_target_and_request_id() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app_with_config(&dir, signed_in_config());

        app.open_playlist("a".to_owned(), PlaylistKind::User, "List A".to_owned());
        let first = requests_since(&mut cmd_rx);
        let meta_a = req_id_for(
            &first,
            |req| matches!(req, ApiRequest::Playlist { uuid } if uuid == "a"),
        );
        let tracks_a = req_id_for(
            &first,
            |req| matches!(req, ApiRequest::PlaylistTracks { uuid, .. } if uuid == "a"),
        );
        // Library membership requests stay in flight; opening B must not duplicate them.
        app.open_playlist("b".to_owned(), PlaylistKind::User, "List B".to_owned());
        let second = requests_since(&mut cmd_rx);
        let meta_b = req_id_for(
            &second,
            |req| matches!(req, ApiRequest::Playlist { uuid } if uuid == "b"),
        );
        let tracks_b = req_id_for(
            &second,
            |req| matches!(req, ApiRequest::PlaylistTracks { uuid, .. } if uuid == "b"),
        );
        assert_eq!(second.len(), 2, "unexpected requests: {second:?}");
        assert_eq!(
            app.nav_stack,
            vec![
                View::Home,
                View::Playlist {
                    uuid: "a".to_owned(),
                    kind: PlaylistKind::User,
                    title: "List A".to_owned(),
                },
            ]
        );
        assert_eq!(app.playlist_detail.uuid, "b");
        assert!(app.playlist_detail.loading);

        // Late responses for the superseded playlist must be ignored.
        respond_ok(
            &mut app,
            meta_a,
            ApiPayload::Playlist(playlist_meta("a", "Stale A")),
        );
        respond_ok(
            &mut app,
            tracks_a,
            playlist_page(vec![item_track(1, "a-1")], 1, None),
        );
        assert_eq!(app.playlist_detail.uuid, "b");
        assert_eq!(app.playlist_detail.title, "List B");
        assert!(app.playlist_detail.tracks.is_empty());
        assert!(app.playlist_detail.loading);

        respond_ok(
            &mut app,
            meta_b,
            ApiPayload::Playlist(playlist_meta("b", "List B")),
        );
        respond_ok(
            &mut app,
            tracks_b,
            playlist_page(
                vec![item_track(11, "b-1"), item_track(12, "b-2")],
                2,
                Some("/next-b"),
            ),
        );
        assert!(!app.playlist_detail.loading);
        assert_eq!(app.playlist_detail.tracks.len(), 2);
        assert_eq!(app.playlist_detail.next.as_deref(), Some("/next-b"));

        // A superseded continuation response must not overwrite a newer refresh.
        app.load_more_playlist_tracks();
        let more = requests_since(&mut cmd_rx);
        let more_id = req_id_for(
            &more,
            |req| matches!(req, ApiRequest::PlaylistTracks { uuid, next: Some(next) } if uuid == "b" && next == "/next-b"),
        );
        assert!(matches!(
            app.pending.get(&more_id),
            Some(PendingKind::PlaylistTracks { uuid, append: true }) if uuid == "b"
        ));
        app.refresh_open_playlist_tracks("b");
        let refresh = requests_since(&mut cmd_rx);
        let refresh_id = req_id_for(
            &refresh,
            |req| matches!(req, ApiRequest::PlaylistTracks { uuid, next: None } if uuid == "b"),
        );
        respond_ok(
            &mut app,
            more_id,
            playlist_page(vec![item_track(13, "stale-page")], 3, None),
        );
        assert_eq!(
            app.playlist_detail.tracks.len(),
            2,
            "superseded continuation must be ignored"
        );
        assert_eq!(app.playlist_detail.next.as_deref(), Some("/next-b"));
        assert!(app.playlist_detail.loading_more);

        respond_ok(
            &mut app,
            refresh_id,
            playlist_page(vec![item_track(21, "fresh-1")], 1, None),
        );
        assert!(!app.playlist_detail.loading_more);
        assert!(!app.playlist_detail.loading);
        assert_eq!(app.playlist_detail.tracks.len(), 1);
        assert_eq!(
            app.playlist_detail.tracks[0].playlist_item_id.as_deref(),
            Some("fresh-1")
        );
        assert!(app.playlist_detail.next.is_none());
    }

    #[test]
    fn load_more_playlist_tracks_appends_and_keeps_tracks_next_on_error() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app_with_config(&dir, signed_in_config());
        let strings = i18n::strings(app.lang);
        fill_playlists_library(&mut app, vec![], &[]);
        app.open_playlist("p1".to_owned(), PlaylistKind::Yours, "Mine".to_owned());
        let open = requests_since(&mut cmd_rx);
        let meta = req_id_for(&open, |req| matches!(req, ApiRequest::Playlist { .. }));
        let tracks = req_id_for(&open, |req| {
            matches!(req, ApiRequest::PlaylistTracks { next: None, .. })
        });
        respond_ok(
            &mut app,
            meta,
            ApiPayload::Playlist(playlist_meta("p1", "Mine")),
        );
        respond_ok(
            &mut app,
            tracks,
            playlist_page(vec![item_track(1, "i1")], 3, Some("/cursor-1")),
        );

        app.load_more_playlist_tracks();
        assert!(app.playlist_detail.loading_more);
        let more = requests_since(&mut cmd_rx);
        assert_eq!(more.len(), 1, "unexpected requests: {more:?}");
        let (more_id, req) = &more[0];
        assert!(matches!(
            req,
            ApiRequest::PlaylistTracks { uuid, next: Some(next) } if uuid == "p1" && next == "/cursor-1"
        ));
        assert!(matches!(
            app.pending.get(more_id),
            Some(PendingKind::PlaylistTracks { uuid, append: true }) if uuid == "p1"
        ));
        let more_id = *more_id;

        // Duplicate load-more clicks are ignored while a page is in flight.
        app.load_more_playlist_tracks();
        assert!(requests_since(&mut cmd_rx).is_empty());

        respond_err(&mut app, more_id, ApiError::Transport("offline".to_owned()));
        assert!(!app.playlist_detail.loading_more);
        assert_eq!(
            app.playlist_detail.tracks.len(),
            1,
            "load-more failure keeps existing tracks"
        );
        assert_eq!(app.playlist_detail.next.as_deref(), Some("/cursor-1"));
        assert_eq!(
            app.playlist_detail.error.as_deref(),
            Some(strings.playlist_tracks_load_failed)
        );
        assert!(!app.playlist_detail.loading);

        // Retry reuses the stored next link and appends the page; the next
        // page's fallback total must not shrink the known total.
        app.load_more_playlist_tracks();
        let retry = requests_since(&mut cmd_rx);
        let retry_id = req_id_for(
            &retry,
            |req| matches!(req, ApiRequest::PlaylistTracks { next: Some(next), .. } if next == "/cursor-1"),
        );
        assert!(app.playlist_detail.error.is_none());
        respond_ok(
            &mut app,
            retry_id,
            playlist_page(vec![item_track(2, "i2"), item_track(3, "i3")], 2, None),
        );
        assert!(!app.playlist_detail.loading_more);
        assert!(app.playlist_detail.error.is_none());
        assert_eq!(app.playlist_detail.tracks.len(), 3);
        assert_eq!(
            app.playlist_detail
                .tracks
                .iter()
                .map(|t| t.id)
                .collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        assert_eq!(app.playlist_detail.total, 3);
        assert!(app.playlist_detail.next.is_none());
        app.load_more_playlist_tracks();
        assert!(requests_since(&mut cmd_rx).is_empty());
    }

    #[test]
    fn create_playlist_validates_creates_adds_or_opens_and_reconciles_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app_with_config(&dir, signed_in_config());
        let strings = i18n::strings(app.lang);

        // Empty names are rejected locally with a toast and no request.
        app.create_playlist("   ".to_owned(), None);
        assert!(requests_since(&mut cmd_rx).is_empty());
        assert_eq!(
            app.toasts.items.last().map(|t| (t.level, t.text.as_str())),
            Some((
                crate::ui::toast::ToastLevel::Error,
                strings.playlist_name_required
            ))
        );

        // Create + add (picker flow): trims the name, reloads playlists and
        // then adds the pending track without opening the created playlist.
        app.playlist_picker.open = true;
        app.playlist_picker.track_id = Some(7);
        app.playlist_picker.new_name = "Road Trip".to_owned();
        app.create_playlist("  Road Trip  ".to_owned(), Some(7));
        assert!(!app.playlist_picker.open, "picker closes on create request");
        assert!(app.playlist_picker.busy);
        let reqs = requests_since(&mut cmd_rx);
        let create_id = req_id_for(
            &reqs,
            |req| matches!(req, ApiRequest::CreatePlaylist { name } if name == "Road Trip"),
        );
        assert!(matches!(
            app.pending.get(&create_id),
            Some(PendingKind::CreatePlaylist { name, then_add_track: Some(7) }) if name == "Road Trip"
        ));
        respond_ok(
            &mut app,
            create_id,
            ApiPayload::Playlist(playlist_meta("new-1", "Road Trip")),
        );
        assert_eq!(
            app.toasts.items.last().map(|t| t.text.as_str()),
            Some(strings.playlist_created)
        );
        let after_create = requests_since(&mut cmd_rx);
        let add_id = req_id_for(
            &after_create,
            |req| matches!(req, ApiRequest::AddToPlaylist { uuid, track_id: 7 } if uuid == "new-1"),
        );
        let (playlists_reload, owned_reload) = playlist_membership_requests(&after_create);
        let playlists_reload = playlists_reload.expect("create must reload user playlists");
        let owned_reload = owned_reload.expect("create must reload owned ids");
        assert_eq!(
            app.view,
            View::Home,
            "picker create+add must not open the new playlist"
        );
        assert!(
            app.playlist_picker.busy,
            "picker stays busy until the add settles"
        );

        // Add settles with Added → toast and busy false.
        respond_ok(
            &mut app,
            add_id,
            ApiPayload::AddOutcome(AddOutcome::Added {
                item_id: "item-new".to_owned(),
            }),
        );
        assert!(!app.playlist_picker.busy);
        assert_eq!(
            app.toasts.items.last().map(|t| (t.level, t.text.as_str())),
            Some((
                crate::ui::toast::ToastLevel::Success,
                strings.playlist_added
            ))
        );
        respond_ok(
            &mut app,
            playlists_reload,
            ApiPayload::Playlists(vec![playlist_meta("new-1", "Road Trip")]),
        );
        respond_ok(
            &mut app,
            owned_reload,
            ApiPayload::OwnedPlaylistIds(HashSet::from(["new-1".to_owned()])),
        );
        // Both snapshots were issued before the add settled (revision moved),
        // so they are discarded and a fresh authoritative reload starts.
        assert!(
            app.library.loading[LibraryTab::Playlists.index()],
            "stale create reload must trigger a follow-up reload after the add"
        );
        let follow_up = requests_since(&mut cmd_rx);
        let (fresh_meta, fresh_owned) = playlist_membership_requests(&follow_up);
        let fresh_meta = fresh_meta.expect("follow-up must request user playlists");
        let fresh_owned = fresh_owned.expect("follow-up must request owned ids");
        respond_ok(
            &mut app,
            fresh_meta,
            ApiPayload::Playlists(vec![playlist_meta("new-1", "Road Trip")]),
        );
        respond_ok(
            &mut app,
            fresh_owned,
            ApiPayload::OwnedPlaylistIds(HashSet::from(["new-1".to_owned()])),
        );
        assert!(!app.library.loading[LibraryTab::Playlists.index()]);
        assert!(app.library.loaded[LibraryTab::Playlists.index()]);
        assert_eq!(app.library.playlists.len(), 1);

        // Plain create opens the created playlist once the playlist list reload
        // is in flight (no duplicate membership requests).
        app.create_playlist("Solo".to_owned(), None);
        let reqs = requests_since(&mut cmd_rx);
        let solo_id = req_id_for(
            &reqs,
            |req| matches!(req, ApiRequest::CreatePlaylist { name } if name == "Solo"),
        );
        assert!(matches!(
            app.pending.get(&solo_id),
            Some(PendingKind::CreatePlaylist { name, then_add_track: None }) if name == "Solo"
        ));
        respond_ok(
            &mut app,
            solo_id,
            ApiPayload::Playlist(Playlist {
                uuid: "new-2".to_owned(),
                title: "Solo".to_owned(),
                number_of_tracks: Some(0),
                ..Playlist::default()
            }),
        );
        assert_eq!(
            app.view,
            View::Playlist {
                uuid: "new-2".to_owned(),
                kind: PlaylistKind::Yours,
                title: "Solo".to_owned(),
            }
        );
        assert_eq!(app.playlist_detail.uuid, "new-2");
        assert_eq!(app.playlist_detail.kind, Some(PlaylistKind::Yours));
        assert!(app.playlist_detail.owned);
        let reqs = requests_since(&mut cmd_rx);
        assert!(
            reqs.iter()
                .any(|(_, req)| matches!(req, ApiRequest::Playlist { uuid } if uuid == "new-2"))
        );
        assert!(reqs.iter().any(
            |(_, req)| matches!(req, ApiRequest::PlaylistTracks { uuid, .. } if uuid == "new-2")
        ));
        let (p_reload, o_reload) = playlist_membership_requests(&reqs);
        let _ = (
            p_reload.expect("plain create reloads playlists"),
            o_reload.expect("plain create reloads owned ids"),
        );

        // Outcome-unknown create: reload playlists, never retry silently.
        let dir2 = tempfile::tempdir().unwrap();
        let (mut app2, mut cmd_rx2) = test_app_with_config(&dir2, signed_in_config());
        fill_playlists_library(&mut app2, vec![], &[]);
        app2.playlist_picker.open = true;
        app2.playlist_picker.track_id = Some(9);
        app2.create_playlist("Mystery".to_owned(), Some(9));
        let reqs = requests_since(&mut cmd_rx2);
        let create_id = req_id_for(&reqs, |req| {
            matches!(req, ApiRequest::CreatePlaylist { .. })
        });
        respond_err(
            &mut app2,
            create_id,
            ApiError::Api {
                status: 503,
                message: "mutation outcome unknown".to_owned(),
            },
        );
        assert!(!app2.playlist_picker.open);
        assert!(!app2.playlist_picker.busy);
        let reqs = requests_since(&mut cmd_rx2);
        assert!(
            !reqs.iter().any(|(_, req)| matches!(
                req,
                ApiRequest::CreatePlaylist { .. } | ApiRequest::AddToPlaylist { .. }
            )),
            "unknown create must never auto-retry create or add: {reqs:?}"
        );
        let (p_reload, o_reload) = playlist_membership_requests(&reqs);
        assert!(p_reload.is_some() && o_reload.is_some());
        assert_eq!(
            app2.toasts.items.last().map(|t| t.text.as_str()),
            Some(i18n::strings(app2.lang).playlist_unconfirmed)
        );
    }

    #[test]
    fn rename_and_delete_playlist_handle_success_definite_unknown_and_reconcile() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app_with_config(&dir, signed_in_config());
        let strings = i18n::strings(app.lang);
        fill_playlists_library(&mut app, vec![playlist_meta("p1", "Old Name")], &["p1"]);
        app.open_playlist("p1".to_owned(), PlaylistKind::Yours, "Old Name".to_owned());
        let open = requests_since(&mut cmd_rx);
        let meta = req_id_for(&open, |req| matches!(req, ApiRequest::Playlist { .. }));
        let tracks = req_id_for(&open, |req| {
            matches!(req, ApiRequest::PlaylistTracks { .. })
        });
        respond_ok(
            &mut app,
            meta,
            ApiPayload::Playlist(playlist_meta("p1", "Old Name")),
        );
        respond_ok(&mut app, tracks, playlist_page(vec![], 0, None));

        // Rename trims and applies to library, detail and the view title.
        app.rename_playlist("p1".to_owned(), "  New Name  ".to_owned());
        let reqs = requests_since(&mut cmd_rx);
        let rename_id = req_id_for(
            &reqs,
            |req| matches!(req, ApiRequest::RenamePlaylist { uuid, name } if uuid == "p1" && name == "New Name"),
        );
        assert!(matches!(
            app.pending.get(&rename_id),
            Some(PendingKind::RenamePlaylist { uuid, name }) if uuid == "p1" && name == "New Name"
        ));
        respond_ok(&mut app, rename_id, ApiPayload::Unit);
        assert_eq!(app.library.playlists[0].title, "New Name");
        assert_eq!(app.playlist_detail.title, "New Name");
        assert_eq!(
            app.view,
            View::Playlist {
                uuid: "p1".to_owned(),
                kind: PlaylistKind::Yours,
                title: "New Name".to_owned(),
            }
        );
        assert_eq!(
            app.toasts.items.last().map(|t| t.text.as_str()),
            Some(strings.playlist_renamed)
        );

        // Definite rejection: localized toast, state untouched, no reload.
        app.rename_playlist("p1".to_owned(), "Rejected".to_owned());
        let reqs = requests_since(&mut cmd_rx);
        let rename_id = req_id_for(&reqs, |req| {
            matches!(req, ApiRequest::RenamePlaylist { .. })
        });
        respond_err(
            &mut app,
            rename_id,
            ApiError::Api {
                status: 403,
                message: "forbidden".to_owned(),
            },
        );
        assert_eq!(app.library.playlists[0].title, "New Name");
        assert_eq!(
            app.toasts.items.last().map(|t| t.text.as_str()),
            Some(strings.playlist_rename_failed)
        );
        assert!(requests_since(&mut cmd_rx).is_empty());

        // Unknown outcome: reload playlists and refresh the open detail instead
        // of assuming either success or failure.
        app.rename_playlist("p1".to_owned(), "Maybe".to_owned());
        let reqs = requests_since(&mut cmd_rx);
        let rename_id = req_id_for(&reqs, |req| {
            matches!(req, ApiRequest::RenamePlaylist { .. })
        });
        respond_err(
            &mut app,
            rename_id,
            ApiError::Transport("timeout".to_owned()),
        );
        let reqs = requests_since(&mut cmd_rx);
        let (p_reload, o_reload) = playlist_membership_requests(&reqs);
        let p_reload = p_reload.expect("unknown rename reloads playlists");
        let o_reload = o_reload.expect("unknown rename reloads owned ids");
        let detail_meta = req_id_for(
            &reqs,
            |req| matches!(req, ApiRequest::Playlist { uuid } if uuid == "p1"),
        );
        assert_eq!(
            app.toasts.items.last().map(|t| t.text.as_str()),
            Some(strings.playlist_unconfirmed)
        );
        respond_ok(
            &mut app,
            detail_meta,
            ApiPayload::Playlist(playlist_meta("p1", "Maybe")),
        );
        assert_eq!(app.playlist_detail.title, "Maybe");
        respond_ok(
            &mut app,
            p_reload,
            ApiPayload::Playlists(vec![playlist_meta("p1", "Maybe")]),
        );
        respond_ok(
            &mut app,
            o_reload,
            ApiPayload::OwnedPlaylistIds(HashSet::from(["p1".to_owned()])),
        );

        // Delete Ok: navigate back to the Playlists view, clear detail, remove
        // locally, toast and force reload playlists/owned ids.
        app.delete_playlist("p1".to_owned());
        let reqs = requests_since(&mut cmd_rx);
        let delete_id = req_id_for(
            &reqs,
            |req| matches!(req, ApiRequest::DeletePlaylist { uuid } if uuid == "p1"),
        );
        respond_ok(&mut app, delete_id, ApiPayload::Unit);
        assert_eq!(app.view, View::Playlists);
        assert_eq!(app.playlist_detail.uuid, "");
        assert!(app.library.playlists.is_empty());
        assert!(app.library.owned_ids.is_empty());
        assert_eq!(
            app.toasts.items.last().map(|t| t.text.as_str()),
            Some(strings.playlist_deleted)
        );
        let reqs = requests_since(&mut cmd_rx);
        let (p_reload, o_reload) = playlist_membership_requests(&reqs);
        let _ = (
            p_reload.expect("delete reloads playlists"),
            o_reload.expect("delete reloads owned ids"),
        );

        // Definite delete rejection keeps the view and playlist.
        let dir2 = tempfile::tempdir().unwrap();
        let (mut app2, mut cmd_rx2) = test_app_with_config(&dir2, signed_in_config());
        fill_playlists_library(&mut app2, vec![playlist_meta("p2", "Keep Me")], &["p2"]);
        app2.open_playlist("p2".to_owned(), PlaylistKind::Yours, "Keep Me".to_owned());
        let _ = requests_since(&mut cmd_rx2);
        app2.delete_playlist("p2".to_owned());
        let reqs = requests_since(&mut cmd_rx2);
        let delete_id = req_id_for(&reqs, |req| {
            matches!(req, ApiRequest::DeletePlaylist { .. })
        });
        respond_err(
            &mut app2,
            delete_id,
            ApiError::Api {
                status: 400,
                message: "bad request".to_owned(),
            },
        );
        assert_eq!(
            app2.view,
            View::Playlist {
                uuid: "p2".to_owned(),
                kind: PlaylistKind::Yours,
                title: "Keep Me".to_owned(),
            }
        );
        assert_eq!(app2.library.playlists.len(), 1);
        assert_eq!(
            app2.toasts.items.last().map(|t| t.text.as_str()),
            Some(strings.playlist_delete_failed)
        );

        // Unknown delete: force reload; once the authoritative lists omit the
        // playlist, reconcile confirms deletion and leaves the detail view.
        app2.delete_playlist("p2".to_owned());
        let reqs = requests_since(&mut cmd_rx2);
        let delete_id = req_id_for(&reqs, |req| {
            matches!(req, ApiRequest::DeletePlaylist { .. })
        });
        respond_err(
            &mut app2,
            delete_id,
            ApiError::Transport("timeout".to_owned()),
        );
        let reqs = requests_since(&mut cmd_rx2);
        let (p_reload, o_reload) = playlist_membership_requests(&reqs);
        let p_reload = p_reload.expect("unknown delete reloads playlists");
        let o_reload = o_reload.expect("unknown delete reloads owned ids");
        let _ = req_id_for(
            &reqs,
            |req| matches!(req, ApiRequest::Playlist { uuid } if uuid == "p2"),
        );
        let _ = req_id_for(
            &reqs,
            |req| matches!(req, ApiRequest::PlaylistTracks { uuid, .. } if uuid == "p2"),
        );
        // Still present in the authoritative reload → deletion was not applied.
        assert_eq!(
            app2.view,
            View::Playlist {
                uuid: "p2".to_owned(),
                kind: PlaylistKind::Yours,
                title: "Keep Me".to_owned(),
            }
        );
        respond_ok(&mut app2, p_reload, ApiPayload::Playlists(vec![]));
        assert_eq!(
            app2.view,
            View::Playlist {
                uuid: "p2".to_owned(),
                kind: PlaylistKind::Yours,
                title: "Keep Me".to_owned(),
            },
            "reconciliation waits for both authoritative lists"
        );
        respond_ok(
            &mut app2,
            o_reload,
            ApiPayload::OwnedPlaylistIds(HashSet::new()),
        );
        assert_eq!(
            app2.view,
            View::Playlists,
            "confirmed absence from the reloaded lists returns to Playlists"
        );
        assert_eq!(app2.playlist_detail.uuid, "");
        assert_eq!(
            app2.toasts.items.last().map(|t| t.text.as_str()),
            Some(strings.playlist_deleted)
        );
    }

    #[test]
    fn add_track_to_playlist_outcomes_unknown_reload_and_picker_busy() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app_with_config(&dir, signed_in_config());
        let strings = i18n::strings(app.lang);
        fill_playlists_library(&mut app, vec![playlist_meta("p1", "Mine")], &["p1"]);
        app.open_playlist("p1".to_owned(), PlaylistKind::Yours, "Mine".to_owned());
        let open = requests_since(&mut cmd_rx);
        let meta = req_id_for(&open, |req| matches!(req, ApiRequest::Playlist { .. }));
        let tracks = req_id_for(&open, |req| {
            matches!(req, ApiRequest::PlaylistTracks { .. })
        });
        respond_ok(
            &mut app,
            meta,
            ApiPayload::Playlist(playlist_meta("p1", "Mine")),
        );
        respond_ok(
            &mut app,
            tracks,
            playlist_page(vec![item_track(1, "i1")], 1, None),
        );

        // Picker consumption opens the modal once and clears the pending track.
        app.pending_add_to_playlist = Some(9);
        app.consume_pending_add_to_playlist();
        assert!(app.playlist_picker.open);
        assert_eq!(app.playlist_picker.track_id, Some(9));
        assert!(app.pending_add_to_playlist.is_none());

        // Clicking a playlist closes the picker and dispatches the add.
        app.add_track_to_playlist("p1".to_owned(), 9);
        assert!(!app.playlist_picker.open);
        assert!(app.playlist_picker.busy);
        let reqs = requests_since(&mut cmd_rx);
        let add_id = req_id_for(
            &reqs,
            |req| matches!(req, ApiRequest::AddToPlaylist { uuid, track_id: 9 } if uuid == "p1"),
        );
        assert!(matches!(
            app.pending.get(&add_id),
            Some(PendingKind::AddToPlaylist { uuid, track_id: 9 }) if uuid == "p1"
        ));

        // Added → success toast, busy cleared, open detail refreshed.
        respond_ok(
            &mut app,
            add_id,
            ApiPayload::AddOutcome(AddOutcome::Added {
                item_id: "i2".to_owned(),
            }),
        );
        assert!(!app.playlist_picker.busy);
        assert_eq!(
            app.toasts.items.last().map(|t| (t.level, t.text.as_str())),
            Some((
                crate::ui::toast::ToastLevel::Success,
                strings.playlist_added
            ))
        );
        let refresh = requests_since(&mut cmd_rx);
        let refresh_id = req_id_for(
            &refresh,
            |req| matches!(req, ApiRequest::PlaylistTracks { uuid, next: None } if uuid == "p1"),
        );
        respond_ok(
            &mut app,
            refresh_id,
            playlist_page(vec![item_track(1, "i1"), item_track(9, "i2")], 2, None),
        );
        assert_eq!(app.playlist_detail.tracks.len(), 2);

        // Skipped(reason) → localized toast carrying the reason, no refresh.
        app.add_track_to_playlist("p1".to_owned(), 10);
        let reqs = requests_since(&mut cmd_rx);
        let add_id = req_id_for(&reqs, |req| {
            matches!(req, ApiRequest::AddToPlaylist { track_id: 10, .. })
        });
        respond_ok(
            &mut app,
            add_id,
            ApiPayload::AddOutcome(AddOutcome::Skipped {
                reason: "NOT_AVAILABLE".to_owned(),
            }),
        );
        let expected = strings
            .playlist_skipped
            .replace("{reason}", "NOT_AVAILABLE");
        assert_eq!(
            app.toasts.items.last().map(|t| t.text.as_str()),
            Some(expected.as_str())
        );
        assert!(requests_since(&mut cmd_rx).is_empty());
        assert!(!app.playlist_picker.busy);

        // Definite rejection → error toast.
        app.add_track_to_playlist("p1".to_owned(), 11);
        let reqs = requests_since(&mut cmd_rx);
        let add_id = req_id_for(&reqs, |req| {
            matches!(req, ApiRequest::AddToPlaylist { track_id: 11, .. })
        });
        respond_err(
            &mut app,
            add_id,
            ApiError::Api {
                status: 400,
                message: "bad request".to_owned(),
            },
        );
        assert_eq!(
            app.toasts.items.last().map(|t| t.text.as_str()),
            Some(strings.playlist_add_failed)
        );
        assert!(requests_since(&mut cmd_rx).is_empty());

        // Outcome-unknown → reload authoritative detail tracks AND playlists,
        // never auto-retrying the add.
        app.add_track_to_playlist("p1".to_owned(), 12);
        let reqs = requests_since(&mut cmd_rx);
        let add_id = req_id_for(&reqs, |req| {
            matches!(req, ApiRequest::AddToPlaylist { track_id: 12, .. })
        });
        respond_err(
            &mut app,
            add_id,
            ApiError::Api {
                status: 503,
                message: "mutation outcome unknown".to_owned(),
            },
        );
        let reqs = requests_since(&mut cmd_rx);
        assert!(
            !reqs
                .iter()
                .any(|(_, req)| matches!(req, ApiRequest::AddToPlaylist { .. })),
            "unknown add must not retry automatically: {reqs:?}"
        );
        let refresh_id = req_id_for(
            &reqs,
            |req| matches!(req, ApiRequest::PlaylistTracks { uuid, next: None } if uuid == "p1"),
        );
        let (p_reload, o_reload) = playlist_membership_requests(&reqs);
        let p_reload = p_reload.expect("unknown add reloads playlists");
        let o_reload = o_reload.expect("unknown add reloads owned ids");
        assert_eq!(
            app.toasts.items.last().map(|t| t.text.as_str()),
            Some(strings.playlist_unconfirmed)
        );
        respond_ok(
            &mut app,
            refresh_id,
            playlist_page(vec![item_track(1, "i1"), item_track(12, "i3")], 2, None),
        );
        assert_eq!(app.playlist_detail.tracks.len(), 2);
        respond_ok(
            &mut app,
            p_reload,
            ApiPayload::Playlists(vec![playlist_meta("p1", "Mine")]),
        );
        respond_ok(
            &mut app,
            o_reload,
            ApiPayload::OwnedPlaylistIds(HashSet::from(["p1".to_owned()])),
        );
    }

    #[test]
    fn remove_track_from_playlist_requires_item_id_and_reconciles_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app_with_config(&dir, signed_in_config());
        let strings = i18n::strings(app.lang);
        fill_playlists_library(&mut app, vec![playlist_meta("p1", "Mine")], &["p1"]);
        app.open_playlist("p1".to_owned(), PlaylistKind::Yours, "Mine".to_owned());
        let open = requests_since(&mut cmd_rx);
        let meta = req_id_for(&open, |req| matches!(req, ApiRequest::Playlist { .. }));
        let tracks = req_id_for(&open, |req| {
            matches!(req, ApiRequest::PlaylistTracks { .. })
        });
        respond_ok(
            &mut app,
            meta,
            ApiPayload::Playlist(playlist_meta("p1", "Mine")),
        );
        respond_ok(
            &mut app,
            tracks,
            playlist_page(
                vec![
                    item_track(1, "i1"),
                    item_track(2, "i2"),
                    item_track(3, "i3"),
                ],
                3,
                None,
            ),
        );

        // Missing playlist_item_id → localized toast, no request.
        let no_item = sample_track(1, 180);
        app.remove_track_from_playlist("p1".to_owned(), &no_item);
        assert!(requests_since(&mut cmd_rx).is_empty());
        assert_eq!(
            app.toasts.items.last().map(|t| t.text.as_str()),
            Some(strings.playlist_remove_missing_item)
        );

        // Ok removes the matching occurrence and decrements total.
        let track2 = item_track(2, "i2");
        app.remove_track_from_playlist("p1".to_owned(), &track2);
        let reqs = requests_since(&mut cmd_rx);
        let remove_id = req_id_for(
            &reqs,
            |req| matches!(req, ApiRequest::RemoveFromPlaylist { uuid, track_id: 2, item_id } if uuid == "p1" && item_id == "i2"),
        );
        assert!(matches!(
            app.pending.get(&remove_id),
            Some(PendingKind::RemoveFromPlaylist { uuid, track_id: 2, item_id }) if uuid == "p1" && item_id == "i2"
        ));
        respond_ok(&mut app, remove_id, ApiPayload::Unit);
        assert_eq!(
            app.playlist_detail
                .tracks
                .iter()
                .map(|t| t.id)
                .collect::<Vec<_>>(),
            vec![1, 3]
        );
        assert_eq!(app.playlist_detail.total, 2);
        assert_eq!(
            app.toasts.items.last().map(|t| t.text.as_str()),
            Some(strings.playlist_track_removed)
        );

        // Definite rejection → toast, list unchanged.
        app.remove_track_from_playlist("p1".to_owned(), &item_track(1, "i1"));
        let reqs = requests_since(&mut cmd_rx);
        let remove_id = req_id_for(&reqs, |req| {
            matches!(req, ApiRequest::RemoveFromPlaylist { .. })
        });
        respond_err(
            &mut app,
            remove_id,
            ApiError::Api {
                status: 403,
                message: "forbidden".to_owned(),
            },
        );
        assert_eq!(app.playlist_detail.tracks.len(), 2);
        assert_eq!(
            app.toasts.items.last().map(|t| t.text.as_str()),
            Some(strings.playlist_remove_failed)
        );

        // Unknown outcome → authoritative tracks and playlists reload, no auto retry.
        app.remove_track_from_playlist("p1".to_owned(), &item_track(1, "i1"));
        let reqs = requests_since(&mut cmd_rx);
        let remove_id = req_id_for(&reqs, |req| {
            matches!(req, ApiRequest::RemoveFromPlaylist { .. })
        });
        respond_err(
            &mut app,
            remove_id,
            ApiError::Transport("connection reset".to_owned()),
        );
        let reqs = requests_since(&mut cmd_rx);
        assert!(
            !reqs
                .iter()
                .any(|(_, req)| matches!(req, ApiRequest::RemoveFromPlaylist { .. }))
        );
        let _ = req_id_for(
            &reqs,
            |req| matches!(req, ApiRequest::PlaylistTracks { uuid, next: None } if uuid == "p1"),
        );
        let (p_reload, o_reload) = playlist_membership_requests(&reqs);
        let _ = (
            p_reload.expect("unknown remove reloads playlists"),
            o_reload.expect("unknown remove reloads owned ids"),
        );
        assert_eq!(
            app.toasts.items.last().map(|t| t.text.as_str()),
            Some(strings.playlist_unconfirmed)
        );
        // Existing tracks are kept until the authoritative refresh lands.
        assert_eq!(app.playlist_detail.tracks.len(), 2);
    }

    #[test]
    fn move_playlist_track_sends_targets_refetches_authoritative_order_and_guards_concurrency() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app_with_config(&dir, signed_in_config());
        let strings = i18n::strings(app.lang);
        fill_playlists_library(&mut app, vec![playlist_meta("p1", "Mine")], &["p1"]);
        app.open_playlist("p1".to_owned(), PlaylistKind::Yours, "Mine".to_owned());
        let open = requests_since(&mut cmd_rx);
        let meta = req_id_for(&open, |req| matches!(req, ApiRequest::Playlist { .. }));
        let tracks = req_id_for(&open, |req| {
            matches!(req, ApiRequest::PlaylistTracks { .. })
        });
        respond_ok(
            &mut app,
            meta,
            ApiPayload::Playlist(playlist_meta("p1", "Mine")),
        );
        let original = vec![
            item_track(1, "i1"),
            item_track(2, "i2"),
            item_track(3, "i3"),
        ];
        respond_ok(&mut app, tracks, playlist_page(original, 3, None));

        // First track cannot move up; last track cannot move down. Moving the
        // second track down targets the end (index+2 out of range → None).
        app.move_playlist_track("p1".to_owned(), 0, true);
        assert!(requests_since(&mut cmd_rx).is_empty());
        app.move_playlist_track("p1".to_owned(), 2, false);
        assert!(
            requests_since(&mut cmd_rx).is_empty(),
            "the last track cannot move down"
        );
        app.move_playlist_track("p1".to_owned(), 1, false);
        let end = requests_since(&mut cmd_rx);
        let end_id = req_id_for(&end, |req| {
            matches!(
                req,
                ApiRequest::MovePlaylistItem { uuid, track_id: 2, item_id, before_item_id: None }
                    if uuid == "p1" && item_id == "i2"
            )
        });
        assert!(app.playlist_move_busy());
        // Concurrent moves are ignored while one is in flight.
        app.move_playlist_track("p1".to_owned(), 1, true);
        assert!(requests_since(&mut cmd_rx).is_empty());
        respond_ok(&mut app, end_id, ApiPayload::Unit);
        assert!(
            app.playlist_move_busy(),
            "authoritative refresh keeps track mutation controls guarded"
        );
        let refresh = requests_since(&mut cmd_rx);
        let refresh_id = req_id_for(
            &refresh,
            |req| matches!(req, ApiRequest::PlaylistTracks { uuid, next: None } if uuid == "p1"),
        );
        assert!(
            app.playlist_move_busy(),
            "track mutation controls stay guarded during the authoritative refresh"
        );
        // Authoritative order differs from the local snapshot: it must win.
        let authoritative = vec![
            item_track(1, "i1"),
            item_track(3, "i3"),
            item_track(2, "i2"),
        ];
        respond_ok(
            &mut app,
            refresh_id,
            playlist_page(authoritative.clone(), 3, None),
        );
        assert!(!app.playlist_move_busy());
        assert_eq!(
            app.playlist_detail
                .tracks
                .iter()
                .map(|t| t.id)
                .collect::<Vec<_>>(),
            vec![1, 3, 2]
        );

        // Moving index 2 up anchors before the previous item (index 1 = i3):
        // [1, 3, 2] moving 2 before 3 → [1, 2, 3].
        app.move_playlist_track("p1".to_owned(), 2, true);
        let reqs = requests_since(&mut cmd_rx);
        let move_id = req_id_for(&reqs, |req| {
            matches!(
                req,
                ApiRequest::MovePlaylistItem {
                    uuid,
                    track_id: 2,
                    item_id,
                    before_item_id: Some(before)
                } if uuid == "p1" && item_id == "i2" && before == "i3"
            )
        });
        // Definite rejection reloads the authoritative order and toasts.
        respond_err(
            &mut app,
            move_id,
            ApiError::Api {
                status: 400,
                message: "bad request".to_owned(),
            },
        );
        assert_eq!(
            app.toasts.items.last().map(|t| t.text.as_str()),
            Some(strings.playlist_move_failed)
        );
        let reqs = requests_since(&mut cmd_rx);
        let refresh_id = req_id_for(
            &reqs,
            |req| matches!(req, ApiRequest::PlaylistTracks { uuid, next: None } if uuid == "p1"),
        );
        respond_ok(
            &mut app,
            refresh_id,
            playlist_page(authoritative.clone(), 3, None),
        );
        assert!(!app.playlist_move_busy());

        // Unknown outcome also reloads the authoritative order + playlists.
        app.move_playlist_track("p1".to_owned(), 1, true);
        let reqs = requests_since(&mut cmd_rx);
        let move_id = req_id_for(&reqs, |req| {
            matches!(req, ApiRequest::MovePlaylistItem { .. })
        });
        respond_err(
            &mut app,
            move_id,
            ApiError::Api {
                status: 429,
                message: "rate limited".to_owned(),
            },
        );
        let reqs = requests_since(&mut cmd_rx);
        assert!(
            !reqs
                .iter()
                .any(|(_, req)| matches!(req, ApiRequest::MovePlaylistItem { .. }))
        );
        let refresh_id = req_id_for(
            &reqs,
            |req| matches!(req, ApiRequest::PlaylistTracks { uuid, next: None } if uuid == "p1"),
        );
        let (p_reload, o_reload) = playlist_membership_requests(&reqs);
        let _ = (
            p_reload.expect("unknown move reloads playlists"),
            o_reload.expect("unknown move reloads owned ids"),
        );
        respond_ok(
            &mut app,
            refresh_id,
            playlist_page(authoritative.clone(), 3, None),
        );
        assert_eq!(
            app.toasts.items.last().map(|t| t.text.as_str()),
            Some(strings.playlist_unconfirmed)
        );
        assert!(!app.playlist_move_busy());
    }

    #[test]
    fn set_playlist_saved_updates_state_and_reloads_on_unknown() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app_with_config(&dir, signed_in_config());
        let strings = i18n::strings(app.lang);
        fill_playlists_library(&mut app, vec![], &[]);
        app.open_playlist(
            "p2".to_owned(),
            PlaylistKind::Tidal,
            "Tidal List".to_owned(),
        );
        let open = requests_since(&mut cmd_rx);
        let meta = req_id_for(&open, |req| matches!(req, ApiRequest::Playlist { .. }));
        let tracks = req_id_for(&open, |req| {
            matches!(req, ApiRequest::PlaylistTracks { .. })
        });
        respond_ok(
            &mut app,
            meta,
            ApiPayload::Playlist(playlist_meta("p2", "Tidal List")),
        );
        respond_ok(&mut app, tracks, playlist_page(vec![], 0, None));
        assert!(!app.playlist_detail.saved);
        assert!(!app.playlist_detail.owned);

        // Save Ok: updates detail.saved, toasts and forces a library reload.
        app.set_playlist_saved("p2".to_owned(), true);
        let reqs = requests_since(&mut cmd_rx);
        let save_id = req_id_for(
            &reqs,
            |req| matches!(req, ApiRequest::SetPlaylistSaved { uuid, saved: true } if uuid == "p2"),
        );
        assert!(matches!(
            app.pending.get(&save_id),
            Some(PendingKind::SetPlaylistSaved { uuid, saved: true }) if uuid == "p2"
        ));
        respond_ok(&mut app, save_id, ApiPayload::Unit);
        assert!(app.playlist_detail.saved);
        assert_eq!(
            app.toasts.items.last().map(|t| t.text.as_str()),
            Some(strings.playlist_saved_toast)
        );
        let reqs = requests_since(&mut cmd_rx);
        let (p_reload, o_reload) = playlist_membership_requests(&reqs);
        let p_reload = p_reload.expect("save Ok reloads playlists");
        let o_reload = o_reload.expect("save Ok reloads owned ids");
        respond_ok(
            &mut app,
            p_reload,
            ApiPayload::Playlists(vec![playlist_meta("p2", "Tidal List")]),
        );
        respond_ok(
            &mut app,
            o_reload,
            ApiPayload::OwnedPlaylistIds(HashSet::new()),
        );
        assert!(app.library.playlists.iter().any(|p| p.uuid == "p2"));
        assert!(app.playlist_detail.saved);

        // Unsave Ok: updates detail.saved, removes locally, reloads.
        app.set_playlist_saved("p2".to_owned(), false);
        let reqs = requests_since(&mut cmd_rx);
        let save_id = req_id_for(
            &reqs,
            |req| matches!(req, ApiRequest::SetPlaylistSaved { uuid, saved: false } if uuid == "p2"),
        );
        respond_ok(&mut app, save_id, ApiPayload::Unit);
        assert!(!app.playlist_detail.saved);
        assert!(!app.library.playlists.iter().any(|p| p.uuid == "p2"));
        assert_eq!(
            app.toasts.items.last().map(|t| t.text.as_str()),
            Some(strings.playlist_unsaved_toast)
        );
        let reqs = requests_since(&mut cmd_rx);
        let (p_reload, o_reload) = playlist_membership_requests(&reqs);
        let p_reload = p_reload.expect("unsave Ok reloads playlists");
        let o_reload = o_reload.expect("unsave Ok reloads owned ids");
        respond_ok(&mut app, p_reload, ApiPayload::Playlists(vec![]));
        respond_ok(
            &mut app,
            o_reload,
            ApiPayload::OwnedPlaylistIds(HashSet::new()),
        );

        // Definite rejection: toast, saved state unchanged, no reload.
        app.set_playlist_saved("p2".to_owned(), true);
        let reqs = requests_since(&mut cmd_rx);
        let save_id = req_id_for(&reqs, |req| {
            matches!(req, ApiRequest::SetPlaylistSaved { .. })
        });
        respond_err(
            &mut app,
            save_id,
            ApiError::Api {
                status: 400,
                message: "bad request".to_owned(),
            },
        );
        assert!(!app.playlist_detail.saved);
        assert_eq!(
            app.toasts.items.last().map(|t| t.text.as_str()),
            Some(strings.playlist_save_failed)
        );
        assert!(requests_since(&mut cmd_rx).is_empty());

        // Unknown outcome: reload library playlists; saved stays until the
        // authoritative collection settles it.
        app.set_playlist_saved("p2".to_owned(), true);
        let reqs = requests_since(&mut cmd_rx);
        let save_id = req_id_for(&reqs, |req| {
            matches!(req, ApiRequest::SetPlaylistSaved { .. })
        });
        respond_err(&mut app, save_id, ApiError::Transport("timeout".to_owned()));
        assert!(
            !app.playlist_detail.saved,
            "unknown save is not blindly applied"
        );
        let reqs = requests_since(&mut cmd_rx);
        let (p_reload, o_reload) = playlist_membership_requests(&reqs);
        let p_reload = p_reload.expect("unknown save reloads playlists");
        let o_reload = o_reload.expect("unknown save reloads owned ids");
        respond_ok(
            &mut app,
            p_reload,
            ApiPayload::Playlists(vec![playlist_meta("p2", "Tidal List")]),
        );
        respond_ok(
            &mut app,
            o_reload,
            ApiPayload::OwnedPlaylistIds(HashSet::new()),
        );
        assert!(
            app.playlist_detail.saved,
            "authoritative collection membership updates saved"
        );
    }

    #[test]
    fn playlist_mutation_dispatch_failures_settle_without_stuck_state() {
        let dir = tempfile::tempdir().unwrap();
        let TestEnv {
            mut app,
            api_cmds,
            api_tx,
            ..
        } = test_playback_env(&dir, signed_in_config());
        let strings = i18n::strings(app.lang);
        fill_playlists_library(&mut app, vec![playlist_meta("p1", "Mine")], &["p1"]);
        // Close the worker request channel by dropping every receiver.
        drop(api_cmds);
        drop(api_tx);

        app.open_playlist("p1".to_owned(), PlaylistKind::Yours, "Mine".to_owned());
        assert!(
            !app.playlist_detail.loading,
            "no stuck spinner on dispatch failure"
        );
        assert_eq!(
            app.playlist_detail.error.as_deref(),
            Some(strings.playlist_load_failed)
        );
        assert!(app.pending.is_empty());

        app.playlist_picker.open = true;
        app.playlist_picker.track_id = Some(5);
        app.create_playlist("New".to_owned(), Some(5));
        assert!(!app.playlist_picker.open);
        assert!(!app.playlist_picker.busy);
        assert_eq!(
            app.toasts.items.last().map(|t| t.text.as_str()),
            Some(strings.playlist_create_failed)
        );

        app.open_playlist("p1".to_owned(), PlaylistKind::Yours, "Mine".to_owned());
        app.set_playlist_saved("p1".to_owned(), true);
        assert_eq!(
            app.toasts.items.last().map(|t| t.text.as_str()),
            Some(strings.playlist_save_failed)
        );
        app.rename_playlist("p1".to_owned(), "Renamed".to_owned());
        assert_eq!(
            app.toasts.items.last().map(|t| t.text.as_str()),
            Some(strings.playlist_rename_failed)
        );
        app.delete_playlist("p1".to_owned());
        assert_eq!(
            app.toasts.items.last().map(|t| t.text.as_str()),
            Some(strings.playlist_delete_failed)
        );
        app.add_track_to_playlist("p1".to_owned(), 8);
        assert_eq!(
            app.toasts.items.last().map(|t| t.text.as_str()),
            Some(strings.playlist_add_failed)
        );
        assert!(!app.playlist_picker.busy);
        app.remove_track_from_playlist("p1".to_owned(), &item_track(3, "i3"));
        assert_eq!(
            app.toasts.items.last().map(|t| t.text.as_str()),
            Some(strings.playlist_remove_failed)
        );
        app.playlist_detail.tracks = vec![item_track(1, "i1"), item_track(2, "i2")];
        app.move_playlist_track("p1".to_owned(), 0, false);
        assert_eq!(
            app.toasts.items.last().map(|t| t.text.as_str()),
            Some(strings.playlist_move_failed)
        );
        assert!(app.pending.is_empty());
        assert!(!app.playlist_move_busy());
    }

    #[test]
    fn session_end_and_worker_disconnect_clear_playlists_and_picker() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app_with_config(&dir, signed_in_config());
        fill_playlists_library(&mut app, vec![playlist_meta("p1", "Mine")], &["p1"]);
        app.open_playlist("p1".to_owned(), PlaylistKind::Yours, "Mine".to_owned());
        let _ = requests_since(&mut cmd_rx);
        app.pending_add_to_playlist = Some(4);
        app.playlist_picker.open = true;
        app.playlist_picker.track_id = Some(4);
        app.playlist_picker.busy = true;
        app.open_rename_playlist_dialog("p1", "Mine");
        app.open_delete_playlist_dialog("p1", "Mine");
        app.sign_out();
        assert_playlist_detail_cleared(&app.playlist_detail);
        assert_eq!(app.playlist_picker, PlaylistPickerState::default());
        assert!(app.playlist_dialogs.rename.is_none());
        assert!(app.playlist_dialogs.delete.is_none());
        assert!(app.pending_add_to_playlist.is_none());
        assert!(app.pending.is_empty());

        // Session expiry clears the same state (no cross-account playlist leak).
        let dir2 = tempfile::tempdir().unwrap();
        let (mut app2, cmd_rx2) = test_app_with_config(&dir2, signed_in_config());
        let _ = cmd_rx2;
        fill_playlists_library(&mut app2, vec![playlist_meta("p1", "Mine")], &["p1"]);
        app2.open_playlist("p1".to_owned(), PlaylistKind::Yours, "Mine".to_owned());
        app2.playlist_picker.open = true;
        app2.pending_add_to_playlist = Some(6);
        app2.open_create_playlist_dialog();
        app2.handle_api_event(ApiEvent::SessionExpired {
            session_generation: 1,
            detail: "invalid_grant".into(),
        });
        assert_playlist_detail_cleared(&app2.playlist_detail);
        assert_eq!(app2.playlist_picker, PlaylistPickerState::default());
        assert!(!app2.playlist_dialogs.create_open);
        assert!(app2.pending_add_to_playlist.is_none());
        assert!(app2.pending.is_empty());

        // Worker disconnect settles loading/busy states with a retryable error.
        let dir3 = tempfile::tempdir().unwrap();
        let mut env3 = test_playback_env(&dir3, signed_in_config());
        fill_playlists_library(&mut env3.app, vec![playlist_meta("p1", "Mine")], &["p1"]);
        env3.app
            .open_playlist("p1".to_owned(), PlaylistKind::Yours, "Mine".to_owned());
        env3.app.playlist_picker.open = true;
        env3.app.playlist_picker.busy = true;
        env3.app.playlist_picker_request = Some(999);
        let _ = env3.app.try_send(
            ApiRequest::MovePlaylistItem {
                uuid: "p1".to_owned(),
                track_id: 1,
                item_id: "i1".to_owned(),
                before_item_id: None,
            },
            PendingKind::MovePlaylistItem {
                uuid: "p1".to_owned(),
                track_id: 1,
                item_id: "i1".to_owned(),
                before_item_id: None,
            },
        );
        drop(env3.api_tx);
        env3.app.drain_api_events();
        assert!(!env3.app.playlist_detail.loading);
        assert_eq!(
            env3.app.playlist_detail.error.as_deref(),
            Some(i18n::strings(env3.app.lang).playlist_load_failed)
        );
        assert!(!env3.app.playlist_move_busy());
        assert!(!env3.app.playlist_picker.busy);
        assert!(env3.app.pending.is_empty());
    }

    // ---------------------------------------------------------------------
    // Task 16 review fix round 1: playlist snapshot fencing + navigation
    // ---------------------------------------------------------------------

    #[test]
    fn rename_ok_discards_pre_rename_playlist_snapshot_and_followup_reload_applies_fresh() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app_with_config(&dir, signed_in_config());
        let strings = i18n::strings(app.lang);

        // A Playlists load is already in flight (issued before the rename).
        app.load_library_tab(LibraryTab::Playlists);
        let old = requests_since(&mut cmd_rx);
        let old_meta = req_id_for(&old, |req| matches!(req, ApiRequest::UserPlaylists));
        let old_owned = req_id_for(&old, |req| matches!(req, ApiRequest::OwnedPlaylistIds));
        assert!(app.library.loading[LibraryTab::Playlists.index()]);

        // Open an owned playlist while that load is pending: no duplicate
        // membership requests, only Playlist metadata + first tracks page.
        app.open_playlist("p1".to_owned(), PlaylistKind::Yours, "Mine".to_owned());
        let open = requests_since(&mut cmd_rx);
        assert_eq!(
            open.len(),
            2,
            "unexpected requests while membership loads: {open:?}"
        );
        let detail_meta = req_id_for(
            &open,
            |req| matches!(req, ApiRequest::Playlist { uuid } if uuid == "p1"),
        );
        let detail_tracks = req_id_for(
            &open,
            |req| matches!(req, ApiRequest::PlaylistTracks { uuid, .. } if uuid == "p1"),
        );
        respond_ok(
            &mut app,
            detail_meta,
            ApiPayload::Playlist(playlist_meta("p1", "Mine")),
        );
        respond_ok(&mut app, detail_tracks, playlist_page(vec![], 0, None));

        // Rename succeeds while the pre-rename snapshots are still in flight.
        app.rename_playlist("p1".to_owned(), "New Name".to_owned());
        let rename_req = requests_since(&mut cmd_rx);
        let rename_id = req_id_for(
            &rename_req,
            |req| matches!(req, ApiRequest::RenamePlaylist { uuid, name } if uuid == "p1" && name == "New Name"),
        );
        respond_ok(&mut app, rename_id, ApiPayload::Unit);
        assert_eq!(app.playlist_detail.title, "New Name");
        assert!(
            matches!(&app.view, View::Playlist { title, .. } if title == "New Name"),
            "rename Ok must update the view title: {:?}",
            app.view
        );

        // Pre-rename UserPlaylists snapshot: discarded, never applied/synced.
        respond_ok(
            &mut app,
            old_meta,
            ApiPayload::Playlists(vec![playlist_meta("p1", "Old Name")]),
        );
        assert!(
            app.library.playlists.is_empty(),
            "stale pre-rename snapshot must be discarded"
        );
        assert_eq!(app.playlist_detail.title, "New Name");
        assert!(matches!(&app.view, View::Playlist { title, .. } if title == "New Name"));
        assert!(
            app.library.loading[LibraryTab::Playlists.index()],
            "load keeps waiting for the owned ids part"
        );
        let after_meta = requests_since(&mut cmd_rx);
        let (pending_meta, pending_owned) = playlist_membership_requests(&after_meta);
        assert!(
            pending_meta.is_none() && pending_owned.is_none(),
            "no follow-up membership reload may start while the old owned ids request is pending: {after_meta:?}"
        );

        // Pre-rename OwnedPlaylistIds snapshot: also discarded; finish must
        // schedule a fresh follow-up load and keep the rename intact.
        respond_ok(
            &mut app,
            old_owned,
            ApiPayload::OwnedPlaylistIds(HashSet::from(["p1".to_owned()])),
        );
        assert_eq!(
            app.playlist_detail.title, "New Name",
            "discarded snapshot must not sync over the renamed detail"
        );
        assert!(
            matches!(&app.view, View::Playlist { title, .. } if title == "New Name"),
            "discarded snapshot must not overwrite the view title: {:?}",
            app.view
        );
        assert!(app.library.playlists.is_empty());
        assert!(
            app.library.loading[LibraryTab::Playlists.index()],
            "discarded load must immediately start a follow-up reload"
        );
        assert!(
            !app.library.loaded[LibraryTab::Playlists.index()],
            "a never-applied load must not be marked loaded"
        );
        let follow_up = requests_since(&mut cmd_rx);
        let (fresh_meta, fresh_owned) = playlist_membership_requests(&follow_up);
        let fresh_meta = fresh_meta.expect("follow-up must request user playlists");
        let fresh_owned = fresh_owned.expect("follow-up must request owned ids");

        // Fresh authoritative snapshot applies normally.
        respond_ok(
            &mut app,
            fresh_meta,
            ApiPayload::Playlists(vec![playlist_meta("p1", "New Name")]),
        );
        assert!(app.library.loading[LibraryTab::Playlists.index()]);
        respond_ok(
            &mut app,
            fresh_owned,
            ApiPayload::OwnedPlaylistIds(HashSet::from(["p1".to_owned()])),
        );
        assert!(!app.library.loading[LibraryTab::Playlists.index()]);
        assert!(app.library.loaded[LibraryTab::Playlists.index()]);
        assert!(app.library.errors[LibraryTab::Playlists.index()].is_none());
        assert_eq!(app.library.playlists.len(), 1);
        assert_eq!(app.library.playlists[0].title, "New Name");
        assert_eq!(app.playlist_detail.title, "New Name");
        assert!(app.playlist_detail.owned);
        assert!(matches!(&app.view, View::Playlist { title, .. } if title == "New Name"));
        assert_eq!(
            app.toasts.items.last().map(|t| t.text.as_str()),
            Some(strings.playlist_renamed)
        );
    }

    #[test]
    fn delete_unconfirmed_discards_pre_delete_snapshot_and_reconciles_only_on_fresh_reload() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app_with_config(&dir, signed_in_config());
        let strings = i18n::strings(app.lang);
        fill_playlists_library(&mut app, vec![playlist_meta("p1", "Mine")], &["p1"]);

        // Forced reload issued before the delete (stale pre-delete snapshots).
        app.retry_library_tab(LibraryTab::Playlists);
        let old = requests_since(&mut cmd_rx);
        let old_meta = req_id_for(&old, |req| matches!(req, ApiRequest::UserPlaylists));
        let old_owned = req_id_for(&old, |req| matches!(req, ApiRequest::OwnedPlaylistIds));

        app.open_playlist("p1".to_owned(), PlaylistKind::Yours, "Mine".to_owned());
        let open = requests_since(&mut cmd_rx);
        let detail_meta = req_id_for(
            &open,
            |req| matches!(req, ApiRequest::Playlist { uuid } if uuid == "p1"),
        );
        let detail_tracks = req_id_for(
            &open,
            |req| matches!(req, ApiRequest::PlaylistTracks { uuid, .. } if uuid == "p1"),
        );
        respond_ok(
            &mut app,
            detail_meta,
            ApiPayload::Playlist(playlist_meta("p1", "Mine")),
        );
        respond_ok(&mut app, detail_tracks, playlist_page(vec![], 0, None));

        // Delete outcome unknown: flag set and authoritative reload requested
        // (which defers behind the in-flight pre-delete load).
        app.delete_playlist("p1".to_owned());
        let delete_req = requests_since(&mut cmd_rx);
        let delete_id = req_id_for(
            &delete_req,
            |req| matches!(req, ApiRequest::DeletePlaylist { uuid } if uuid == "p1"),
        );
        respond_err(
            &mut app,
            delete_id,
            ApiError::Transport("timeout".to_owned()),
        );
        assert!(app.playlist_delete_unconfirmed.contains("p1"));
        assert!(matches!(&app.view, View::Playlist { uuid, .. } if uuid == "p1"));
        let _ = requests_since(&mut cmd_rx); // detail metadata/tracks refresh requests

        // Stale pre-delete snapshot still contains p1: discarded, must not
        // clear the unconfirmed delete flag or reconcile.
        respond_ok(
            &mut app,
            old_meta,
            ApiPayload::Playlists(vec![playlist_meta("p1", "Mine")]),
        );
        assert!(
            app.playlist_delete_unconfirmed.contains("p1"),
            "stale snapshot must not clear delete reconciliation"
        );
        assert!(matches!(&app.view, View::Playlist { uuid, .. } if uuid == "p1"));
        assert!(app.library.loading[LibraryTab::Playlists.index()]);

        respond_ok(
            &mut app,
            old_owned,
            ApiPayload::OwnedPlaylistIds(HashSet::from(["p1".to_owned()])),
        );
        assert!(
            app.playlist_delete_unconfirmed.contains("p1"),
            "discarded owned snapshot must not reconcile the delete"
        );
        assert!(
            matches!(&app.view, View::Playlist { uuid, .. } if uuid == "p1"),
            "deleted playlist stays visible until an authoritative reload confirms absence"
        );
        assert!(
            app.library.loading[LibraryTab::Playlists.index()],
            "discarded load must schedule a fresh reload"
        );
        let follow_up = requests_since(&mut cmd_rx);
        let (fresh_meta, fresh_owned) = playlist_membership_requests(&follow_up);
        let fresh_meta = fresh_meta.expect("follow-up must request user playlists");
        let fresh_owned = fresh_owned.expect("follow-up must request owned ids");

        // Fresh authoritative reload omits p1 → deletion confirmed.
        respond_ok(&mut app, fresh_meta, ApiPayload::Playlists(vec![]));
        assert!(app.playlist_delete_unconfirmed.contains("p1"));
        respond_ok(
            &mut app,
            fresh_owned,
            ApiPayload::OwnedPlaylistIds(HashSet::new()),
        );
        assert!(app.playlist_delete_unconfirmed.is_empty());
        assert!(!app.library.loading[LibraryTab::Playlists.index()]);
        assert!(app.library.loaded[LibraryTab::Playlists.index()]);
        assert_eq!(app.view, View::Playlists);
        assert_playlist_detail_cleared(&app.playlist_detail);
        assert!(app.library.playlists.is_empty());
        assert_eq!(
            app.toasts.items.last().map(|t| t.text.as_str()),
            Some(strings.playlist_deleted)
        );
    }

    #[test]
    fn save_ok_discards_stale_metadata_and_owned_snapshots_then_applies_fresh_reload() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app_with_config(&dir, signed_in_config());
        fill_playlists_library(&mut app, vec![], &[]);

        app.open_playlist(
            "p2".to_owned(),
            PlaylistKind::Tidal,
            "Tidal List".to_owned(),
        );
        let open = requests_since(&mut cmd_rx);
        let detail_meta = req_id_for(
            &open,
            |req| matches!(req, ApiRequest::Playlist { uuid } if uuid == "p2"),
        );
        let detail_tracks = req_id_for(
            &open,
            |req| matches!(req, ApiRequest::PlaylistTracks { uuid, .. } if uuid == "p2"),
        );
        respond_ok(
            &mut app,
            detail_meta,
            ApiPayload::Playlist(playlist_meta("p2", "Tidal List")),
        );
        respond_ok(&mut app, detail_tracks, playlist_page(vec![], 0, None));
        assert!(!app.playlist_detail.saved);

        // Pre-save library reload in flight (both snapshots omit p2).
        app.retry_library_tab(LibraryTab::Playlists);
        let old = requests_since(&mut cmd_rx);
        let old_meta = req_id_for(&old, |req| matches!(req, ApiRequest::UserPlaylists));
        let old_owned = req_id_for(&old, |req| matches!(req, ApiRequest::OwnedPlaylistIds));

        app.set_playlist_saved("p2".to_owned(), true);
        let save_req = requests_since(&mut cmd_rx);
        let save_id = req_id_for(
            &save_req,
            |req| matches!(req, ApiRequest::SetPlaylistSaved { uuid, saved: true } if uuid == "p2"),
        );
        respond_ok(&mut app, save_id, ApiPayload::Unit);
        assert!(app.playlist_detail.saved);
        assert!(
            requests_since(&mut cmd_rx).is_empty(),
            "save reload defers behind the in-flight pre-save load"
        );

        // Stale pre-save snapshots arrive: must be discarded, keeping saved.
        respond_ok(&mut app, old_meta, ApiPayload::Playlists(vec![]));
        assert!(
            app.playlist_detail.saved,
            "discarded metadata snapshot must not overwrite saved state"
        );
        assert!(app.library.loading[LibraryTab::Playlists.index()]);
        respond_ok(
            &mut app,
            old_owned,
            ApiPayload::OwnedPlaylistIds(HashSet::new()),
        );
        assert!(
            app.playlist_detail.saved,
            "discarded owned snapshot must not sync saved back to false"
        );
        assert!(
            app.library.loading[LibraryTab::Playlists.index()],
            "discarded load must immediately start a fresh follow-up reload"
        );
        let follow_up = requests_since(&mut cmd_rx);
        let (fresh_meta, fresh_owned) = playlist_membership_requests(&follow_up);
        let fresh_meta = fresh_meta.expect("follow-up must request user playlists");
        let fresh_owned = fresh_owned.expect("follow-up must request owned ids");

        respond_ok(
            &mut app,
            fresh_meta,
            ApiPayload::Playlists(vec![playlist_meta("p2", "Tidal List")]),
        );
        assert!(app.library.loading[LibraryTab::Playlists.index()]);
        respond_ok(
            &mut app,
            fresh_owned,
            ApiPayload::OwnedPlaylistIds(HashSet::new()),
        );
        assert!(!app.library.loading[LibraryTab::Playlists.index()]);
        assert!(app.library.loaded[LibraryTab::Playlists.index()]);
        assert!(app.playlist_detail.saved);
        assert!(app.library.playlists.iter().any(|p| p.uuid == "p2"));
    }

    #[test]
    fn delete_ok_preserves_unrelated_history_and_removes_deleted_playlist_entries() {
        // Case 1: opened from Home → delete ends at Playlists; Back returns Home.
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app_with_config(&dir, signed_in_config());
        mark_home_loaded(&mut app);
        fill_playlists_library(&mut app, vec![playlist_meta("p1", "Mine")], &["p1"]);
        app.open_playlist("p1".to_owned(), PlaylistKind::Yours, "Mine".to_owned());
        let _ = requests_since(&mut cmd_rx);
        assert_eq!(app.nav_stack, vec![View::Home]);
        app.delete_playlist("p1".to_owned());
        let reqs = requests_since(&mut cmd_rx);
        let delete_id = req_id_for(
            &reqs,
            |req| matches!(req, ApiRequest::DeletePlaylist { uuid } if uuid == "p1"),
        );
        respond_ok(&mut app, delete_id, ApiPayload::Unit);
        assert_eq!(app.view, View::Playlists);
        assert_eq!(
            app.nav_stack,
            vec![View::Home],
            "deleting a playlist must not wipe unrelated history"
        );
        assert_playlist_detail_cleared(&app.playlist_detail);
        assert!(app.library.playlists.is_empty() && app.library.owned_ids.is_empty());
        let reqs = requests_since(&mut cmd_rx);
        let (p_reload, o_reload) = playlist_membership_requests(&reqs);
        let _ = (
            p_reload.expect("delete reloads playlists"),
            o_reload.expect("delete reloads owned ids"),
        );
        app.back();
        assert_eq!(app.view, View::Home, "Back must return to Home");

        // Case 2: Home → Playlists → detail; delete pops the stale Playlists
        // entry instead of duplicating it, and Back still returns Home.
        let dir2 = tempfile::tempdir().unwrap();
        let (mut app2, mut cmd_rx2) = test_app_with_config(&dir2, signed_in_config());
        mark_home_loaded(&mut app2);
        fill_playlists_library(&mut app2, vec![playlist_meta("p1", "Mine")], &["p1"]);
        app2.open_view(View::Playlists);
        assert_eq!(app2.view, View::Playlists);
        assert_eq!(app2.nav_stack, vec![View::Home]);
        app2.open_playlist("p1".to_owned(), PlaylistKind::Yours, "Mine".to_owned());
        let _ = requests_since(&mut cmd_rx2);
        assert_eq!(app2.nav_stack, vec![View::Home, View::Playlists]);
        app2.delete_playlist("p1".to_owned());
        let reqs = requests_since(&mut cmd_rx2);
        let delete_id = req_id_for(
            &reqs,
            |req| matches!(req, ApiRequest::DeletePlaylist { uuid } if uuid == "p1"),
        );
        respond_ok(&mut app2, delete_id, ApiPayload::Unit);
        assert_eq!(app2.view, View::Playlists);
        assert_eq!(
            app2.nav_stack,
            vec![View::Home],
            "the trailing Playlists entry is popped, not duplicated"
        );
        app2.back();
        assert_eq!(app2.view, View::Home);

        // Case 3: opened from Library → Playlists; unrelated Library history stays.
        let dir3 = tempfile::tempdir().unwrap();
        let (mut app3, mut cmd_rx3) = test_app_with_config(&dir3, signed_in_config());
        mark_home_loaded(&mut app3);
        fill_playlists_library(&mut app3, vec![playlist_meta("p1", "Mine")], &["p1"]);
        app3.open_library_tab(LibraryTab::Tracks);
        let _ = requests_since(&mut cmd_rx3);
        app3.open_playlist("p1".to_owned(), PlaylistKind::Yours, "Mine".to_owned());
        let _ = requests_since(&mut cmd_rx3);
        assert_eq!(
            app3.nav_stack,
            vec![View::Home, View::Library(LibraryTab::Tracks)]
        );
        app3.delete_playlist("p1".to_owned());
        let reqs = requests_since(&mut cmd_rx3);
        let delete_id = req_id_for(
            &reqs,
            |req| matches!(req, ApiRequest::DeletePlaylist { uuid } if uuid == "p1"),
        );
        respond_ok(&mut app3, delete_id, ApiPayload::Unit);
        assert_eq!(app3.view, View::Playlists);
        assert_eq!(
            app3.nav_stack,
            vec![View::Home, View::Library(LibraryTab::Tracks)]
        );
        app3.back();
        assert_eq!(app3.view, View::Library(LibraryTab::Tracks));

        // Case 4: deleting from another view (context menu) keeps the view and
        // strips only the deleted playlist from history.
        let dir4 = tempfile::tempdir().unwrap();
        let (mut app4, mut cmd_rx4) = test_app_with_config(&dir4, signed_in_config());
        fill_playlists_library(
            &mut app4,
            vec![playlist_meta("p1", "Mine"), playlist_meta("p2", "Other")],
            &["p1", "p2"],
        );
        app4.view = View::Settings;
        app4.nav_stack = vec![
            View::Home,
            View::Playlist {
                uuid: "p1".to_owned(),
                kind: PlaylistKind::Yours,
                title: "Mine".to_owned(),
            },
        ];
        app4.delete_playlist("p1".to_owned());
        let reqs = requests_since(&mut cmd_rx4);
        let delete_id = req_id_for(
            &reqs,
            |req| matches!(req, ApiRequest::DeletePlaylist { uuid } if uuid == "p1"),
        );
        respond_ok(&mut app4, delete_id, ApiPayload::Unit);
        assert_eq!(app4.view, View::Settings);
        assert_eq!(app4.nav_stack, vec![View::Home]);
        assert!(!app4.library.playlists.iter().any(|p| p.uuid == "p1"));
        assert!(app4.library.playlists.iter().any(|p| p.uuid == "p2"));
    }

    #[test]
    fn playlist_mutation_guards_refuse_mix_and_non_owned_targets() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app_with_config(&dir, signed_in_config());
        let strings = i18n::strings(app.lang);
        fill_playlists_library(
            &mut app,
            vec![
                Playlist {
                    uuid: "mix-1".to_owned(),
                    title: "Daily Mix".to_owned(),
                    playlist_type: Some("MIX".to_owned()),
                    ..Playlist::default()
                },
                playlist_meta("tidal-1", "Tidal List"),
                playlist_meta("owned-1", "Mine"),
            ],
            &["owned-1"],
        );

        for (uuid, label) in [("mix-1", "mix"), ("tidal-1", "non-owned")] {
            app.rename_playlist(uuid.to_owned(), "Nope".to_owned());
            assert_eq!(
                app.toasts.items.last().map(|t| t.text.as_str()),
                Some(strings.playlist_rename_failed),
                "rename must refuse {label}"
            );
            app.delete_playlist(uuid.to_owned());
            assert_eq!(
                app.toasts.items.last().map(|t| t.text.as_str()),
                Some(strings.playlist_delete_failed),
                "delete must refuse {label}"
            );
        }
        app.set_playlist_saved("mix-1".to_owned(), true);
        assert_eq!(
            app.toasts.items.last().map(|t| t.text.as_str()),
            Some(strings.playlist_save_failed)
        );
        app.set_playlist_saved("owned-1".to_owned(), true);
        assert_eq!(
            app.toasts.items.last().map(|t| t.text.as_str()),
            Some(strings.playlist_save_failed)
        );
        assert!(
            requests_since(&mut cmd_rx).is_empty(),
            "refused mutations must not reach the API"
        );
    }

    #[test]
    fn open_playlist_same_uuid_with_new_title_reloads_without_duplicate_history() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app_with_config(&dir, signed_in_config());
        fill_playlists_library(&mut app, vec![playlist_meta("p1", "Mine")], &["p1"]);
        app.open_playlist("p1".to_owned(), PlaylistKind::Yours, "Title A".to_owned());
        let _ = requests_since(&mut cmd_rx);
        assert_eq!(app.nav_stack, vec![View::Home]);

        app.open_playlist("p1".to_owned(), PlaylistKind::Yours, "Title B".to_owned());
        assert_eq!(
            app.nav_stack,
            vec![View::Home],
            "reopening the same playlist with another title must not push its own view"
        );
        assert!(matches!(&app.view, View::Playlist { title, .. } if title == "Title B"));
        assert_eq!(app.playlist_detail.title, "Title B");
        assert!(app.playlist_detail.loading);
        let reqs = requests_since(&mut cmd_rx);
        assert_eq!(reqs.len(), 2, "unexpected requests: {reqs:?}");
        assert!(reqs.iter().all(|(_, req)| matches!(
            req,
            ApiRequest::Playlist { .. } | ApiRequest::PlaylistTracks { .. }
        )));
    }

    #[test]
    fn search_owned_snapshot_after_playlist_mutation_is_discarded_and_fresh_reload_applies() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app_with_config(&dir, signed_in_config());
        app.open_view(View::Search);
        let preloads = drain_search_preloads(&mut cmd_rx);
        let search_owned = req_id_for(&preloads, |req| matches!(req, ApiRequest::OwnedPlaylistIds));
        assert!(matches!(
            app.pending.get(&search_owned),
            Some(PendingKind::SearchOwnedPlaylistIds)
        ));

        // A playlist mutation moves the Playlists revision while the Search
        // ownership request is still in flight.
        app.set_playlist_saved("p2".to_owned(), true);
        let save_reqs = requests_since(&mut cmd_rx);
        let _save_id = req_id_for(&save_reqs, |req| {
            matches!(req, ApiRequest::SetPlaylistSaved { .. })
        });

        // Stale ownership snapshot: discarded, never publishes, schedules a
        // fresh library Playlists reload.
        respond_ok(
            &mut app,
            search_owned,
            ApiPayload::OwnedPlaylistIds(HashSet::from(["stale-owned".to_owned()])),
        );
        assert!(
            !app.library.owned_ids_loaded,
            "stale Search ownership snapshot must not become authoritative"
        );
        assert!(app.library.owned_ids.is_empty());
        assert!(app.search_ownership_failed());
        let follow_up = requests_since(&mut cmd_rx);
        let (meta, owned) = playlist_membership_requests(&follow_up);
        let meta = meta.expect("follow-up must request user playlists");
        let owned = owned.expect("follow-up must request owned ids");
        assert!(app.library.loading[LibraryTab::Playlists.index()]);

        // Fresh reload applies cleanly and clears the temporary failure state.
        respond_ok(&mut app, meta, ApiPayload::Playlists(vec![]));
        respond_ok(
            &mut app,
            owned,
            ApiPayload::OwnedPlaylistIds(HashSet::from(["fresh-owned".to_owned()])),
        );
        assert!(!app.library.loading[LibraryTab::Playlists.index()]);
        assert!(app.library.loaded[LibraryTab::Playlists.index()]);
        assert!(app.library.owned_ids_loaded);
        assert!(app.library.owned_ids.contains("fresh-owned"));
        assert!(!app.library.owned_ids.contains("stale-owned"));
        assert!(!app.search_ownership_failed());
    }

    // ---------------------------------------------------------------------
    // Task 16 CodeRabbit PR #13 findings
    // ---------------------------------------------------------------------

    #[test]
    fn playlist_detail_keeps_metadata_error_when_tracks_or_more_pages_succeed() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app_with_config(&dir, signed_in_config());
        let strings = i18n::strings(app.lang);
        fill_playlists_library(&mut app, vec![], &[]);

        // Order 1: metadata fails first, then tracks (with a next page) and
        // load-more succeed: the metadata error and Retry must persist.
        app.open_playlist("p1".to_owned(), PlaylistKind::User, "Road Trip".to_owned());
        let open = requests_since(&mut cmd_rx);
        let meta = req_id_for(
            &open,
            |req| matches!(req, ApiRequest::Playlist { uuid } if uuid == "p1"),
        );
        let tracks = req_id_for(
            &open,
            |req| matches!(req, ApiRequest::PlaylistTracks { uuid, .. } if uuid == "p1"),
        );
        respond_err(
            &mut app,
            meta,
            ApiError::Transport("meta timeout".to_owned()),
        );
        assert_eq!(
            app.playlist_detail.error.as_deref(),
            Some(strings.playlist_load_failed)
        );
        assert!(app.playlist_detail.loading);
        respond_ok(
            &mut app,
            tracks,
            playlist_page(vec![item_track(1, "i1")], 2, Some("/next")),
        );
        assert!(!app.playlist_detail.loading);
        assert_eq!(
            app.playlist_detail.error.as_deref(),
            Some(strings.playlist_load_failed),
            "tracks success must not clear the metadata failure"
        );
        app.load_more_playlist_tracks();
        let more = requests_since(&mut cmd_rx);
        let more_id = req_id_for(
            &more,
            |req| matches!(req, ApiRequest::PlaylistTracks { next: Some(next), .. } if next == "/next"),
        );
        assert_eq!(
            app.playlist_detail.error.as_deref(),
            Some(strings.playlist_load_failed),
            "starting load-more must keep the metadata failure visible"
        );
        respond_ok(
            &mut app,
            more_id,
            playlist_page(vec![item_track(2, "i2")], 2, None),
        );
        assert_eq!(app.playlist_detail.tracks.len(), 2);
        assert_eq!(
            app.playlist_detail.error.as_deref(),
            Some(strings.playlist_load_failed),
            "load-more success must not clear the metadata failure"
        );

        // Retry reloads both sources; both succeeding clears the error.
        app.open_playlist("p1".to_owned(), PlaylistKind::User, "Road Trip".to_owned());
        let retry = requests_since(&mut cmd_rx);
        let meta2 = req_id_for(
            &retry,
            |req| matches!(req, ApiRequest::Playlist { uuid } if uuid == "p1"),
        );
        let tracks2 = req_id_for(
            &retry,
            |req| matches!(req, ApiRequest::PlaylistTracks { uuid, .. } if uuid == "p1"),
        );
        assert!(app.playlist_detail.error.is_none());
        assert!(app.playlist_detail.loading);
        respond_ok(
            &mut app,
            meta2,
            ApiPayload::Playlist(playlist_meta("p1", "Road Trip")),
        );
        assert!(
            app.playlist_detail.error.is_none(),
            "retry cleared the previous error while the tracks page is in flight"
        );
        respond_ok(
            &mut app,
            tracks2,
            playlist_page(vec![item_track(1, "i1")], 1, None),
        );
        assert!(!app.playlist_detail.loading);
        assert!(app.playlist_detail.error.is_none());

        // Order 2: tracks fail first, then metadata succeeds; error persists
        // until a fully successful retry.
        let dir2 = tempfile::tempdir().unwrap();
        let (mut app2, mut cmd_rx2) = test_app_with_config(&dir2, signed_in_config());
        fill_playlists_library(&mut app2, vec![], &[]);
        app2.open_playlist("p2".to_owned(), PlaylistKind::User, "List".to_owned());
        let open = requests_since(&mut cmd_rx2);
        let meta = req_id_for(
            &open,
            |req| matches!(req, ApiRequest::Playlist { uuid } if uuid == "p2"),
        );
        let tracks = req_id_for(
            &open,
            |req| matches!(req, ApiRequest::PlaylistTracks { uuid, .. } if uuid == "p2"),
        );
        respond_err(
            &mut app2,
            tracks,
            ApiError::Transport("tracks timeout".to_owned()),
        );
        assert!(!app2.playlist_detail.loading);
        assert_eq!(
            app2.playlist_detail.error.as_deref(),
            Some(strings.playlist_tracks_load_failed)
        );
        respond_ok(
            &mut app2,
            meta,
            ApiPayload::Playlist(playlist_meta("p2", "List")),
        );
        assert_eq!(
            app2.playlist_detail.error.as_deref(),
            Some(strings.playlist_tracks_load_failed),
            "metadata success must not clear the tracks failure"
        );

        app2.open_playlist("p2".to_owned(), PlaylistKind::User, "List".to_owned());
        let retry = requests_since(&mut cmd_rx2);
        let meta2 = req_id_for(
            &retry,
            |req| matches!(req, ApiRequest::Playlist { uuid } if uuid == "p2"),
        );
        let tracks2 = req_id_for(
            &retry,
            |req| matches!(req, ApiRequest::PlaylistTracks { uuid, .. } if uuid == "p2"),
        );
        respond_ok(
            &mut app2,
            meta2,
            ApiPayload::Playlist(playlist_meta("p2", "List")),
        );
        assert!(app2.playlist_detail.loading);
        assert!(app2.playlist_detail.error.is_none());
        respond_ok(&mut app2, tracks2, playlist_page(vec![], 0, None));
        assert!(!app2.playlist_detail.loading);
        assert!(app2.playlist_detail.error.is_none());
    }

    #[test]
    fn create_and_add_preserves_picker_reopened_for_another_track() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app_with_config(&dir, signed_in_config());
        fill_playlists_library(&mut app, vec![], &[]);

        app.pending_add_to_playlist = Some(1);
        app.consume_pending_add_to_playlist();
        assert!(app.playlist_picker.open);
        assert_eq!(app.playlist_picker.track_id, Some(1));
        app.playlist_picker.new_name = "List A".to_owned();
        app.create_playlist("List A".to_owned(), Some(1));
        assert!(!app.playlist_picker.open);
        assert!(app.playlist_picker.busy);
        assert!(app.playlist_picker.track_id.is_none());
        let reqs = requests_since(&mut cmd_rx);
        let create_id = req_id_for(
            &reqs,
            |req| matches!(req, ApiRequest::CreatePlaylist { name } if name == "List A"),
        );

        // Reopen the picker for track B while A's creation is still pending.
        app.pending_add_to_playlist = Some(2);
        app.consume_pending_add_to_playlist();
        assert!(app.playlist_picker.open);
        assert_eq!(app.playlist_picker.track_id, Some(2));
        assert!(app.playlist_picker.busy);
        app.playlist_picker.new_name = "Draft B".to_owned();

        // A's creation succeeds: B's reopened picker stays intact while A is
        // added to the new playlist and busy stays bound to A's chain.
        respond_ok(
            &mut app,
            create_id,
            ApiPayload::Playlist(playlist_meta("new-1", "List A")),
        );
        assert!(
            app.playlist_picker.open,
            "A's creation must not hide B's reopened picker"
        );
        assert_eq!(app.playlist_picker.track_id, Some(2));
        assert_eq!(app.playlist_picker.new_name, "Draft B");
        assert!(app.playlist_picker.busy);
        let reqs = requests_since(&mut cmd_rx);
        let add_a = req_id_for(
            &reqs,
            |req| matches!(req, ApiRequest::AddToPlaylist { uuid, track_id: 1 } if uuid == "new-1"),
        );
        assert!(
            !reqs.iter().any(|(_, req)| match req {
                ApiRequest::AddToPlaylist { track_id: 2, .. } => true,
                ApiRequest::CreatePlaylist { name } => name == "Draft B",
                _ => false,
            }),
            "B must not be submitted automatically: {reqs:?}"
        );

        // A's add settles: busy clears and B's picker is usable with track B.
        respond_ok(
            &mut app,
            add_a,
            ApiPayload::AddOutcome(AddOutcome::Added {
                item_id: "item-a".to_owned(),
            }),
        );
        assert!(!app.playlist_picker.busy);
        assert!(app.playlist_picker.open);
        assert_eq!(app.playlist_picker.track_id, Some(2));
        assert_eq!(app.playlist_picker.new_name, "Draft B");

        // B now submits normally.
        app.add_track_to_playlist("p1".to_owned(), 2);
        assert!(!app.playlist_picker.open);
        assert!(app.playlist_picker.busy);
        let reqs = requests_since(&mut cmd_rx);
        let add_b = req_id_for(
            &reqs,
            |req| matches!(req, ApiRequest::AddToPlaylist { uuid, track_id: 2 } if uuid == "p1"),
        );
        assert!(matches!(
            app.pending.get(&add_b),
            Some(PendingKind::AddToPlaylist { track_id: 2, .. })
        ));

        // Uncertain creation path: B's reopened picker and draft survive and
        // busy settles so B can act immediately.
        let dir2 = tempfile::tempdir().unwrap();
        let (mut app2, mut cmd_rx2) = test_app_with_config(&dir2, signed_in_config());
        fill_playlists_library(&mut app2, vec![], &[]);
        app2.pending_add_to_playlist = Some(3);
        app2.consume_pending_add_to_playlist();
        app2.create_playlist("List C".to_owned(), Some(3));
        let reqs = requests_since(&mut cmd_rx2);
        let create_c = req_id_for(
            &reqs,
            |req| matches!(req, ApiRequest::CreatePlaylist { name } if name == "List C"),
        );
        app2.pending_add_to_playlist = Some(4);
        app2.consume_pending_add_to_playlist();
        app2.playlist_picker.new_name = "Draft D".to_owned();
        respond_err(
            &mut app2,
            create_c,
            ApiError::Transport("timeout".to_owned()),
        );
        assert!(
            app2.playlist_picker.open,
            "uncertain creation must not hide B's reopened picker"
        );
        assert_eq!(app2.playlist_picker.track_id, Some(4));
        assert_eq!(app2.playlist_picker.new_name, "Draft D");
        assert!(!app2.playlist_picker.busy);
        let reqs = requests_since(&mut cmd_rx2);
        assert!(
            !reqs
                .iter()
                .any(|(_, req)| matches!(req, ApiRequest::AddToPlaylist { .. })),
            "uncertain create must not add A: {reqs:?}"
        );
        // B can immediately submit after the uncertain chain settled.
        app2.add_track_to_playlist("p1".to_owned(), 4);
        assert!(!app2.playlist_picker.open);
        let reqs = requests_since(&mut cmd_rx2);
        assert!(reqs.iter().any(|(_, req)| matches!(
            req,
            ApiRequest::AddToPlaylist { uuid, track_id: 4 } if uuid == "p1"
        )));
    }

    #[test]
    fn rename_ok_invalidates_pending_metadata_response() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app_with_config(&dir, signed_in_config());
        let strings = i18n::strings(app.lang);
        fill_playlists_library(&mut app, vec![playlist_meta("p1", "Old")], &["p1"]);
        app.open_playlist("p1".to_owned(), PlaylistKind::Yours, "Old".to_owned());
        let open = requests_since(&mut cmd_rx);
        let old_meta = req_id_for(
            &open,
            |req| matches!(req, ApiRequest::Playlist { uuid } if uuid == "p1"),
        );
        let old_tracks = req_id_for(
            &open,
            |req| matches!(req, ApiRequest::PlaylistTracks { uuid, .. } if uuid == "p1"),
        );

        // Tracks load before the original metadata response arrives.
        respond_ok(
            &mut app,
            old_tracks,
            playlist_page(vec![item_track(1, "i1")], 1, None),
        );
        assert_eq!(app.playlist_detail.tracks.len(), 1);
        assert_eq!(app.playlist_detail.title, "Old");

        // Put a Playlist(p1) entry into nav history so its title is checked too.
        app.open_view(View::Playlists);
        assert!(matches!(
            app.nav_stack.last(),
            Some(View::Playlist { uuid, title, .. }) if uuid == "p1" && title == "Old"
        ));

        app.rename_playlist("p1".to_owned(), "New".to_owned());
        let rename_reqs = requests_since(&mut cmd_rx);
        let rename_id = req_id_for(
            &rename_reqs,
            |req| matches!(req, ApiRequest::RenamePlaylist { uuid, name } if uuid == "p1" && name == "New"),
        );
        respond_ok(&mut app, rename_id, ApiPayload::Unit);
        assert_eq!(app.playlist_detail.title, "New");
        assert!(matches!(
            app.nav_stack.last(),
            Some(View::Playlist { title, .. }) if title == "New"
        ));

        // Rename Ok replaces the pending metadata request so non-title fields
        // are still fetched fresh.
        let after_rename = requests_since(&mut cmd_rx);
        let replacement_meta = req_id_for(
            &after_rename,
            |req| matches!(req, ApiRequest::Playlist { uuid } if uuid == "p1"),
        );
        assert_ne!(replacement_meta, old_meta);

        // Delayed pre-rename metadata arrives after rename Ok: must be ignored
        // entirely (old title, description and cover must not apply).
        respond_ok(
            &mut app,
            old_meta,
            ApiPayload::Playlist(Playlist {
                uuid: "p1".to_owned(),
                title: "Old".to_owned(),
                description: Some("Old desc".to_owned()),
                cover: Some("old-cover".to_owned()),
                ..playlist_meta("p1", "Old")
            }),
        );
        assert_eq!(
            app.playlist_detail.title, "New",
            "pre-rename metadata must not restore the old title"
        );
        assert!(app.playlist_detail.description.is_none());
        assert!(app.playlist_detail.cover.is_none());
        assert!(matches!(
            app.nav_stack.last(),
            Some(View::Playlist { title, .. }) if title == "New"
        ));
        assert_eq!(app.library.playlists[0].title, "New");

        // The replacement metadata response applies the fresh description,
        // cover and title.
        respond_ok(
            &mut app,
            replacement_meta,
            ApiPayload::Playlist(Playlist {
                uuid: "p1".to_owned(),
                title: "New".to_owned(),
                number_of_tracks: Some(1),
                description: Some("Fresh desc".to_owned()),
                cover: Some("fresh-cover".to_owned()),
                ..Playlist::default()
            }),
        );
        assert_eq!(app.playlist_detail.title, "New");
        assert_eq!(
            app.playlist_detail.description.as_deref(),
            Some("Fresh desc")
        );
        assert_eq!(app.playlist_detail.cover.as_deref(), Some("fresh-cover"));
        assert_eq!(app.playlist_detail.tracks.len(), 1);

        // A fresh metadata request after the rename still applies.
        app.open_playlist("p1".to_owned(), PlaylistKind::Yours, "New".to_owned());
        let reopen = requests_since(&mut cmd_rx);
        let new_meta = req_id_for(
            &reopen,
            |req| matches!(req, ApiRequest::Playlist { uuid } if uuid == "p1"),
        );
        respond_ok(
            &mut app,
            new_meta,
            ApiPayload::Playlist(playlist_meta("p1", "Newest")),
        );
        assert_eq!(app.playlist_detail.title, "Newest");

        // Dispatch failure of the replacement metadata request surfaces a
        // retryable error and still ignores the old pre-rename response.
        let dir2 = tempfile::tempdir().unwrap();
        let TestEnv {
            mut app,
            mut api_cmds,
            api_tx,
            ..
        } = test_playback_env(&dir2, signed_in_config());
        fill_playlists_library(&mut app, vec![playlist_meta("p1", "Old")], &["p1"]);
        app.open_playlist("p1".to_owned(), PlaylistKind::Yours, "Old".to_owned());
        let open2 = requests_since(&mut api_cmds);
        let old_meta2 = req_id_for(
            &open2,
            |req| matches!(req, ApiRequest::Playlist { uuid } if uuid == "p1"),
        );
        let tracks2 = req_id_for(
            &open2,
            |req| matches!(req, ApiRequest::PlaylistTracks { uuid, .. } if uuid == "p1"),
        );
        respond_ok(
            &mut app,
            tracks2,
            playlist_page(vec![item_track(1, "i1")], 1, None),
        );
        app.rename_playlist("p1".to_owned(), "New".to_owned());
        let rename_reqs2 = requests_since(&mut api_cmds);
        let rename_id2 = req_id_for(
            &rename_reqs2,
            |req| matches!(req, ApiRequest::RenamePlaylist { uuid, name } if uuid == "p1" && name == "New"),
        );
        drop(api_cmds);
        drop(api_tx);
        respond_ok(&mut app, rename_id2, ApiPayload::Unit);
        assert_eq!(app.playlist_detail.title, "New");
        assert_eq!(
            app.playlist_detail.error.as_deref(),
            Some(strings.playlist_load_failed),
            "failed replacement metadata dispatch must surface a retryable error"
        );
        respond_ok(
            &mut app,
            old_meta2,
            ApiPayload::Playlist(Playlist {
                uuid: "p1".to_owned(),
                title: "Old".to_owned(),
                description: Some("Old desc".to_owned()),
                cover: Some("old-cover".to_owned()),
                ..playlist_meta("p1", "Old")
            }),
        );
        assert_eq!(app.playlist_detail.title, "New");
        assert!(app.playlist_detail.description.is_none());
        assert!(app.playlist_detail.cover.is_none());
    }

    #[test]
    fn set_playlist_saved_refuses_second_request_while_same_playlist_pending() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app_with_config(&dir, signed_in_config());
        fill_playlists_library(&mut app, vec![], &[]);
        app.open_playlist(
            "p2".to_owned(),
            PlaylistKind::Tidal,
            "Tidal List".to_owned(),
        );
        let open = requests_since(&mut cmd_rx);
        let meta = req_id_for(&open, |req| matches!(req, ApiRequest::Playlist { .. }));
        let tracks = req_id_for(&open, |req| {
            matches!(req, ApiRequest::PlaylistTracks { .. })
        });
        respond_ok(
            &mut app,
            meta,
            ApiPayload::Playlist(playlist_meta("p2", "Tidal List")),
        );
        respond_ok(&mut app, tracks, playlist_page(vec![], 0, None));

        app.set_playlist_saved("p2".to_owned(), true);
        let reqs = requests_since(&mut cmd_rx);
        let save_id = req_id_for(
            &reqs,
            |req| matches!(req, ApiRequest::SetPlaylistSaved { uuid, saved: true } if uuid == "p2"),
        );

        // A second Save or a quick Unsave while the first request is pending
        // must not reach the network (avoids reordered POST/DELETE).
        app.set_playlist_saved("p2".to_owned(), true);
        app.set_playlist_saved("p2".to_owned(), false);
        assert!(
            requests_since(&mut cmd_rx).is_empty(),
            "second save/unsave for the pending playlist must be ignored"
        );
        assert_eq!(
            app.pending
                .values()
                .filter(|kind| matches!(
                    kind,
                    PendingKind::SetPlaylistSaved { uuid, .. } if uuid == "p2"
                ))
                .count(),
            1
        );

        // Another playlist is independent and still allowed.
        app.set_playlist_saved("p3".to_owned(), true);
        let reqs = requests_since(&mut cmd_rx);
        assert!(reqs.iter().any(|(_, req)| matches!(
            req,
            ApiRequest::SetPlaylistSaved { uuid, saved: true } if uuid == "p3"
        )));

        // After p2 settles, a new save/unsave for p2 is accepted again.
        respond_ok(&mut app, save_id, ApiPayload::Unit);
        assert!(app.playlist_detail.saved);
        let _ = requests_since(&mut cmd_rx); // membership reload from Save Ok
        app.set_playlist_saved("p2".to_owned(), false);
        let reqs = requests_since(&mut cmd_rx);
        assert!(reqs.iter().any(|(_, req)| matches!(
            req,
            ApiRequest::SetPlaylistSaved { uuid, saved: false } if uuid == "p2"
        )));
    }

    #[test]
    fn remove_track_removes_only_exact_item_id_and_never_falls_back_to_track_id() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app_with_config(&dir, signed_in_config());
        fill_playlists_library(&mut app, vec![playlist_meta("p1", "Mine")], &["p1"]);
        app.open_playlist("p1".to_owned(), PlaylistKind::Yours, "Mine".to_owned());
        let open = requests_since(&mut cmd_rx);
        let meta = req_id_for(&open, |req| matches!(req, ApiRequest::Playlist { .. }));
        let tracks = req_id_for(&open, |req| {
            matches!(req, ApiRequest::PlaylistTracks { .. })
        });
        respond_ok(
            &mut app,
            meta,
            ApiPayload::Playlist(playlist_meta("p1", "Mine")),
        );
        respond_ok(
            &mut app,
            tracks,
            playlist_page(
                vec![
                    item_track(5, "dup-1"),
                    item_track(5, "dup-2"),
                    item_track(6, "i6"),
                ],
                3,
                None,
            ),
        );

        // Removing the second occurrence must keep the first occurrence of the
        // same track id and decrement the total once.
        app.remove_track_from_playlist("p1".to_owned(), &item_track(5, "dup-2"));
        let reqs = requests_since(&mut cmd_rx);
        let remove_id = req_id_for(&reqs, |req| {
            matches!(
                req,
                ApiRequest::RemoveFromPlaylist { track_id: 5, item_id, .. } if item_id == "dup-2"
            )
        });
        respond_ok(&mut app, remove_id, ApiPayload::Unit);
        assert_eq!(
            app.playlist_detail
                .tracks
                .iter()
                .map(|t| t.playlist_item_id.as_deref().unwrap_or(""))
                .collect::<Vec<_>>(),
            vec!["dup-1", "i6"]
        );
        assert_eq!(app.playlist_detail.total, 2);
        let reqs = requests_since(&mut cmd_rx);
        let refresh = req_id_for(
            &reqs,
            |req| matches!(req, ApiRequest::PlaylistTracks { uuid, next: None } if uuid == "p1"),
        );
        respond_ok(
            &mut app,
            refresh,
            playlist_page(vec![item_track(5, "dup-1"), item_track(6, "i6")], 2, None),
        );

        // Removing an item id absent from the loaded page must never fall back
        // to track id (which would hide the remaining dup-1 occurrence).
        app.remove_track_from_playlist("p1".to_owned(), &item_track(5, "not-on-page"));
        let reqs = requests_since(&mut cmd_rx);
        let remove_absent = req_id_for(&reqs, |req| {
            matches!(
                req,
                ApiRequest::RemoveFromPlaylist { track_id: 5, item_id, .. } if item_id == "not-on-page"
            )
        });
        respond_ok(&mut app, remove_absent, ApiPayload::Unit);
        assert_eq!(
            app.playlist_detail
                .tracks
                .iter()
                .map(|t| t.playlist_item_id.as_deref().unwrap_or(""))
                .collect::<Vec<_>>(),
            vec!["dup-1", "i6"],
            "absent item id must not remove/hide another occurrence"
        );
        assert!(
            app.playlist_detail.total >= app.playlist_detail.tracks.len() as u32,
            "total must never drop below the retained rows"
        );
        assert_eq!(app.playlist_detail.total, 2);
        let reqs = requests_since(&mut cmd_rx);
        assert!(reqs.iter().any(|(_, req)| matches!(
            req,
            ApiRequest::PlaylistTracks { uuid, next: None } if uuid == "p1"
        )));
    }

    #[test]
    fn remove_track_absent_target_keeps_consistent_total_until_refresh_reconciles() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app_with_config(&dir, signed_in_config());
        fill_playlists_library(&mut app, vec![playlist_meta("p1", "Mine")], &["p1"]);
        app.open_playlist("p1".to_owned(), PlaylistKind::Yours, "Mine".to_owned());
        let open = requests_since(&mut cmd_rx);
        let meta = req_id_for(&open, |req| matches!(req, ApiRequest::Playlist { .. }));
        let tracks = req_id_for(&open, |req| {
            matches!(req, ApiRequest::PlaylistTracks { .. })
        });
        respond_ok(
            &mut app,
            meta,
            ApiPayload::Playlist(playlist_meta("p1", "Mine")),
        );
        respond_ok(
            &mut app,
            tracks,
            playlist_page(vec![item_track(5, "dup-1"), item_track(6, "i6")], 2, None),
        );

        // Confirmed removal of an item not present in the loaded rows: no row
        // is removed and total stays >= retained rows; the authoritative
        // refresh supplies the real total/rows.
        app.remove_track_from_playlist("p1".to_owned(), &item_track(5, "absent"));
        let reqs = requests_since(&mut cmd_rx);
        let remove_id = req_id_for(
            &reqs,
            |req| matches!(req, ApiRequest::RemoveFromPlaylist { item_id, .. } if item_id == "absent"),
        );
        respond_ok(&mut app, remove_id, ApiPayload::Unit);
        assert_eq!(app.playlist_detail.tracks.len(), 2);
        assert_eq!(
            app.playlist_detail.total, 2,
            "absent target must not shrink total below the retained rows"
        );
        let reqs = requests_since(&mut cmd_rx);
        let refresh = req_id_for(
            &reqs,
            |req| matches!(req, ApiRequest::PlaylistTracks { uuid, next: None } if uuid == "p1"),
        );
        // Authoritative refresh reconciles rows and total.
        respond_ok(
            &mut app,
            refresh,
            playlist_page(vec![item_track(6, "i6")], 1, None),
        );
        assert_eq!(
            app.playlist_detail
                .tracks
                .iter()
                .map(|t| t.playlist_item_id.as_deref().unwrap_or(""))
                .collect::<Vec<_>>(),
            vec!["i6"]
        );
        assert_eq!(app.playlist_detail.total, 1);
        assert!(!app.playlist_tracks_is_stale("p1"));
    }

    #[test]
    fn pre_removal_tracks_response_is_discarded_and_authoritative_reload_applied() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app_with_config(&dir, signed_in_config());
        fill_playlists_library(&mut app, vec![playlist_meta("p1", "Mine")], &["p1"]);
        app.open_playlist("p1".to_owned(), PlaylistKind::Yours, "Mine".to_owned());
        let open = requests_since(&mut cmd_rx);
        let _meta = req_id_for(&open, |req| matches!(req, ApiRequest::Playlist { .. }));
        let tracks = req_id_for(&open, |req| {
            matches!(req, ApiRequest::PlaylistTracks { .. })
        });

        // A removal starts while the initial tracks request is still pending.
        app.remove_track_from_playlist("p1".to_owned(), &item_track(1, "i1"));
        let reqs = requests_since(&mut cmd_rx);
        let remove_id = req_id_for(
            &reqs,
            |req| matches!(req, ApiRequest::RemoveFromPlaylist { track_id: 1, item_id, .. } if item_id == "i1"),
        );

        // Pre-removal tracks response arrives for the active initial request:
        // the moved revision marks it stale, so it is discarded and a fresh
        // authoritative reload is scheduled.
        respond_ok(
            &mut app,
            tracks,
            playlist_page(vec![item_track(1, "i1"), item_track(2, "i2")], 2, None),
        );
        assert!(
            app.playlist_detail.tracks.is_empty(),
            "pre-removal tracks response must be discarded"
        );
        assert!(app.playlist_detail.loading);
        let reqs = requests_since(&mut cmd_rx);
        let refresh1 = req_id_for(
            &reqs,
            |req| matches!(req, ApiRequest::PlaylistTracks { uuid, next: None } if uuid == "p1"),
        );

        // Removal Ok bumps the revision again and supersedes that refresh with
        // a post-removal authoritative reload.
        respond_ok(&mut app, remove_id, ApiPayload::Unit);
        let reqs = requests_since(&mut cmd_rx);
        let refresh2 = req_id_for(
            &reqs,
            |req| matches!(req, ApiRequest::PlaylistTracks { uuid, next: None } if uuid == "p1"),
        );
        assert_ne!(refresh1, refresh2);

        // The superseded reload landing late cannot restore the removed row.
        respond_ok(
            &mut app,
            refresh1,
            playlist_page(vec![item_track(1, "i1"), item_track(2, "i2")], 2, None),
        );
        assert!(app.playlist_detail.tracks.is_empty());

        respond_ok(
            &mut app,
            refresh2,
            playlist_page(vec![item_track(2, "i2")], 1, None),
        );
        assert!(!app.playlist_detail.loading);
        assert!(app.playlist_detail.error.is_none());
        assert_eq!(
            app.playlist_detail
                .tracks
                .iter()
                .map(|t| t.playlist_item_id.as_deref().unwrap_or(""))
                .collect::<Vec<_>>(),
            vec!["i2"]
        );
        assert_eq!(app.playlist_detail.total, 1);
    }

    #[test]
    fn multiple_unconfirmed_deletes_reconcile_independently_on_fresh_snapshot() {
        // Case 1: two uncertain deletes; fresh snapshot lacks both → both
        // confirmed and both nav entries removed.
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app_with_config(&dir, signed_in_config());
        fill_playlists_library(
            &mut app,
            vec![
                playlist_meta("p1", "One"),
                playlist_meta("p2", "Two"),
                playlist_meta("p3", "Three"),
            ],
            &["p1", "p2", "p3"],
        );
        app.view = View::Settings;
        app.nav_stack = vec![
            View::Home,
            View::Playlist {
                uuid: "p1".to_owned(),
                kind: PlaylistKind::Yours,
                title: "One".to_owned(),
            },
            View::Playlist {
                uuid: "p2".to_owned(),
                kind: PlaylistKind::Yours,
                title: "Two".to_owned(),
            },
            View::Playlist {
                uuid: "p3".to_owned(),
                kind: PlaylistKind::Yours,
                title: "Three".to_owned(),
            },
        ];
        app.delete_playlist("p1".to_owned());
        let reqs = requests_since(&mut cmd_rx);
        let del1 = req_id_for(
            &reqs,
            |req| matches!(req, ApiRequest::DeletePlaylist { uuid } if uuid == "p1"),
        );
        respond_err(&mut app, del1, ApiError::Transport("timeout".to_owned()));
        let reqs = requests_since(&mut cmd_rx);
        let (meta1, owned1) = playlist_membership_requests(&reqs);
        let meta1 = meta1.expect("first uncertain delete reloads playlists");
        let owned1 = owned1.expect("first uncertain delete reloads owned ids");

        app.delete_playlist("p2".to_owned());
        let reqs = requests_since(&mut cmd_rx);
        let del2 = req_id_for(
            &reqs,
            |req| matches!(req, ApiRequest::DeletePlaylist { uuid } if uuid == "p2"),
        );
        respond_err(&mut app, del2, ApiError::Transport("timeout".to_owned()));
        assert!(
            requests_since(&mut cmd_rx).is_empty(),
            "second uncertain delete defers its reload behind the in-flight one"
        );

        // Pre-delete snapshots are stale (revision moved) and discarded.
        respond_ok(
            &mut app,
            meta1,
            ApiPayload::Playlists(vec![
                playlist_meta("p1", "One"),
                playlist_meta("p2", "Two"),
                playlist_meta("p3", "Three"),
            ]),
        );
        respond_ok(
            &mut app,
            owned1,
            ApiPayload::OwnedPlaylistIds(
                ["p1".to_owned(), "p2".to_owned(), "p3".to_owned()]
                    .into_iter()
                    .collect(),
            ),
        );
        let reqs = requests_since(&mut cmd_rx);
        let (meta2, owned2) = playlist_membership_requests(&reqs);
        let meta2 = meta2.expect("discarded load starts follow-up reload");
        let owned2 = owned2.expect("discarded load starts follow-up owned reload");

        // Fresh authoritative snapshot lacks p1 and p2: confirm both.
        respond_ok(
            &mut app,
            meta2,
            ApiPayload::Playlists(vec![playlist_meta("p3", "Three")]),
        );
        respond_ok(
            &mut app,
            owned2,
            ApiPayload::OwnedPlaylistIds(HashSet::from(["p3".to_owned()])),
        );
        assert_eq!(app.view, View::Settings);
        assert_eq!(
            app.nav_stack,
            vec![
                View::Home,
                View::Playlist {
                    uuid: "p3".to_owned(),
                    kind: PlaylistKind::Yours,
                    title: "Three".to_owned(),
                },
            ],
            "both confirmed deleted playlists must be removed from history"
        );
        assert_eq!(
            app.library
                .playlists
                .iter()
                .map(|p| p.uuid.as_str())
                .collect::<Vec<_>>(),
            vec!["p3"]
        );
        assert!(app.library.owned_ids.contains("p3"));
        assert!(!app.library.owned_ids.contains("p1") && !app.library.owned_ids.contains("p2"));
        assert_eq!(
            app.toasts.items.last().map(|t| t.text.as_str()),
            Some(i18n::strings(app.lang).playlist_deleted)
        );

        // Case 2: fresh snapshot still contains p2 → only p1 confirmed; p2's
        // uncertainty clears while p2 stays in library and history.
        let dir2 = tempfile::tempdir().unwrap();
        let (mut app2, mut cmd_rx2) = test_app_with_config(&dir2, signed_in_config());
        fill_playlists_library(
            &mut app2,
            vec![playlist_meta("p1", "One"), playlist_meta("p2", "Two")],
            &["p1", "p2"],
        );
        app2.view = View::Settings;
        app2.nav_stack = vec![
            View::Home,
            View::Playlist {
                uuid: "p1".to_owned(),
                kind: PlaylistKind::Yours,
                title: "One".to_owned(),
            },
            View::Playlist {
                uuid: "p2".to_owned(),
                kind: PlaylistKind::Yours,
                title: "Two".to_owned(),
            },
        ];
        app2.delete_playlist("p1".to_owned());
        let reqs = requests_since(&mut cmd_rx2);
        let del1 = req_id_for(
            &reqs,
            |req| matches!(req, ApiRequest::DeletePlaylist { uuid } if uuid == "p1"),
        );
        respond_err(&mut app2, del1, ApiError::Transport("timeout".to_owned()));
        let reqs = requests_since(&mut cmd_rx2);
        let (meta1, owned1) = playlist_membership_requests(&reqs);
        let meta1 = meta1.expect("reload requests playlists");
        let owned1 = owned1.expect("reload requests owned ids");
        app2.delete_playlist("p2".to_owned());
        let reqs = requests_since(&mut cmd_rx2);
        let del2 = req_id_for(
            &reqs,
            |req| matches!(req, ApiRequest::DeletePlaylist { uuid } if uuid == "p2"),
        );
        respond_err(&mut app2, del2, ApiError::Transport("timeout".to_owned()));
        assert!(requests_since(&mut cmd_rx2).is_empty());
        respond_ok(
            &mut app2,
            meta1,
            ApiPayload::Playlists(vec![playlist_meta("p1", "One"), playlist_meta("p2", "Two")]),
        );
        respond_ok(
            &mut app2,
            owned1,
            ApiPayload::OwnedPlaylistIds(HashSet::from(["p1".to_owned(), "p2".to_owned()])),
        );
        let reqs = requests_since(&mut cmd_rx2);
        let (meta2, owned2) = playlist_membership_requests(&reqs);
        let meta2 = meta2.expect("follow-up reload requests playlists");
        let owned2 = owned2.expect("follow-up reload requests owned ids");
        respond_ok(
            &mut app2,
            meta2,
            ApiPayload::Playlists(vec![playlist_meta("p2", "Two")]),
        );
        respond_ok(
            &mut app2,
            owned2,
            ApiPayload::OwnedPlaylistIds(HashSet::from(["p2".to_owned()])),
        );
        assert_eq!(app2.view, View::Settings);
        assert!(
            !app2
                .nav_stack
                .iter()
                .any(|view| matches!(view, View::Playlist { uuid, .. } if uuid == "p1")),
            "confirmed deleted p1 must leave history"
        );
        assert!(
            app2.nav_stack
                .iter()
                .any(|view| matches!(view, View::Playlist { uuid, .. } if uuid == "p2")),
            "still-existing p2 must stay in history"
        );
        assert!(!app2.library.playlists.iter().any(|p| p.uuid == "p1"));
        assert!(app2.library.playlists.iter().any(|p| p.uuid == "p2"));
        assert!(app2.library.owned_ids.contains("p2") && !app2.library.owned_ids.contains("p1"));
    }

    #[test]
    fn move_playlist_track_refuses_boundary_down_while_next_page_pending() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app_with_config(&dir, signed_in_config());
        fill_playlists_library(&mut app, vec![playlist_meta("p1", "Mine")], &["p1"]);
        app.open_playlist("p1".to_owned(), PlaylistKind::Yours, "Mine".to_owned());
        let open = requests_since(&mut cmd_rx);
        let meta = req_id_for(&open, |req| matches!(req, ApiRequest::Playlist { .. }));
        let tracks = req_id_for(&open, |req| {
            matches!(req, ApiRequest::PlaylistTracks { .. })
        });
        respond_ok(
            &mut app,
            meta,
            ApiPayload::Playlist(playlist_meta("p1", "Mine")),
        );
        respond_ok(
            &mut app,
            tracks,
            playlist_page(
                vec![item_track(1, "i1"), item_track(2, "i2")],
                3,
                Some("/next"),
            ),
        );

        // Two loaded tracks from a longer playlist: moving the first one down
        // would need the unseen anchor at index 2 → refused without a request.
        app.move_playlist_track("p1".to_owned(), 0, false);
        assert!(
            requests_since(&mut cmd_rx).is_empty(),
            "boundary Down while next is Some must not send a move"
        );
        assert!(!app.playlist_move_busy());

        // Once the playlist is known complete, the same move targets the end.
        app.playlist_detail.next = None;
        app.move_playlist_track("p1".to_owned(), 0, false);
        let reqs = requests_since(&mut cmd_rx);
        assert!(reqs.iter().any(|(_, req)| matches!(
            req,
            ApiRequest::MovePlaylistItem { uuid, track_id: 1, item_id, before_item_id: None }
                if uuid == "p1" && item_id == "i1"
        )));
    }

    // ---------------------------------------------------------------------
    // Task 16 CodeRabbit PR #13 fix round 2 (bounded final)
    // ---------------------------------------------------------------------

    #[test]
    fn move_ok_marks_tracks_stale_until_authoritative_refresh_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app_with_config(&dir, signed_in_config());
        let strings = i18n::strings(app.lang);
        fill_playlists_library(&mut app, vec![playlist_meta("p1", "Mine")], &["p1"]);
        app.open_playlist("p1".to_owned(), PlaylistKind::Yours, "Mine".to_owned());
        let open = requests_since(&mut cmd_rx);
        let meta = req_id_for(&open, |req| matches!(req, ApiRequest::Playlist { .. }));
        let tracks = req_id_for(&open, |req| {
            matches!(req, ApiRequest::PlaylistTracks { .. })
        });
        respond_ok(
            &mut app,
            meta,
            ApiPayload::Playlist(playlist_meta("p1", "Mine")),
        );
        respond_ok(
            &mut app,
            tracks,
            playlist_page(vec![item_track(1, "i1"), item_track(2, "i2")], 2, None),
        );
        assert!(!app.playlist_tracks_is_stale("p1"));

        app.move_playlist_track("p1".to_owned(), 1, true);
        let reqs = requests_since(&mut cmd_rx);
        let move_id = req_id_for(&reqs, |req| {
            matches!(req, ApiRequest::MovePlaylistItem { .. })
        });
        respond_ok(&mut app, move_id, ApiPayload::Unit);
        assert!(
            app.playlist_tracks_is_stale("p1"),
            "confirmed move must block the retained pre-move snapshot"
        );
        let reqs = requests_since(&mut cmd_rx);
        let refresh1 = req_id_for(
            &reqs,
            |req| matches!(req, ApiRequest::PlaylistTracks { uuid, next: None } if uuid == "p1"),
        );
        assert!(app.playlist_tracks_is_stale("p1"));

        // Failed authoritative refresh keeps the snapshot blocked/stale.
        respond_err(
            &mut app,
            refresh1,
            ApiError::Transport("timeout".to_owned()),
        );
        assert!(
            app.playlist_tracks_is_stale("p1"),
            "refresh failure must not clear the stale block"
        );
        assert!(!app.playlist_detail.loading);
        assert!(!app.playlist_detail.loading_more);
        assert_eq!(
            app.playlist_detail.error.as_deref(),
            Some(strings.playlist_tracks_load_failed)
        );
        assert_eq!(app.playlist_detail.tracks.len(), 2);

        // Retry (open_playlist) keeps the stale block until the first page
        // succeeds, then clears it and applies the authoritative order.
        app.open_playlist("p1".to_owned(), PlaylistKind::Yours, "Mine".to_owned());
        let retry = requests_since(&mut cmd_rx);
        let meta2 = req_id_for(
            &retry,
            |req| matches!(req, ApiRequest::Playlist { uuid } if uuid == "p1"),
        );
        let tracks2 = req_id_for(
            &retry,
            |req| matches!(req, ApiRequest::PlaylistTracks { uuid, .. } if uuid == "p1"),
        );
        assert!(
            app.playlist_tracks_is_stale("p1"),
            "reopen/retry must not clear stale before authoritative success"
        );
        respond_ok(
            &mut app,
            meta2,
            ApiPayload::Playlist(playlist_meta("p1", "Mine")),
        );
        assert!(app.playlist_tracks_is_stale("p1"));
        respond_ok(
            &mut app,
            tracks2,
            playlist_page(vec![item_track(2, "i2"), item_track(1, "i1")], 2, None),
        );
        assert!(
            !app.playlist_tracks_is_stale("p1"),
            "authoritative refresh success clears the stale block"
        );
        assert!(app.playlist_detail.error.is_none());
        assert_eq!(
            app.playlist_detail
                .tracks
                .iter()
                .map(|t| t.playlist_item_id.as_deref().unwrap_or(""))
                .collect::<Vec<_>>(),
            vec!["i2", "i1"]
        );
    }

    #[test]
    fn move_ok_after_reopen_still_schedules_authoritative_refresh() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app_with_config(&dir, signed_in_config());
        fill_playlists_library(&mut app, vec![playlist_meta("p1", "Mine")], &["p1"]);
        app.open_playlist("p1".to_owned(), PlaylistKind::Yours, "Mine".to_owned());
        let open = requests_since(&mut cmd_rx);
        let meta = req_id_for(&open, |req| matches!(req, ApiRequest::Playlist { .. }));
        let tracks = req_id_for(&open, |req| {
            matches!(req, ApiRequest::PlaylistTracks { .. })
        });
        respond_ok(
            &mut app,
            meta,
            ApiPayload::Playlist(playlist_meta("p1", "Mine")),
        );
        respond_ok(
            &mut app,
            tracks,
            playlist_page(
                vec![
                    item_track(1, "i1"),
                    item_track(2, "i2"),
                    item_track(3, "i3"),
                ],
                3,
                None,
            ),
        );

        // Start a move, then leave/reopen the same playlist before the move
        // response arrives.
        app.move_playlist_track("p1".to_owned(), 2, true);
        let reqs = requests_since(&mut cmd_rx);
        let move_id = req_id_for(&reqs, |req| {
            matches!(req, ApiRequest::MovePlaylistItem { .. })
        });
        app.open_playlist("p1".to_owned(), PlaylistKind::Yours, "Mine".to_owned());
        let reopen = requests_since(&mut cmd_rx);
        let _reopen_meta = req_id_for(
            &reopen,
            |req| matches!(req, ApiRequest::Playlist { uuid } if uuid == "p1"),
        );
        let reopen_tracks = req_id_for(
            &reopen,
            |req| matches!(req, ApiRequest::PlaylistTracks { uuid, .. } if uuid == "p1"),
        );
        assert!(
            app.playlist_move_busy(),
            "pending move must survive reopening detail"
        );
        assert!(
            app.playlist_tracks_is_stale("p1"),
            "reopened view stays blocked while the move outcome is pending"
        );

        // The reopened pre-move read lands (visible, still blocked).
        respond_ok(
            &mut app,
            reopen_tracks,
            playlist_page(
                vec![
                    item_track(1, "i1"),
                    item_track(2, "i2"),
                    item_track(3, "i3"),
                ],
                3,
                None,
            ),
        );
        assert_eq!(
            app.playlist_detail
                .tracks
                .iter()
                .map(|t| t.playlist_item_id.as_deref().unwrap_or(""))
                .collect::<Vec<_>>(),
            vec!["i1", "i2", "i3"]
        );
        assert!(app.playlist_tracks_is_stale("p1"));

        // Later move Ok still bumps the revision and schedules an authoritative
        // refresh for the reopened view.
        respond_ok(&mut app, move_id, ApiPayload::Unit);
        assert!(app.playlist_tracks_is_stale("p1"));
        assert!(
            app.playlist_move_busy(),
            "authoritative refresh keeps the view guarded while pending"
        );
        let reqs = requests_since(&mut cmd_rx);
        let refresh = req_id_for(
            &reqs,
            |req| matches!(req, ApiRequest::PlaylistTracks { uuid, next: None } if uuid == "p1"),
        );
        respond_ok(
            &mut app,
            refresh,
            playlist_page(
                vec![
                    item_track(1, "i1"),
                    item_track(3, "i3"),
                    item_track(2, "i2"),
                ],
                3,
                None,
            ),
        );
        assert!(!app.playlist_move_busy());
        assert_eq!(
            app.playlist_detail
                .tracks
                .iter()
                .map(|t| t.playlist_item_id.as_deref().unwrap_or(""))
                .collect::<Vec<_>>(),
            vec!["i1", "i3", "i2"]
        );
        assert!(!app.playlist_tracks_is_stale("p1"));
        assert!(app.playlist_detail.error.is_none());

        // Unknown move error after reopen also forces the authoritative reload.
        let dir2 = tempfile::tempdir().unwrap();
        let (mut app2, mut cmd_rx2) = test_app_with_config(&dir2, signed_in_config());
        fill_playlists_library(&mut app2, vec![playlist_meta("p1", "Mine")], &["p1"]);
        app2.open_playlist("p1".to_owned(), PlaylistKind::Yours, "Mine".to_owned());
        let open = requests_since(&mut cmd_rx2);
        let meta = req_id_for(&open, |req| matches!(req, ApiRequest::Playlist { .. }));
        let tracks = req_id_for(&open, |req| {
            matches!(req, ApiRequest::PlaylistTracks { .. })
        });
        respond_ok(
            &mut app2,
            meta,
            ApiPayload::Playlist(playlist_meta("p1", "Mine")),
        );
        respond_ok(
            &mut app2,
            tracks,
            playlist_page(vec![item_track(1, "i1"), item_track(2, "i2")], 2, None),
        );
        app2.move_playlist_track("p1".to_owned(), 1, true);
        let reqs = requests_since(&mut cmd_rx2);
        let move_id = req_id_for(&reqs, |req| {
            matches!(req, ApiRequest::MovePlaylistItem { .. })
        });
        app2.open_playlist("p1".to_owned(), PlaylistKind::Yours, "Mine".to_owned());
        let reopen = requests_since(&mut cmd_rx2);
        let _reopen_meta = req_id_for(
            &reopen,
            |req| matches!(req, ApiRequest::Playlist { uuid } if uuid == "p1"),
        );
        let reopen_tracks = req_id_for(
            &reopen,
            |req| matches!(req, ApiRequest::PlaylistTracks { uuid, .. } if uuid == "p1"),
        );
        respond_ok(
            &mut app2,
            reopen_tracks,
            playlist_page(vec![item_track(1, "i1"), item_track(2, "i2")], 2, None),
        );
        respond_err(
            &mut app2,
            move_id,
            ApiError::Transport("timeout".to_owned()),
        );
        assert!(app2.playlist_tracks_is_stale("p1"));
        let reqs = requests_since(&mut cmd_rx2);
        let refresh = req_id_for(
            &reqs,
            |req| matches!(req, ApiRequest::PlaylistTracks { uuid, next: None } if uuid == "p1"),
        );
        let (p_reload, o_reload) = playlist_membership_requests(&reqs);
        let _ = (
            p_reload.expect("unknown move reloads playlists"),
            o_reload.expect("unknown move reloads owned ids"),
        );
        respond_ok(
            &mut app2,
            refresh,
            playlist_page(vec![item_track(2, "i2"), item_track(1, "i1")], 2, None),
        );
        assert_eq!(
            app2.playlist_detail
                .tracks
                .iter()
                .map(|t| t.playlist_item_id.as_deref().unwrap_or(""))
                .collect::<Vec<_>>(),
            vec!["i2", "i1"]
        );
        assert!(!app2.playlist_tracks_is_stale("p1"));
    }

    #[test]
    fn worker_disconnect_marks_pending_delete_uncertain_and_reload_reconciles() {
        // Case 1: later authoritative reload lacks the UUID → confirmed
        // deletion cleans detail/navigation.
        let dir = tempfile::tempdir().unwrap();
        let TestEnv {
            mut app,
            mut api_cmds,
            api_tx,
            ..
        } = test_playback_env(&dir, signed_in_config());
        let strings = i18n::strings(app.lang);
        fill_playlists_library(
            &mut app,
            vec![playlist_meta("p1", "One"), playlist_meta("p2", "Two")],
            &["p1", "p2"],
        );
        app.open_playlist("p1".to_owned(), PlaylistKind::Yours, "One".to_owned());
        let open = requests_since(&mut api_cmds);
        let meta = req_id_for(&open, |req| matches!(req, ApiRequest::Playlist { .. }));
        let tracks = req_id_for(&open, |req| {
            matches!(req, ApiRequest::PlaylistTracks { .. })
        });
        respond_ok(
            &mut app,
            meta,
            ApiPayload::Playlist(playlist_meta("p1", "One")),
        );
        respond_ok(
            &mut app,
            tracks,
            playlist_page(vec![item_track(1, "i1"), item_track(2, "i2")], 2, None),
        );
        app.delete_playlist("p1".to_owned());
        let reqs = requests_since(&mut api_cmds);
        let _delete_id = req_id_for(
            &reqs,
            |req| matches!(req, ApiRequest::DeletePlaylist { uuid } if uuid == "p1"),
        );

        drop(api_tx);
        app.drain_api_events();
        assert!(
            app.playlist_delete_unconfirmed.contains("p1"),
            "pending delete must become uncertain on worker disconnect"
        );
        assert!(
            app.playlist_tracks_is_stale("p1"),
            "uncertain delete blocks stale detail playback/queue actions"
        );
        assert!(
            app.playlist_detail.error.is_some(),
            "detail surfaces a retryable uncertainty"
        );
        assert_eq!(
            app.toasts.items.last().map(|t| t.text.as_str()),
            Some(strings.playlist_unconfirmed)
        );
        assert!(app.pending.is_empty());

        app.retry_library_tab(LibraryTab::Playlists);
        let reqs = requests_since(&mut api_cmds);
        let (meta2, owned2) = playlist_membership_requests(&reqs);
        let meta2 = meta2.expect("retry reload requests playlists");
        let owned2 = owned2.expect("retry reload requests owned ids");
        respond_ok(
            &mut app,
            meta2,
            ApiPayload::Playlists(vec![playlist_meta("p2", "Two")]),
        );
        respond_ok(
            &mut app,
            owned2,
            ApiPayload::OwnedPlaylistIds(HashSet::from(["p2".to_owned()])),
        );
        assert!(app.playlist_delete_unconfirmed.is_empty());
        assert_eq!(app.view, View::Playlists);
        assert_playlist_detail_cleared(&app.playlist_detail);
        assert_eq!(
            app.library
                .playlists
                .iter()
                .map(|p| p.uuid.as_str())
                .collect::<Vec<_>>(),
            vec!["p2"]
        );
        assert_eq!(
            app.toasts.items.last().map(|t| t.text.as_str()),
            Some(strings.playlist_deleted)
        );

        // Case 2: later authoritative reload still contains the UUID → the
        // uncertainty resolves while detail/library/playback remain usable.
        let dir2 = tempfile::tempdir().unwrap();
        let TestEnv {
            mut app,
            mut api_cmds,
            api_tx,
            ..
        } = test_playback_env(&dir2, signed_in_config());
        fill_playlists_library(
            &mut app,
            vec![playlist_meta("p1", "One"), playlist_meta("p2", "Two")],
            &["p1", "p2"],
        );
        app.open_playlist("p1".to_owned(), PlaylistKind::Yours, "One".to_owned());
        let open = requests_since(&mut api_cmds);
        let meta = req_id_for(&open, |req| matches!(req, ApiRequest::Playlist { .. }));
        let tracks = req_id_for(&open, |req| {
            matches!(req, ApiRequest::PlaylistTracks { .. })
        });
        respond_ok(
            &mut app,
            meta,
            ApiPayload::Playlist(playlist_meta("p1", "One")),
        );
        respond_ok(
            &mut app,
            tracks,
            playlist_page(vec![item_track(1, "i1")], 1, None),
        );
        app.delete_playlist("p1".to_owned());
        let reqs = requests_since(&mut api_cmds);
        let _delete_id = req_id_for(
            &reqs,
            |req| matches!(req, ApiRequest::DeletePlaylist { uuid } if uuid == "p1"),
        );
        drop(api_tx);
        app.drain_api_events();
        assert!(app.playlist_delete_unconfirmed.contains("p1"));
        assert!(app.playlist_detail.error.is_some());
        app.retry_library_tab(LibraryTab::Playlists);
        let reqs = requests_since(&mut api_cmds);
        let (meta2, owned2) = playlist_membership_requests(&reqs);
        let meta2 = meta2.expect("retry reload requests playlists");
        let owned2 = owned2.expect("retry reload requests owned ids");
        respond_ok(
            &mut app,
            meta2,
            ApiPayload::Playlists(vec![playlist_meta("p1", "One"), playlist_meta("p2", "Two")]),
        );
        respond_ok(
            &mut app,
            owned2,
            ApiPayload::OwnedPlaylistIds(HashSet::from(["p1".to_owned(), "p2".to_owned()])),
        );
        assert!(app.playlist_delete_unconfirmed.is_empty());
        assert!(matches!(&app.view, View::Playlist { uuid, .. } if uuid == "p1"));
        assert!(app.library.playlists.iter().any(|p| p.uuid == "p1"));
        assert!(
            app.playlist_detail.error.is_none(),
            "confirmed still-existing playlist clears the uncertainty error"
        );
        assert!(
            !app.playlist_tracks_is_stale("p1"),
            "confirmed still-existing playlist is usable again"
        );
    }

    // ---------------------------------------------------------------------
    // Task 17: right panel queue actions + synced lyrics
    // ---------------------------------------------------------------------

    #[test]
    fn request_lyrics_for_current_sends_once_and_skips_duplicates() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_playback_env(&dir, signed_in_config());

        // No current track: state stays Empty and no request is sent.
        assert!(matches!(env.app.lyrics, LyricsState::Empty));
        env.app.request_lyrics_for_current();
        assert!(matches!(env.app.lyrics, LyricsState::Empty));
        assert!(drain_api_requests(&mut env.api_cmds).is_empty());

        let tracks = [sample_track(1, 180), sample_track(2, 190)];
        env.app.play_now(&tracks, 0, false);
        let requests = drain_api_requests(&mut env.api_cmds);
        let lyrics_requests: Vec<&ApiRequest> = requests
            .iter()
            .map(|(_, req)| req)
            .filter(|req| matches!(req, ApiRequest::Lyrics { .. }))
            .collect();
        assert_eq!(lyrics_requests.len(), 1, "{requests:?}");
        assert!(matches!(
            lyrics_requests[0],
            ApiRequest::Lyrics { track_id: 1 }
        ));
        let lyrics_id = lyrics_request_id(&requests, 1).expect("lyrics request id");
        assert!(matches!(
            env.app.lyrics,
            LyricsState::Loading { track_id: 1 }
        ));
        assert_eq!(env.app.lyrics_request, Some((lyrics_id, 1)));
        assert!(matches!(
            env.app.pending.get(&lyrics_id),
            Some(PendingKind::Lyrics { track_id: 1 })
        ));

        // Calling again while Loading for the same track is a no-op.
        env.app.request_lyrics_for_current();
        assert!(drain_api_requests(&mut env.api_cmds).is_empty());
        assert_eq!(env.app.lyrics_request, Some((lyrics_id, 1)));

        // Loaded for the same track also suppresses duplicate requests.
        respond_lyrics(
            &mut env.app,
            lyrics_id,
            Some("Plain words"),
            Some("[00:01.00]Synced"),
        );
        match &env.app.lyrics {
            LyricsState::Loaded { track_id, lyrics } => {
                assert_eq!(*track_id, 1);
                assert_eq!(lyrics.synced.len(), 1);
                assert_eq!(lyrics.plain.as_deref(), Some("Plain words"));
            }
            other => panic!("expected Loaded, got {other:?}"),
        }
        assert!(env.app.lyrics_request.is_none());
        env.app.request_lyrics_for_current();
        assert!(drain_api_requests(&mut env.api_cmds).is_empty());
    }

    #[test]
    fn lyrics_responses_map_loaded_not_found_error_and_unexpected_payloads() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_playback_env(&dir, signed_in_config());
        let strings = i18n::strings(env.app.lang);
        let tracks = [
            sample_track(1, 180),
            sample_track(2, 190),
            sample_track(3, 200),
        ];
        env.app.play_now(&tracks, 0, false);
        let requests = drain_api_requests(&mut env.api_cmds);
        let lyrics_id = lyrics_request_id(&requests, 1).expect("lyrics request for track 1");

        // Both fields empty -> NotFound, and the panel shows no toast.
        respond_lyrics(&mut env.app, lyrics_id, None, None);
        assert!(matches!(
            env.app.lyrics,
            LyricsState::NotFound { track_id: 1 }
        ));
        assert!(env.app.toasts.items.is_empty());
        assert!(env.app.lyrics_request.is_none());
        env.app.request_lyrics_for_current();
        assert!(
            drain_api_requests(&mut env.api_cmds).is_empty(),
            "NotFound for the same track is not re-requested"
        );

        // Request error -> localized Error message, no toast, no stuck request.
        env.app.queue_jump(1);
        let requests = drain_api_requests(&mut env.api_cmds);
        let lyrics_id = lyrics_request_id(&requests, 2).expect("lyrics request for track 2");
        assert!(matches!(
            env.app.lyrics,
            LyricsState::Loading { track_id: 2 }
        ));
        env.app.handle_api_event(ApiEvent::Response {
            id: lyrics_id,
            session_generation: 1,
            result: Err(ApiError::Api {
                status: 500,
                message: "boom".to_owned(),
            }),
        });
        match &env.app.lyrics {
            LyricsState::Error { track_id, message } => {
                assert_eq!(*track_id, 2);
                assert_eq!(message, strings.lyrics_error);
            }
            other => panic!("expected Error, got {other:?}"),
        }
        assert!(env.app.toasts.items.is_empty());
        assert!(env.app.lyrics_request.is_none());
        // Error for the same track also suppresses duplicates.
        env.app.request_lyrics_for_current();
        assert!(drain_api_requests(&mut env.api_cmds).is_empty());

        // Unexpected payload variant -> localized Error.
        env.app.queue_jump(2);
        let requests = drain_api_requests(&mut env.api_cmds);
        let lyrics_id = lyrics_request_id(&requests, 3).expect("lyrics request for track 3");
        env.app.handle_api_event(ApiEvent::Response {
            id: lyrics_id,
            session_generation: 1,
            result: Ok(ApiPayload::Tracks(Vec::new())),
        });
        match &env.app.lyrics {
            LyricsState::Error { track_id, message } => {
                assert_eq!(*track_id, 3);
                assert_eq!(message, strings.lyrics_error);
            }
            other => panic!("expected Error, got {other:?}"),
        }
        assert!(env.app.toasts.items.is_empty());

        // Whitespace/metadata-only payload -> NotFound.
        env.app.queue_jump(0);
        let requests = drain_api_requests(&mut env.api_cmds);
        let lyrics_id = lyrics_request_id(&requests, 1).expect("fresh lyrics request for track 1");
        respond_lyrics(&mut env.app, lyrics_id, Some("  \n "), Some("[ti:Title]\n"));
        assert!(matches!(
            env.app.lyrics,
            LyricsState::NotFound { track_id: 1 }
        ));
    }

    #[test]
    fn stale_lyrics_responses_old_tracks_and_generations_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_playback_env(&dir, signed_in_config());
        let tracks = [sample_track(1, 180), sample_track(2, 190)];
        env.app.play_now(&tracks, 0, false);
        let requests = drain_api_requests(&mut env.api_cmds);
        let stale_id = lyrics_request_id(&requests, 1).expect("lyrics request for track 1");

        // Advance while track 1 lyrics are still Loading: new request for 2.
        env.app.next_manual();
        let requests = drain_api_requests(&mut env.api_cmds);
        let current_id = lyrics_request_id(&requests, 2).expect("lyrics request for track 2");
        assert!(matches!(
            env.app.lyrics,
            LyricsState::Loading { track_id: 2 }
        ));
        assert_eq!(env.app.lyrics_request, Some((current_id, 2)));

        // Delayed response for track 1 must not overwrite track 2's Loading.
        respond_lyrics(
            &mut env.app,
            stale_id,
            Some("Stale plain"),
            Some("[00:01.00]Stale synced"),
        );
        assert!(matches!(
            env.app.lyrics,
            LyricsState::Loading { track_id: 2 }
        ));
        assert_eq!(env.app.lyrics_request, Some((current_id, 2)));

        // Unknown request id is ignored as well.
        env.app.handle_api_event(ApiEvent::Response {
            id: 9_999,
            session_generation: 1,
            result: Ok(ApiPayload::Lyrics(crate::api::LyricsResponse {
                lyrics: Some("Ghost".to_owned()),
                subtitles: None,
            })),
        });
        assert!(matches!(
            env.app.lyrics,
            LyricsState::Loading { track_id: 2 }
        ));

        // Response tagged with another session generation is dropped without
        // applying its payload; Loading settles instead of hanging.
        env.app.handle_api_event(ApiEvent::Response {
            id: current_id,
            session_generation: 2,
            result: Ok(ApiPayload::Lyrics(crate::api::LyricsResponse {
                lyrics: Some("Wrong generation".to_owned()),
                subtitles: None,
            })),
        });
        assert!(
            !matches!(env.app.lyrics, LyricsState::Loaded { .. }),
            "stale generation payload must never be applied: {:?}",
            env.app.lyrics
        );
        assert!(env.app.lyrics_request.is_none());

        // A fresh request for the same track can still succeed afterwards.
        env.app.queue_jump(0);
        let requests = drain_api_requests(&mut env.api_cmds);
        let lyrics_id = lyrics_request_id(&requests, 1).expect("fresh lyrics for track 1");
        respond_lyrics(&mut env.app, lyrics_id, None, Some("[00:02.00]Track one"));
        assert!(matches!(
            env.app.lyrics,
            LyricsState::Loaded { track_id: 1, .. }
        ));

        // Session end clears the state; a late old response cannot revive it.
        env.app.sign_out();
        assert!(matches!(env.app.lyrics, LyricsState::Empty));
        assert!(env.app.lyrics_request.is_none());
        assert!(
            !env.app
                .pending
                .values()
                .any(|kind| matches!(kind, PendingKind::Lyrics { .. }))
        );
        respond_lyrics(&mut env.app, lyrics_id, Some("After sign-out"), None);
        assert!(matches!(env.app.lyrics, LyricsState::Empty));
    }

    #[test]
    fn lyrics_dispatch_failure_sets_error_without_toast_or_stuck_loading() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, cmd_rx) = test_app_with_config(&dir, signed_in_config());
        drop(cmd_rx);
        app.play_now(&[sample_track(1, 180)], 0, false);
        match &app.lyrics {
            LyricsState::Error { track_id, message } => {
                assert_eq!(*track_id, 1);
                assert_eq!(message, i18n::strings(app.lang).lyrics_error);
            }
            other => panic!("expected Error after dispatch failure, got {other:?}"),
        }
        assert!(app.lyrics_request.is_none());
        assert!(app.toasts.items.is_empty(), "lyrics errors are inline only");
    }

    #[test]
    fn playback_transitions_request_lyrics_on_start_gapless_adoption_and_advance() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_playback_env(&dir, signed_in_config());
        let tracks = [
            sample_track(1, 180),
            sample_track(2, 190),
            sample_track(3, 200),
        ];
        env.app.play_now(&tracks, 0, false);
        let requests = drain_api_requests(&mut env.api_cmds);
        assert_eq!(
            requests
                .iter()
                .filter(|(_, req)| matches!(req, ApiRequest::Lyrics { .. }))
                .count(),
            1,
            "start requests lyrics exactly once: {requests:?}"
        );
        let resolve1 = req_id_for(&requests, |req| {
            matches!(req, ApiRequest::ResolveStream { track_id: 1, .. })
        });
        let lyrics1 = lyrics_request_id(&requests, 1).expect("lyrics request on start");
        assert!(matches!(
            env.app.lyrics,
            LyricsState::Loading { track_id: 1 }
        ));
        respond_lyrics(&mut env.app, lyrics1, None, Some("[00:01.00]One"));

        respond_stream(&mut env, resolve1, sample_stream(StreamCodec::Flac));
        let _ = drain_player_cmds(&mut env.player_cmds);
        env.app.handle_player_event(PlayerEvent::Started {
            token: env.app.playback.attempt,
        });
        // Started refreshes the prefetch for track 2 (no extra lyrics request
        // for the unchanged current track 1).
        let requests = drain_api_requests(&mut env.api_cmds);
        assert!(
            lyrics_request_id(&requests, 1).is_none(),
            "Started must not re-request lyrics for the same track: {requests:?}"
        );
        let prefetch2 = req_id_for(&requests, |req| {
            matches!(req, ApiRequest::ResolveStream { track_id: 2, .. })
        });
        respond_stream(&mut env, prefetch2, sample_stream(StreamCodec::Aac));
        let _ = drain_player_cmds(&mut env.player_cmds);

        // Gapless adoption (TrackEnded with prefetched track 2) requests lyrics
        // for the adopted current track.
        env.app.handle_player_event(PlayerEvent::TrackEnded);
        assert_eq!(env.app.queue.current().map(|t| t.id), Some(2));
        assert_eq!(env.app.playback.track.as_ref().map(|t| t.id), Some(2));
        let requests = drain_api_requests(&mut env.api_cmds);
        let lyrics2 = lyrics_request_id(&requests, 2).expect("lyrics for adopted track 2");
        assert!(matches!(
            env.app.lyrics,
            LyricsState::Loading { track_id: 2 }
        ));
        respond_lyrics(&mut env.app, lyrics2, None, Some("[00:01.00]Two"));
        assert!(matches!(
            env.app.lyrics,
            LyricsState::Loaded { track_id: 2, .. }
        ));
        // Confirm the adopted track so its natural EOF is accepted.
        env.app.handle_player_event(PlayerEvent::Started {
            token: env.app.playback.attempt,
        });

        // Explicit advance without usable prefetch (start_track_natural)
        // requests lyrics for track 3.
        env.app.handle_player_event(PlayerEvent::TrackEnded);
        assert_eq!(env.app.queue.current().map(|t| t.id), Some(3));
        let requests = drain_api_requests(&mut env.api_cmds);
        assert!(
            requests
                .iter()
                .any(|(_, req)| matches!(req, ApiRequest::ResolveStream { track_id: 3, .. })),
            "{requests:?}"
        );
        let lyrics3 = lyrics_request_id(&requests, 3).expect("lyrics for explicit advance");
        assert!(matches!(
            env.app.lyrics,
            LyricsState::Loading { track_id: 3 }
        ));
        respond_lyrics(&mut env.app, lyrics3, Some("Plain three"), None);
        match &env.app.lyrics {
            LyricsState::Loaded { track_id, lyrics } => {
                assert_eq!(*track_id, 3);
                assert_eq!(lyrics.plain.as_deref(), Some("Plain three"));
            }
            other => panic!("expected Loaded 3, got {other:?}"),
        }
    }

    #[test]
    fn restored_session_requests_lyrics_for_restored_track() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(
            dir.path().join("roaming").join(config::APP_DIR),
            dir.path().join("local").join(config::APP_DIR),
        );
        let mut queue = Queue::new(false, RepeatMode::Off);
        let queue_tracks: Vec<QueueTrack> = [sample_track(7, 200)]
            .iter()
            .map(QueueTrack::from)
            .collect();
        queue.play_now(&queue_tracks, 0);
        config::save_config(&paths, &signed_in_config()).unwrap();
        session::save_session(
            &paths,
            &SessionFile {
                queue: queue.snapshot(),
                position_secs: 15.0,
                owner_user_id: Some(1),
            },
        )
        .unwrap();

        let mut env = test_playback_env(&dir, signed_in_config());
        assert_eq!(env.app.queue.current().map(|t| t.id), Some(7));
        assert!(matches!(
            env.app.lyrics,
            LyricsState::Loading { track_id: 7 }
        ));
        let requests = drain_api_requests(&mut env.api_cmds);
        let lyrics_id = lyrics_request_id(&requests, 7).expect("restore requests lyrics");
        respond_lyrics(&mut env.app, lyrics_id, None, Some("[00:01.00]Restored"));
        assert!(matches!(
            env.app.lyrics,
            LyricsState::Loaded { track_id: 7, .. }
        ));
        // Resuming the restored track does not duplicate the lyrics request.
        env.app.toggle_play_pause();
        let requests = drain_api_requests(&mut env.api_cmds);
        assert!(lyrics_request_id(&requests, 7).is_none(), "{requests:?}");
    }

    #[test]
    fn track_end_clear_and_session_end_reset_lyrics_state() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_playback_env(&dir, signed_in_config());
        let tracks = [sample_track(1, 180)];
        let _ = start_playing(&mut env, &tracks, 0);
        let requests = drain_api_requests(&mut env.api_cmds);
        let lyrics_id = lyrics_request_id(&requests, 1).expect("lyrics request");
        respond_lyrics(&mut env.app, lyrics_id, None, Some("[00:01.00]One"));
        assert!(matches!(
            env.app.lyrics,
            LyricsState::Loaded { track_id: 1, .. }
        ));

        // Natural EOF at the end of the queue stops and clears lyrics.
        env.app.handle_player_event(PlayerEvent::TrackEnded);
        assert_eq!(env.app.playback.status, PlaybackStatus::Stopped);
        assert!(matches!(env.app.lyrics, LyricsState::Empty));
        assert!(env.app.lyrics_request.is_none());

        // Session expiry clears lyrics and ignores late responses.
        let dir2 = tempfile::tempdir().unwrap();
        let mut env2 = test_playback_env(&dir2, signed_in_config());
        env2.app.play_now(&[sample_track(2, 190)], 0, false);
        let requests = drain_api_requests(&mut env2.api_cmds);
        let lyrics_id = lyrics_request_id(&requests, 2).expect("lyrics request 2");
        respond_lyrics(&mut env2.app, lyrics_id, None, Some("[00:01.00]Two"));
        assert!(matches!(
            env2.app.lyrics,
            LyricsState::Loaded { track_id: 2, .. }
        ));
        env2.app.handle_api_event(ApiEvent::SessionExpired {
            session_generation: 1,
            detail: "invalid_grant".to_owned(),
        });
        assert!(matches!(env2.app.lyrics, LyricsState::Empty));
        assert!(env2.app.lyrics_request.is_none());
        assert!(
            !env2
                .app
                .pending
                .values()
                .any(|kind| matches!(kind, PendingKind::Lyrics { .. }))
        );
        respond_lyrics(&mut env2.app, lyrics_id, Some("Late"), None);
        assert!(matches!(env2.app.lyrics, LyricsState::Empty));

        // Worker disconnect settles a pending lyrics load into Error.
        let dir3 = tempfile::tempdir().unwrap();
        let mut env3 = test_playback_env(&dir3, signed_in_config());
        env3.app.play_now(&[sample_track(3, 200)], 0, false);
        assert!(matches!(
            env3.app.lyrics,
            LyricsState::Loading { track_id: 3 }
        ));
        drop(env3.api_tx);
        env3.app.drain_api_events();
        assert!(matches!(
            env3.app.lyrics,
            LyricsState::Error { track_id: 3, .. }
        ));
        assert!(env3.app.lyrics_request.is_none());
        assert!(
            !env3
                .app
                .pending
                .values()
                .any(|kind| matches!(kind, PendingKind::Lyrics { .. }))
        );
    }

    fn queue_order_ids(app: &App) -> Vec<u64> {
        app.queue
            .playback_order()
            .iter()
            .map(|track| track.id)
            .collect()
    }

    #[test]
    fn queue_move_up_and_down_bounds_order_prefetch_and_session_dirty() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_playback_env(&dir, signed_in_config());
        let tracks = [
            sample_track(1, 180),
            sample_track(2, 190),
            sample_track(3, 200),
            sample_track(4, 210),
        ];
        env.app.play_now(&tracks, 0, false);
        let requests = drain_api_requests(&mut env.api_cmds);
        let resolve1 = req_id_for(&requests, |req| {
            matches!(req, ApiRequest::ResolveStream { track_id: 1, .. })
        });
        respond_stream(&mut env, resolve1, sample_stream(StreamCodec::Flac));
        let _ = drain_player_cmds(&mut env.player_cmds);
        env.app.handle_player_event(PlayerEvent::Started {
            token: env.app.playback.attempt,
        });
        let requests = drain_api_requests(&mut env.api_cmds);
        let prefetch2 = req_id_for(&requests, |req| {
            matches!(req, ApiRequest::ResolveStream { track_id: 2, .. })
        });
        respond_stream(&mut env, prefetch2, sample_stream(StreamCodec::Aac));
        let _ = drain_player_cmds(&mut env.player_cmds);
        assert_eq!(
            env.app.playback.prefetched.as_ref().map(|(id, _)| *id),
            Some(2)
        );
        let _ = drain_api_requests(&mut env.api_cmds);
        let _ = drain_player_cmds(&mut env.player_cmds);
        assert_eq!(queue_order_ids(&env.app), vec![1, 2, 3, 4]);

        // Out-of-range and boundary moves are no-ops.
        env.app.session_dirty = false;
        env.app.queue_move_up(0);
        env.app.queue_move_up(99);
        env.app.queue_move_down(3);
        env.app.queue_move_down(99);
        assert_eq!(queue_order_ids(&env.app), vec![1, 2, 3, 4]);
        assert!(!env.app.session_dirty);
        assert!(drain_api_requests(&mut env.api_cmds).is_empty());
        assert!(drain_player_cmds(&mut env.player_cmds).is_empty());

        // Moving track 2 down makes track 3 the next: prefetch is replaced.
        env.app.queue_move_down(1);
        assert_eq!(queue_order_ids(&env.app), vec![1, 3, 2, 4]);
        assert_eq!(env.app.queue.current().map(|t| t.id), Some(1));
        assert!(env.app.session_dirty);
        assert!(env.app.playback.prefetched.is_none());
        let requests = drain_api_requests(&mut env.api_cmds);
        let prefetch3 = req_id_for(&requests, |req| {
            matches!(req, ApiRequest::ResolveStream { track_id: 3, .. })
        });
        assert_eq!(env.app.playback.prefetch_request, Some((prefetch3, 3)));
        let cmds = drain_player_cmds(&mut env.player_cmds);
        assert!(
            cmds.iter().any(|cmd| matches!(cmd, PlayerCmd::ClearNext)),
            "{cmds:?}"
        );

        // Moving it back up restores order and prefetches track 2 again.
        env.app.session_dirty = false;
        env.app.queue_move_up(2);
        assert_eq!(queue_order_ids(&env.app), vec![1, 2, 3, 4]);
        assert!(env.app.session_dirty);
        let requests = drain_api_requests(&mut env.api_cmds);
        let prefetch2b = req_id_for(&requests, |req| {
            matches!(req, ApiRequest::ResolveStream { track_id: 2, .. })
        });
        assert_eq!(env.app.playback.prefetch_request, Some((prefetch2b, 2)));
        // Late response for the superseded prefetch target is discarded.
        respond_stream(&mut env, prefetch3, sample_stream(StreamCodec::Flac));
        assert_eq!(env.app.playback.prefetch_request, Some((prefetch2b, 2)));
        let _ = drain_player_cmds(&mut env.player_cmds);

        // Moving the current entry keeps the cursor attached to it.
        env.app.queue_move_down(0);
        assert_eq!(queue_order_ids(&env.app), vec![2, 1, 3, 4]);
        assert_eq!(env.app.queue.current().map(|t| t.id), Some(1));
        assert_eq!(env.app.queue.current_order_index(), Some(1));
    }

    #[test]
    fn queue_remove_handles_upcoming_current_advanced_current_stopped_and_out_of_range() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_playback_env(&dir, signed_in_config());
        let tracks = [
            sample_track(1, 180),
            sample_track(2, 190),
            sample_track(3, 200),
        ];
        env.app.play_now(&tracks, 0, false);
        let requests = drain_api_requests(&mut env.api_cmds);
        let resolve1 = req_id_for(&requests, |req| {
            matches!(req, ApiRequest::ResolveStream { track_id: 1, .. })
        });
        let lyrics1 = lyrics_request_id(&requests, 1).expect("lyrics request for track 1");
        respond_stream(&mut env, resolve1, sample_stream(StreamCodec::Flac));
        let _ = drain_player_cmds(&mut env.player_cmds);
        env.app.handle_player_event(PlayerEvent::Started {
            token: env.app.playback.attempt,
        });
        let requests = drain_api_requests(&mut env.api_cmds);
        let prefetch2 = req_id_for(&requests, |req| {
            matches!(req, ApiRequest::ResolveStream { track_id: 2, .. })
        });
        respond_stream(&mut env, prefetch2, sample_stream(StreamCodec::Aac));
        let _ = drain_player_cmds(&mut env.player_cmds);
        let _ = drain_api_requests(&mut env.api_cmds);
        let _ = drain_player_cmds(&mut env.player_cmds);
        assert_eq!(
            env.app.playback.prefetched.as_ref().map(|(id, _)| *id),
            Some(2)
        );
        assert_eq!(env.app.playback.status, PlaybackStatus::Playing);

        // Out-of-range removal is a no-op.
        env.app.session_dirty = false;
        env.app.queue_remove(99);
        assert_eq!(queue_order_ids(&env.app), vec![1, 2, 3]);
        assert!(!env.app.session_dirty);
        assert!(drain_api_requests(&mut env.api_cmds).is_empty());
        assert!(drain_player_cmds(&mut env.player_cmds).is_empty());

        // Removing an upcoming entry refreshes the prefetch and dirties session.
        env.app.queue_remove(1);
        assert_eq!(queue_order_ids(&env.app), vec![1, 3]);
        assert_eq!(env.app.queue.current().map(|t| t.id), Some(1));
        assert_eq!(env.app.playback.track.as_ref().map(|t| t.id), Some(1));
        assert_eq!(env.app.playback.status, PlaybackStatus::Playing);
        assert!(env.app.session_dirty);
        assert!(env.app.playback.prefetched.is_none());
        let requests = drain_api_requests(&mut env.api_cmds);
        let prefetch3 = req_id_for(&requests, |req| {
            matches!(req, ApiRequest::ResolveStream { track_id: 3, .. })
        });
        assert_eq!(env.app.playback.prefetch_request, Some((prefetch3, 3)));
        let cmds = drain_player_cmds(&mut env.player_cmds);
        assert!(
            cmds.iter().any(|cmd| matches!(cmd, PlayerCmd::ClearNext)),
            "{cmds:?}"
        );

        // Removing the current entry advances to the next one and starts it.
        let attempt_before = env.app.playback.attempt;
        env.app.session_dirty = false;
        env.app.queue_remove(0);
        assert_eq!(env.app.queue.current().map(|t| t.id), Some(3));
        assert_eq!(queue_order_ids(&env.app), vec![3]);
        assert_eq!(env.app.playback.track.as_ref().map(|t| t.id), Some(3));
        assert_eq!(env.app.playback.status, PlaybackStatus::Loading);
        assert_eq!(env.app.playback.attempt, attempt_before.wrapping_add(1));
        assert!(env.app.playback.prefetched.is_none());
        assert!(env.app.playback.prefetch_request.is_none());
        assert!(env.app.session_dirty);
        let cmds = drain_player_cmds(&mut env.player_cmds);
        assert!(
            cmds.iter().any(|cmd| matches!(cmd, PlayerCmd::Stop))
                && cmds.iter().any(|cmd| matches!(cmd, PlayerCmd::ClearNext)),
            "manual replacement must retire the previous lifecycle: {cmds:?}"
        );
        let requests = drain_api_requests(&mut env.api_cmds);
        assert!(
            requests
                .iter()
                .any(|(_, req)| matches!(req, ApiRequest::ResolveStream { track_id: 3, .. }))
        );
        let lyrics3 = lyrics_request_id(&requests, 3).expect("lyrics for new current");
        assert!(matches!(
            env.app.lyrics,
            LyricsState::Loading { track_id: 3 }
        ));
        assert_eq!(env.app.lyrics_request, Some((lyrics3, 3)));
        // Late response for the removed track's lyrics is ignored.
        respond_lyrics(&mut env.app, lyrics1, Some("Stale"), None);
        assert!(matches!(
            env.app.lyrics,
            LyricsState::Loading { track_id: 3 }
        ));

        // Removing the last remaining current stops playback and clears lyrics.
        env.app.session_dirty = false;
        env.app.queue_remove(0);
        assert_eq!(env.app.queue.current(), None);
        assert!(env.app.queue.is_empty());
        assert_eq!(env.app.playback.status, PlaybackStatus::Stopped);
        assert_eq!(env.app.playback.track, None);
        assert_eq!(env.app.playback.quality, None);
        assert_eq!(env.app.playback.duration, 0.0);
        assert!(env.app.playback.current_source.is_none());
        assert!(matches!(env.app.lyrics, LyricsState::Empty));
        assert!(env.app.lyrics_request.is_none());
        assert!(env.app.session_dirty);
        let cmds = drain_player_cmds(&mut env.player_cmds);
        assert!(
            cmds.iter().any(|cmd| matches!(cmd, PlayerCmd::Stop))
                && cmds.iter().any(|cmd| matches!(cmd, PlayerCmd::ClearNext)),
            "{cmds:?}"
        );
        assert!(drain_api_requests(&mut env.api_cmds).is_empty());
    }

    #[test]
    fn queue_jump_starts_target_and_out_of_range_is_noop() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_playback_env(&dir, signed_in_config());
        let tracks = [
            sample_track(1, 180),
            sample_track(2, 190),
            sample_track(3, 200),
        ];
        let _ = start_playing(&mut env, &tracks, 0);
        let requests = drain_api_requests(&mut env.api_cmds);
        let lyrics1 = lyrics_request_id(&requests, 1).expect("lyrics request");
        respond_lyrics(&mut env.app, lyrics1, None, Some("[00:01.00]One"));
        let _ = drain_player_cmds(&mut env.player_cmds);
        let _ = drain_api_requests(&mut env.api_cmds);

        env.app.session_dirty = false;
        env.app.queue_jump(99);
        assert_eq!(env.app.queue.current().map(|t| t.id), Some(1));
        assert_eq!(env.app.playback.status, PlaybackStatus::Playing);
        assert!(!env.app.session_dirty);
        assert!(drain_api_requests(&mut env.api_cmds).is_empty());
        assert!(drain_player_cmds(&mut env.player_cmds).is_empty());

        let attempt_before = env.app.playback.attempt;
        env.app.queue_jump(2);
        assert_eq!(env.app.queue.current().map(|t| t.id), Some(3));
        assert_eq!(env.app.queue.current_order_index(), Some(2));
        assert_eq!(env.app.playback.track.as_ref().map(|t| t.id), Some(3));
        assert_eq!(env.app.playback.status, PlaybackStatus::Loading);
        assert_eq!(env.app.playback.attempt, attempt_before.wrapping_add(1));
        assert!(env.app.session_dirty);
        assert!(matches!(
            env.app.lyrics,
            LyricsState::Loading { track_id: 3 }
        ));
        let cmds = drain_player_cmds(&mut env.player_cmds);
        assert!(
            matches!(cmds.as_slice(), [PlayerCmd::Stop, PlayerCmd::ClearNext]),
            "{cmds:?}"
        );
        let requests = drain_api_requests(&mut env.api_cmds);
        assert!(
            requests
                .iter()
                .any(|(_, req)| matches!(req, ApiRequest::ResolveStream { track_id: 3, .. }))
        );
        let lyrics3 = lyrics_request_id(&requests, 3).expect("lyrics request for jump target");
        respond_lyrics(&mut env.app, lyrics3, Some("Plain three"), None);
        match &env.app.lyrics {
            LyricsState::Loaded { track_id, lyrics } => {
                assert_eq!(*track_id, 3);
                assert_eq!(lyrics.plain.as_deref(), Some("Plain three"));
            }
            other => panic!("expected Loaded 3, got {other:?}"),
        }
    }

    #[test]
    fn queue_clear_upcoming_clears_prefetch_and_keeps_current_playing() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_playback_env(&dir, signed_in_config());
        let tracks = [
            sample_track(1, 180),
            sample_track(2, 190),
            sample_track(3, 200),
        ];
        let _ = start_playing(&mut env, &tracks, 0);
        let requests = drain_api_requests(&mut env.api_cmds);
        let prefetch2 = req_id_for(&requests, |req| {
            matches!(req, ApiRequest::ResolveStream { track_id: 2, .. })
        });
        let lyrics1 = lyrics_request_id(&requests, 1).expect("lyrics request");
        respond_lyrics(&mut env.app, lyrics1, None, Some("[00:01.00]One"));
        respond_stream(&mut env, prefetch2, sample_stream(StreamCodec::Aac));
        let cmds = drain_player_cmds(&mut env.player_cmds);
        assert!(
            cmds.iter()
                .any(|cmd| matches!(cmd, PlayerCmd::SetNext { .. })),
            "{cmds:?}"
        );
        assert_eq!(
            env.app.playback.prefetched.as_ref().map(|(id, _)| *id),
            Some(2)
        );
        let _ = drain_player_cmds(&mut env.player_cmds);
        let _ = drain_api_requests(&mut env.api_cmds);

        env.app.session_dirty = false;
        env.app.queue_clear_upcoming();
        assert_eq!(env.app.queue.current().map(|t| t.id), Some(1));
        assert!(env.app.queue.upcoming().is_empty());
        assert_eq!(queue_order_ids(&env.app), vec![1]);
        assert_eq!(env.app.playback.status, PlaybackStatus::Playing);
        assert_eq!(env.app.playback.track.as_ref().map(|t| t.id), Some(1));
        assert!(matches!(
            env.app.lyrics,
            LyricsState::Loaded { track_id: 1, .. }
        ));
        assert!(env.app.session_dirty);
        assert!(env.app.playback.prefetched.is_none());
        assert!(env.app.playback.prefetch_request.is_none());
        assert_eq!(env.app.playback.prefetch_attempt, 0);
        let cmds = drain_player_cmds(&mut env.player_cmds);
        assert!(
            matches!(cmds.as_slice(), [PlayerCmd::ClearNext]),
            "{cmds:?}"
        );
        assert!(drain_api_requests(&mut env.api_cmds).is_empty());

        // Nothing upcoming anymore: a second call is a pure no-op.
        env.app.session_dirty = false;
        env.app.queue_clear_upcoming();
        assert!(!env.app.session_dirty);
        assert!(drain_player_cmds(&mut env.player_cmds).is_empty());
        assert!(drain_api_requests(&mut env.api_cmds).is_empty());
    }
}
