//! Application state and eframe integration.

use std::collections::HashMap;

use crate::api::{
    ApiError, ApiEvent, ApiHandle, ApiRequest, PlaylistKind, RequestId, TokenUpdate,
    spawn_api_worker,
};
use crate::config::{self, Config, Paths};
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
    Waiting { user_code: String, url: String },
    Expired(String),
    Failed(String),
}

/// Maps an in-flight request id to the view that issued it. Later tasks add
/// one variant per pending load/mutation.
pub enum PendingKind {}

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
}

const FIRST_REQUEST_ID: RequestId = 1;

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        ui::theme::apply(&cc.egui_ctx);

        let paths = Paths::detect();
        let config = config::load_config(&paths);
        let system_locale = sys_locale::get_locale();
        let lang = i18n::resolve_language(config.prefs.language, system_locale.as_deref());
        let (api, api_rx) = spawn_api_worker(config.clone(), cc.egui_ctx.clone());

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

    /// Persists the current configuration, logging (never panicking) on error.
    pub fn save_config(&mut self) {
        if let Err(err) = config::save_config(&self.paths, &self.config) {
            tracing::error!("no se pudo guardar la configuración: {err}");
        }
    }

    /// Applies a language preference live and persists it.
    #[allow(dead_code)] // Wired to the settings view in a later task.
    pub fn set_language(&mut self, pref: LanguagePref) {
        self.config.prefs.language = pref;
        self.lang = i18n::resolve_language(pref, sys_locale::get_locale().as_deref());
        self.save_config();
    }

    /// Central handler for every event emitted by the API worker.
    pub fn handle_api_event(&mut self, ev: ApiEvent) {
        match ev {
            ApiEvent::LoginCode { user_code, url } => {
                // Ignore a stale code that raced with a cancel/failure.
                if matches!(
                    self.login,
                    LoginUiState::Expired(_) | LoginUiState::Failed(_)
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
            ApiEvent::LoginFinished(Ok(())) => {
                self.login = LoginUiState::Idle;
                self.offline = false;
                self.replace_view(View::Home);
            }
            ApiEvent::LoginFinished(Err(msg)) => {
                self.login = LoginUiState::Expired(msg);
            }
            ApiEvent::TokensUpdated(update) => {
                self.merge_token_update(update);
                self.offline = false;
                self.save_config();
            }
            ApiEvent::SessionExpired(detail) => {
                tracing::warn!(reason = %detail, "sesión expirada");
                self.config.clear_auth();
                self.save_config();
                self.pending.clear();
                self.login = LoginUiState::Idle;
                // The current view is kept: the shell renders the Login view for
                // every view except Descargas/Ajustes while signed out.
            }
            ApiEvent::Response { id, result } => {
                let _ = self.pending.remove(&id);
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
}

impl eframe::App for App {
    // eframe 0.38 replaced the old `App::update(ctx, frame)` hook with
    // `App::ui(ui, frame)`; the shell is painted into the root `ui`.
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        while let Ok(ev) = self.api_rx.try_recv() {
            self.handle_api_event(ev);
        }
        ui::show(ui, self);
    }
}

impl Drop for App {
    fn drop(&mut self) {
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
        };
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
        let (mut app, _rx) = test_app(&dir);
        app.config = signed_in_config();
        app.config.prefs.volume = 55;

        app.handle_api_event(ApiEvent::TokensUpdated(TokenUpdate {
            access_token: "new-access".to_owned(),
            refresh_token: None,
            expires_at: "2031-02-03T04:05:06Z".to_owned(),
            session_id: None,
            user_id: Some(99),
            country_code: None,
        }));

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
        assert_eq!(config::load_config(&app.paths), app.config);

        app.handle_api_event(ApiEvent::TokensUpdated(TokenUpdate {
            access_token: "newer-access".to_owned(),
            refresh_token: Some("new-refresh".to_owned()),
            expires_at: "2032-02-03T04:05:06Z".to_owned(),
            session_id: Some("new-session".to_owned()),
            user_id: None,
            country_code: Some("AR".to_owned()),
        }));

        assert_eq!(app.config.access_token.as_deref(), Some("newer-access"));
        assert_eq!(app.config.refresh_token.as_deref(), Some("new-refresh"));
        assert_eq!(app.config.session_id.as_deref(), Some("new-session"));
        assert_eq!(app.config.user_id, Some(99), "None user keeps previous");
        assert_eq!(app.config.country_code, "AR");
        let saved = config::load_config(&app.paths);
        assert_eq!(saved, app.config);
        assert_eq!(saved.prefs.volume, 55);
    }

    #[test]
    fn session_expired_clears_auth_persists_and_keeps_view() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _rx) = test_app(&dir);
        app.config = signed_in_config();
        app.config.prefs.volume = 42;
        app.view = View::Library(LibraryTab::Albums);
        app.login = LoginUiState::Waiting {
            user_code: "ABCD".to_owned(),
            url: "https://link.tidal.com/ABCD".to_owned(),
        };

        app.handle_api_event(ApiEvent::SessionExpired("invalid_grant".to_owned()));

        assert!(!app.signed_in());
        assert!(app.config.access_token.is_none());
        assert!(app.config.refresh_token.is_none());
        assert!(app.config.expires_at.is_none());
        assert!(app.config.session_id.is_none());
        assert!(app.config.user_id.is_none());
        assert!(app.config.country_code.is_empty());
        assert_eq!(app.config.prefs.volume, 42, "prefs survive expiry");
        assert_eq!(app.login, LoginUiState::Idle);
        assert!(app.pending.is_empty());
        assert_eq!(
            app.view,
            View::Library(LibraryTab::Albums),
            "shell keeps the view and shows Login in the content area"
        );

        let saved = config::load_config(&app.paths);
        assert!(saved.access_token.is_none());
        assert!(saved.refresh_token.is_none());
        assert_eq!(saved.prefs.volume, 42);
    }

    #[test]
    fn login_finished_ok_resets_state_and_replaces_history() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _rx) = test_app(&dir);
        app.config = signed_in_config();
        app.login = LoginUiState::Waiting {
            user_code: "ABCD".to_owned(),
            url: "https://link.tidal.com/ABCD".to_owned(),
        };
        app.view = View::Album(5);
        app.nav_stack = vec![View::Home, View::Search];

        app.handle_api_event(ApiEvent::LoginFinished(Ok(())));

        assert_eq!(app.login, LoginUiState::Idle);
        assert_eq!(app.view, View::Home);
        assert!(
            app.nav_stack.is_empty(),
            "login replaces history instead of pushing"
        );
        assert!(app.signed_in());

        app.handle_api_event(ApiEvent::LoginFinished(Err("expired_token".to_owned())));
        assert_eq!(app.login, LoginUiState::Expired("expired_token".to_owned()));
    }

    #[test]
    fn response_transport_sets_offline_and_success_clears_it() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _rx) = test_app(&dir);
        assert!(!app.offline);

        app.handle_api_event(ApiEvent::Response {
            id: 1,
            result: Err(ApiError::Transport("network down".to_owned())),
        });
        assert!(app.offline);

        app.handle_api_event(ApiEvent::Response {
            id: 2,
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
            result: Ok(ApiPayload::Unit),
        });
        assert!(!app.offline, "any successful response clears offline");

        app.handle_api_event(ApiEvent::Response {
            id: 4,
            result: Err(ApiError::Unauthorized("session rejected".to_owned())),
        });
        assert!(
            !app.offline,
            "authorization rejections are not transport failures"
        );

        app.handle_api_event(ApiEvent::Response {
            id: 5,
            result: Err(ApiError::Transport("again".to_owned())),
        });
        assert!(app.offline);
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
        assert_eq!(
            config::load_config(&app.paths).prefs.language,
            LanguagePref::Es
        );

        app.set_language(LanguagePref::En);
        assert_eq!(app.lang, Language::En);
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
        assert!(matches!(cmd_rx.try_recv(), Ok(WorkerCmd::StartLogin)));
    }
}
