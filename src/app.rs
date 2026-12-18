//! Application state and eframe integration.

use std::collections::HashMap;
use std::sync::mpsc::{Receiver, TryRecvError};

use crate::api::{
    ApiError, ApiEvent, ApiHandle, ApiRequest, INITIAL_SESSION_GENERATION, LOGIN_CANCELLED_CODE,
    PlaylistKind, RequestId, TokenUpdate, spawn_api_worker,
};
use crate::config::{self, Config, ConfigWriter, Paths};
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

struct PendingLoginSave {
    attempt_id: u64,
    ack: Option<Receiver<Result<(), String>>>,
    saved: bool,
    worker_finished: bool,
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
    /// Login attempt id currently tracked by the UI (events for any other id
    /// are ignored).
    pub login_attempt: Option<u64>,
    next_login_attempt_id: u64,
    pending_login_save: Option<PendingLoginSave>,
    config_writer: ConfigWriter,
}

const FIRST_REQUEST_ID: RequestId = 1;

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        ui::theme::apply(&cc.egui_ctx);

        let paths = Paths::detect();
        let config = config::load_config(&paths);
        let system_locale = sys_locale::get_locale();
        let lang = i18n::resolve_language(config.prefs.language, system_locale.as_deref());
        let has_stored_session = config.access_token.is_some() || config.refresh_token.is_some();
        let session_generation = has_stored_session.then_some(INITIAL_SESSION_GENERATION);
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
            login_attempt: None,
            next_login_attempt_id: 1,
            pending_login_save: None,
            config_writer,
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
            login_attempt: None,
            next_login_attempt_id: 1,
            pending_login_save: None,
            config_writer,
        }
    }

    /// A usable session needs both a stored access token and a refresh token.
    pub fn signed_in(&self) -> bool {
        self.config.access_token.is_some() && self.config.refresh_token.is_some()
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

    /// Persists the current configuration synchronously, logging (never
    /// panicking) on error. Prefer the ordered background writer in the
    /// background flows below.
    #[allow(dead_code)] // Kept for explicit settings actions in later tasks.
    pub fn save_config(&mut self) {
        if let Err(err) = config::save_config(&self.paths, &self.config) {
            tracing::error!("no se pudo guardar la configuración: {err}");
        }
    }

    /// Waits for every configuration write queued so far to reach disk.
    pub fn flush_config(&mut self) {
        self.config_writer.flush();
    }

    /// Applies a language preference live and persists it through the ordered
    /// background writer.
    #[allow(dead_code)] // Wired to the settings view in a later task.
    pub fn set_language(&mut self, pref: LanguagePref) {
        self.config.prefs.language = pref;
        self.lang = i18n::resolve_language(pref, sys_locale::get_locale().as_deref());
        self.config_writer.save(self.config.clone());
    }

    /// Starts a new device-flow login attempt with a fresh attempt id.
    pub fn begin_login(&mut self) {
        let attempt_id = self.next_login_attempt_id.max(1);
        self.next_login_attempt_id = attempt_id.wrapping_add(1).max(1);
        self.login_attempt = Some(attempt_id);
        self.pending_login_save = None;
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
    /// the old session are ignored) and the clear is queued on the ordered
    /// config writer after any earlier snapshot.
    #[allow(dead_code)] // Wired to the settings view in a later task.
    pub fn sign_out(&mut self) {
        self.config.clear_auth();
        self.session_generation = None;
        self.login = LoginUiState::Idle;
        self.login_attempt = None;
        self.pending_login_save = None;
        self.pending.clear();
        self.offline = false;
        if let Err(err) = self.api.sign_out() {
            tracing::warn!("worker de API no disponible al cerrar sesión: {err}");
        }
        self.config_writer.save(self.config.clone());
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
                    self.merge_token_update(update);
                    self.session_generation = Some(session_generation);
                    self.offline = false;
                    // Persist before entering Home; the writer ack is polled
                    // off the frame-drain path.
                    let ack = self.config_writer.save_with_ack(self.config.clone());
                    self.pending_login_save = Some(PendingLoginSave {
                        attempt_id,
                        ack: Some(ack),
                        saved: false,
                        worker_finished: false,
                    });
                    self.login = LoginUiState::Saving;
                }
                None => {
                    if self.session_generation != Some(session_generation) {
                        return;
                    }
                    self.merge_token_update(update);
                    self.offline = false;
                    self.config_writer.save(self.config.clone());
                }
            },
            ApiEvent::Connectivity {
                session_generation,
                offline,
            } => {
                if self.session_generation == Some(session_generation) {
                    self.offline = offline;
                }
            }
            ApiEvent::SessionExpired {
                session_generation,
                detail,
            } => {
                if self.session_generation != Some(session_generation) {
                    return;
                }
                tracing::warn!(reason = %detail, "sesión expirada");
                let rejected_binding = self.config.credential_binding();
                self.config.clear_auth();
                self.session_generation = None;
                self.pending.clear();
                self.offline = false;
                self.config_writer
                    .clear_session_if_matches(rejected_binding);
                // Keep any active or cancelled login form untouched; an idle
                // form stays Idle and the Login view auto-starts on render.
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
        ui::login::show(ui, self);
    }

    fn merge_token_update(&mut self, update: TokenUpdate) {
        self.config.access_token = Some(update.access_token);
        if let Some(refresh_token) = update.refresh_token {
            self.config.refresh_token = Some(refresh_token);
        }
        self.config.expires_at = Some(update.expires_at);
        if let Some(session_id) = update.session_id {
            self.config.session_id = Some(session_id);
        }
        if let Some(user_id) = update.user_id {
            self.config.user_id = Some(user_id);
        }
        if let Some(country_code) = update.country_code {
            self.config.country_code = country_code;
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
            Ok(()) => {
                if let Some(pending) = self.pending_login_save.as_mut() {
                    pending.ack = None;
                    pending.saved = true;
                }
                self.try_finish_login_success();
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
        if pending.saved && pending.worker_finished {
            self.finish_login_success();
        }
    }

    fn finish_login_success(&mut self) {
        self.login = LoginUiState::Idle;
        self.login_attempt = None;
        self.pending_login_save = None;
        self.offline = false;
        self.replace_view(View::Home);
    }

    /// The newly authorized session could not be persisted: never enter Home,
    /// discard the worker client and clear the in-memory session so memory and
    /// disk agree, then show a retryable error.
    fn fail_login_persistence(&mut self, attempt_id: u64, err: String) {
        tracing::error!(reason = %err, "no se pudo persistir la sesión autorizada");
        if self.login_attempt == Some(attempt_id) {
            self.login_attempt = None;
        }
        self.pending_login_save = None;
        self.config.clear_auth();
        self.session_generation = None;
        self.pending.clear();
        if let Err(signout_err) = self.api.sign_out() {
            tracing::warn!(
                "worker de API no disponible al descartar la sesión no persistida: {signout_err}"
            );
        }
        self.login = LoginUiState::Failed(i18n::strings(self.lang).login_save_failed.to_owned());
    }
}

impl eframe::App for App {
    // eframe 0.38 replaced the old `App::update(ctx, frame)` hook with
    // `App::ui(ui, frame)`; the shell is painted into the root `ui`.
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        while let Ok(ev) = self.api_rx.try_recv() {
            self.handle_api_event(ev);
        }
        self.poll_login_persistence();
        if self.pending_login_save.is_some() {
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(50));
        }
        ui::show(ui, self);
    }
}

impl Drop for App {
    fn drop(&mut self) {
        // Ensure the last queued config change reaches disk before exiting.
        self.flush_config();
        self.api.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::ApiPayload;
    use crate::api::worker::WorkerCmd;
    use crate::config::Paths;
    use crate::i18n::LanguagePref;

    fn test_app(dir: &tempfile::TempDir) -> (App, tokio::sync::mpsc::UnboundedReceiver<WorkerCmd>) {
        let paths = Paths::at(
            dir.path().join("roaming").join(config::APP_DIR),
            dir.path().join("local").join(config::APP_DIR),
        );
        let (cmds, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (_event_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let config_writer = ConfigWriter::spawn(paths.clone());
        let app = App {
            paths,
            config: Config::default(),
            lang: Language::En,
            offline: false,
            view: View::Home,
            nav_stack: Vec::new(),
            api: ApiHandle { cmds },
            api_rx,
            next_request_id: FIRST_REQUEST_ID,
            pending: HashMap::new(),
            login: LoginUiState::Idle,
            session_generation: None,
            login_attempt: None,
            next_login_attempt_id: 1,
            pending_login_save: None,
            config_writer,
        };
        (app, cmd_rx)
    }

    fn test_app_with_config(
        dir: &tempfile::TempDir,
        config: Config,
    ) -> (App, tokio::sync::mpsc::UnboundedReceiver<WorkerCmd>) {
        let (mut app, rx) = test_app(dir);
        app.session_generation = (config.access_token.is_some() || config.refresh_token.is_some())
            .then_some(INITIAL_SESSION_GENERATION);
        app.config = config;
        (app, rx)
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
        app.flush_config();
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
        app.flush_config();
        let saved = config::load_config(&app.paths);
        assert_eq!(saved, app.config);
        assert_eq!(saved.prefs.volume, 55);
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

        app.flush_config();
        let saved = config::load_config(&app.paths);
        assert!(saved.access_token.is_none());
        assert!(saved.refresh_token.is_none());
        assert_eq!(saved.prefs.volume, 42);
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
        app.flush_config();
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

        app.flush_config();
        let disk = config::load_config(&app.paths);
        assert_eq!(
            disk, newer,
            "the newer on-disk login from another instance must be preserved"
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
        assert_eq!(app.session_generation, Some(1));
        assert!(app.signed_in());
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

        wait_for_login_result(&mut app);
        assert_eq!(app.login, LoginUiState::Idle);
        assert_eq!(app.login_attempt, None);
        assert_eq!(app.view, View::Home);
        assert!(app.pending_login_save.is_none());

        app.flush_config();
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

        app.flush_config();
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
        app.flush_config();
        assert_eq!(
            config::load_config(&app.paths).prefs.language,
            LanguagePref::Es
        );

        app.set_language(LanguagePref::En);
        assert_eq!(app.lang, Language::En);
        app.flush_config();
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
}
