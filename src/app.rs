//! Application state and eframe integration.

use crate::i18n::{self, Language, LanguagePref};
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
    pub(crate) nav: NavItem,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        ui::theme::apply(&cc.egui_ctx);

        let system_locale = sys_locale::get_locale();
        let lang = i18n::resolve_language(LanguagePref::System, system_locale.as_deref());

        Self {
            lang,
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
