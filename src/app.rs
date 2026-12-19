//! Application state and eframe integration.

use std::collections::HashMap;
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};

use crate::api::{
    ApiError, ApiEvent, ApiHandle, ApiRequest, ClockFn, INITIAL_SESSION_GENERATION,
    LOGIN_CANCELLED_CODE, PlaylistKind, RequestId, TokenUpdate, spawn_api_worker, system_clock,
};
use crate::config::{self, Config, ConfigWriter, CredentialBinding, Paths, WriteOutcome};
use crate::i18n::{self, Language, LanguagePref};
use crate::ui;

/// Tabs of the Library view (consumed by the Library UI task).
#[allow(dead_code)] // Variants are wired by the Library UI task.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LibraryTab {
    Tracks,
    Albums,
    Artists,
    Playlists,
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
pub enum PendingKind {}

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
}

const FIRST_REQUEST_ID: RequestId = 1;
const DEFAULT_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);
const DEFAULT_SHUTDOWN_FLUSH_TIMEOUT: Duration = Duration::from_secs(3);
#[cfg(test)]
const TEST_SHUTDOWN_FLUSH_TIMEOUT: Duration = Duration::from_millis(250);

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

        let paths = Paths::detect();
        let config = config::load_config(&paths);
        let system_locale = sys_locale::get_locale();
        let lang = i18n::resolve_language(config.prefs.language, system_locale.as_deref());
        let has_stored_session = config.access_token.is_some() || config.refresh_token.is_some();
        let session_generation = has_stored_session.then_some(INITIAL_SESSION_GENERATION);
        let (session_active, session_reconnecting) = initial_session_state(&config, Utc::now());
        let persisted_binding = config.credential_binding();
        let (api, api_rx) = spawn_api_worker(config.clone(), cc.egui_ctx.clone());
        let config_writer = ConfigWriter::spawn(paths.clone());

        Self {
            paths,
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
        }
    }

    /// Test-only constructor so UI modules can render an `App` without an
    /// eframe `CreationContext` or a live worker thread.
    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new_for_tests(
        paths: Paths,
        config: Config,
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
        Self {
            paths,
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
        }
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
        if !self.session_reconnecting {
            return;
        }
        self.session_reconnecting = false;
        self.login_attempt = None;
        self.pending_login_save = None;
        self.login =
            LoginUiState::Failed(i18n::strings(self.lang).login_reconnect_failed.to_owned());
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
        self.api.request(id, req);
        id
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

    /// Hook where later tasks trigger the view-specific loads.
    fn on_view_entered(&mut self) {}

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
                let _ = self.pending.remove(&id);
                // Ignore connectivity changes from a discarded session.
                if self.session_generation != Some(session_generation) || !self.signed_in() {
                    return;
                }
                match &result {
                    Ok(_) => self.offline = false,
                    Err(ApiError::Transport(_)) => self.offline = true,
                    Err(_) => {}
                }
                // Payload dispatch by PendingKind is added by the view tasks.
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
        self.replace_view(View::Home);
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
        self.drain_api_events();
        self.poll_persistence();
        self.poll_login_persistence();
        let expiry_repaint = self.poll_session_expiry();
        if self.session_write.is_some() || self.pending_login_save.is_some() {
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(50));
        } else if let Some(remaining) = expiry_repaint {
            ui.ctx()
                .request_repaint_after(remaining.max(std::time::Duration::from_millis(1)));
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

    fn test_app_parts(
        dir: &tempfile::TempDir,
        config: Config,
    ) -> (
        App,
        tokio::sync::mpsc::UnboundedReceiver<WorkerCmd>,
        tokio::sync::mpsc::UnboundedSender<ApiEvent>,
    ) {
        let paths = Paths::at(
            dir.path().join("roaming").join(config::APP_DIR),
            dir.path().join("local").join(config::APP_DIR),
        );
        let (cmds, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (event_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let config_writer = ConfigWriter::spawn(paths.clone());
        let persisted_binding = config.credential_binding();
        let session_generation = (config.access_token.is_some() || config.refresh_token.is_some())
            .then_some(INITIAL_SESSION_GENERATION);
        let (session_active, session_reconnecting) = initial_session_state(&config, Utc::now());
        let app = App {
            paths,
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
        };
        (app, cmd_rx, event_tx)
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
        assert!(
            cmd_rx.try_recv().is_err(),
            "no device flow may start after background renewal"
        );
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
        assert!(
            cmd_rx.try_recv().is_err(),
            "follow-up save failure must not sign out the worker"
        );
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
        assert!(cmd_rx.try_recv().is_err());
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
}
