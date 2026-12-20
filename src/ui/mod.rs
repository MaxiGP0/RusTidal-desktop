//! Root layout for Tidal Desktop.
//!
//! Every visible label comes from [`crate::i18n::strings`]; UI modules never
//! hardcode user-facing copy.

pub mod detail;
pub mod home;
pub mod library;
pub mod login;
pub mod menus;
pub mod now_playing;
pub mod search;
pub mod shell;
pub mod theme;
pub mod toast;
pub mod widgets;

use crate::app::App;

/// Paints the whole application shell into the root `ui` provided by eframe,
/// then overlays the transient toast stack above the now-playing bar.
pub fn show(ui: &mut eframe::egui::Ui, app: &mut App) {
    shell::show(ui, app);
    toast::show(ui.ctx(), app);
}
