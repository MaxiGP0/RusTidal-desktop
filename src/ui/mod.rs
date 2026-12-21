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
pub mod playlist_picker;
pub mod playlists;
pub mod search;
pub mod shell;
pub mod theme;
pub mod toast;
pub mod widgets;

use crate::app::App;

/// Paints the whole application shell into the root `ui` provided by eframe,
/// then overlays the transient toast stack above the now-playing bar.
pub fn show(ui: &mut eframe::egui::Ui, app: &mut App) {
    // Frame-start consumption: the track menu sets `pending_add_to_playlist`;
    // the picker opens once and clears the slot.
    app.consume_pending_add_to_playlist();
    shell::show(ui, app);
    playlist_picker::show(ui.ctx(), app);
    playlists::show_dialogs(ui.ctx(), app);
    toast::show(ui.ctx(), app);
}
