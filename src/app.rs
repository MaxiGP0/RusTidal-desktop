//! Application state and eframe integration.

use crate::config::{self, Config, Paths};
use crate::i18n::{self, Language};
use crate::ui;

/// Sections reachable from the sidebar. Views are placeholders until later tasks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NavItem {
    #[default]
    Home,
    Search,
    Library,
    Playlists,
    Downloads,
    Settings,
}

pub struct App {
    pub lang: Language,
    /// Loaded on startup; consumed by auth, settings, player and downloads in later tasks.
    #[allow(dead_code)]
    pub config: Config,
    /// Resolved on-disk locations (config, session, covers, manifests, logs).
    #[allow(dead_code)]
    pub paths: Paths,
    pub(crate) nav: NavItem,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        ui::theme::apply(&cc.egui_ctx);

        let paths = Paths::detect();
        let config = config::load_config(&paths);
        let system_locale = sys_locale::get_locale();
        let lang = i18n::resolve_language(config.prefs.language, system_locale.as_deref());

        Self {
            lang,
            config,
            paths,
            nav: NavItem::default(),
        }
    }
}

impl eframe::App for App {
    // eframe 0.38 replaced the old `App::update(ctx, frame)` hook with
    // `App::ui(ui, frame)`; the shell is painted into the root `ui`.
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        ui::show(ui, self);
    }
}
