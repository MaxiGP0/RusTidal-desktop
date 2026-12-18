//! Application state and eframe integration.

use std::collections::HashMap;
use std::sync::mpsc::{Receiver, TryRecvError};

use crate::api::{
    ApiError, ApiEvent, ApiHandle, ApiRequest, INITIAL_SESSION_GENERATION, LOGIN_CANCELLED_CODE,
    PlaylistKind, RequestId, TokenUpdate, spawn_api_worker,
};
use crate::config::{self, Config, ConfigWriter, CredentialBinding, Paths};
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
}

#[derive(Clone, Debug, PartialEq)]
enum PersistenceRetry {
    SaveConditional {
        cfg: Config,
        expected: CredentialBinding,
    },
    ClearSession {
        expected: CredentialBinding,
        purpose: ClearPurpose,
    },
}

/// A failed background persistence operation surfaced to the UI with enough
/// information to retry it against the same binding/snapshot.
#[derive(Clone, Debug, PartialEq)]
pub struct StorageError {
    pub kind: StorageErrorKind,
    pub detail: String,
    retry: PersistenceRetry,
}

struct PendingLoginSave {
    attempt_id: u64,
    session_generation: u64,
    staged_config: Config,
    ack: Option<Receiver<Result<(), String>>>,
    saved: bool,
    worker_finished: bool,
}

struct PendingWrite {
    kind: WriteKind,
    ack: Receiver<Result<(), String>>,
}

enum WriteKind {
    SessionSave {
        cfg: Config,
        expected: CredentialBinding,
        generation: Option<u64>,
    },
    ClearSession {
        expected: CredentialBinding,
        purpose: ClearPurpose,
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
    /// Login attempt id currently tracked by the UI (events for any other id
    /// are ignored).
    pub login_attempt: Option<u64>,
    /// Last background config persistence failure (shown with a Retry button).
    pub persistence_error: Option<StorageError>,
    /// Outcome of the last sign-out disk clear (observed asynchronously; the
    /// Settings caller can poll this field).
    pub sign_out_result: Option<Result<(), String>>,
    next_login_attempt_id: u64,
    pending_login_save: Option<PendingLoginSave>,
    pending_writes: Vec<PendingWrite>,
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
            persistence_error: None,
            sign_out_result: None,
            next_login_attempt_id: 1,
            pending_login_save: None,
            pending_writes: Vec::new(),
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
            persistence_error: None,
            sign_out_result: None,
            next_login_attempt_id: 1,
            pending_login_save: None,
            pending_writes: Vec::new(),
            config_writer,
        }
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

    /// Persistence barrier for every config write queued so far. Returns the
    /// actual write result (first failure accumulated by the writer, if any)
    /// and drains pending acknowledgements into App state.
    pub fn flush_config(&mut self) -> Result<(), String> {
        let result = self.config_writer.flush();
        self.poll_persistence();
        self.poll_login_persistence();
        result
    }

    /// Applies a language preference live and persists it through the ordered
    /// writer using a conditional save against the current session binding.
    #[allow(dead_code)] // Wired to the settings view in a later task.
    pub fn set_language(&mut self, pref: LanguagePref) {
        let expected = self.config.credential_binding();
        self.config.prefs.language = pref;
        self.lang = i18n::resolve_language(pref, sys_locale::get_locale().as_deref());
        let cfg = self.config.clone();
        self.queue_conditional_save(cfg, expected);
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
    /// the old session are ignored) and a conditional disk clear is queued on
    /// the ordered writer after any earlier snapshot. The persistence outcome
    /// is recorded in [`App::sign_out_result`] (and failures also surface via
    /// [`App::persistence_error`]) so the Settings caller can observe it.
    #[allow(dead_code)] // Wired to the settings view in a later task.
    pub fn sign_out(&mut self) {
        let expected = self.config.credential_binding();
        self.config.clear_auth();
        self.session_generation = None;
        self.login = LoginUiState::Idle;
        self.login_attempt = None;
        self.pending_login_save = None;
        self.pending.clear();
        self.offline = false;
        self.sign_out_result = None;
        if let Err(err) = self.api.sign_out() {
            tracing::warn!("worker de API no disponible al cerrar sesión: {err}");
        }
        self.queue_clear_session(expected, ClearPurpose::SignOut);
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
                    // Stage a clean fresh-login candidate: previous identity
                    // fields never carry over into the new account, and the
                    // tokens are not counted as signed in until saved.
                    let mut candidate = self.config.clone();
                    candidate.clear_auth();
                    merge_token_update_into(&mut candidate, update);
                    let ack = self.config_writer.save_fresh(candidate.clone());
                    self.pending_login_save = Some(PendingLoginSave {
                        attempt_id,
                        session_generation,
                        staged_config: candidate,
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
                    // Session-owned renewal/startup refresh: compare-and-swap
                    // on the binding the disk should currently hold.
                    let expected = self.config.credential_binding();
                    merge_token_update_into(&mut self.config, update);
                    self.offline = false;
                    let cfg = self.config.clone();
                    self.queue_conditional_save(cfg, expected);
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
                let expected = self.config.credential_binding();
                self.config.clear_auth();
                self.session_generation = None;
                self.pending.clear();
                self.offline = false;
                self.queue_clear_session(expected, ClearPurpose::SessionExpiry);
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

    /// Drains background write outcomes and records persistence failures/retries.
    pub fn poll_persistence(&mut self) {
        let mut index = 0;
        while index < self.pending_writes.len() {
            let outcome = match self.pending_writes[index].ack.try_recv() {
                Ok(result) => Some(result),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => Some(Err("config writer stopped".to_owned())),
            };
            let Some(result) = outcome else {
                index += 1;
                continue;
            };
            let pending = self.pending_writes.remove(index);
            self.handle_write_outcome(pending.kind, result);
        }
    }

    /// Retries the failed persistence operation against the same binding or
    /// snapshot (shown as the Retry action of the storage error banner).
    pub fn retry_persistence(&mut self) {
        let Some(error) = self.persistence_error.take() else {
            return;
        };
        match error.retry {
            PersistenceRetry::SaveConditional { cfg, expected } => {
                self.queue_conditional_save(cfg, expected);
            }
            PersistenceRetry::ClearSession { expected, purpose } => {
                self.queue_clear_session(expected, purpose);
            }
        }
    }

    fn queue_conditional_save(&mut self, cfg: Config, expected: CredentialBinding) {
        let generation = self.session_generation;
        let ack = self
            .config_writer
            .save_conditional(cfg.clone(), expected.clone());
        self.pending_writes.push(PendingWrite {
            kind: WriteKind::SessionSave {
                cfg,
                expected,
                generation,
            },
            ack,
        });
    }

    fn queue_clear_session(&mut self, expected: CredentialBinding, purpose: ClearPurpose) {
        let ack = self
            .config_writer
            .clear_session_if_matches(expected.clone());
        self.pending_writes.push(PendingWrite {
            kind: WriteKind::ClearSession { expected, purpose },
            ack,
        });
    }

    fn handle_write_outcome(&mut self, kind: WriteKind, result: Result<(), String>) {
        match kind {
            WriteKind::SessionSave {
                cfg,
                expected,
                generation,
            } => {
                if self.session_generation != generation {
                    // Stale session write: disk CAS/clear ordering handles it.
                    return;
                }
                if let Err(detail) = result {
                    tracing::error!(reason = %detail, "no se pudo guardar la configuración");
                    self.persistence_error = Some(StorageError {
                        kind: StorageErrorKind::Save,
                        detail,
                        retry: PersistenceRetry::SaveConditional { cfg, expected },
                    });
                }
            }
            WriteKind::ClearSession { expected, purpose } => match result {
                Ok(()) => {
                    if purpose == ClearPurpose::SignOut {
                        self.sign_out_result = Some(Ok(()));
                    }
                }
                Err(detail) => {
                    tracing::error!(reason = %detail, "no se pudo limpiar la sesión en disco");
                    if purpose == ClearPurpose::SignOut {
                        self.sign_out_result = Some(Err(detail.clone()));
                    }
                    self.persistence_error = Some(StorageError {
                        kind: StorageErrorKind::Clear,
                        detail,
                        retry: PersistenceRetry::ClearSession { expected, purpose },
                    });
                }
            },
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
        let Some(pending) = self.pending_login_save.take() else {
            return;
        };
        self.config = pending.staged_config;
        self.session_generation = Some(pending.session_generation);
        self.login = LoginUiState::Idle;
        self.login_attempt = None;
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
        while let Ok(ev) = self.api_rx.try_recv() {
            self.handle_api_event(ev);
        }
        self.poll_persistence();
        self.poll_login_persistence();
        if self.pending_login_save.is_some() || !self.pending_writes.is_empty() {
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(50));
        }
        ui::show(ui, self);
    }
}

impl Drop for App {
    fn drop(&mut self) {
        // Ensure the last queued config change reaches disk before exiting and
        // report failures instead of silently acknowledging them.
        if let Err(err) = self.flush_config() {
            tracing::error!(reason = %err, "no se pudo persistir la configuración al salir");
        }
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
            persistence_error: None,
            sign_out_result: None,
            next_login_attempt_id: 1,
            pending_login_save: None,
            pending_writes: Vec::new(),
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

        // Free the path and retry against the same rejected binding.
        std::fs::remove_dir_all(tmp_dir_blocker(&app.paths)).unwrap();
        app.retry_persistence();
        assert_eq!(app.persistence_error, None);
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
        assert_eq!(app.sign_out_result, Some(Ok(())));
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
        assert_eq!(app.sign_out_result, Some(Ok(())));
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
}
