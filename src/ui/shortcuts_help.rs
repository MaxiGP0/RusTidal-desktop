//! Keyboard-shortcuts help modal.
//!
//! Static cheat sheet opened from `?`/`F1` or Ajustes → Acerca de. Key labels
//! are technical notation; every title, description, note and button comes
//! from [`crate::i18n::strings`].

use eframe::egui::{self, RichText};

use crate::app::App;
use crate::i18n;
use crate::ui::controls::{self, ButtonVariant};
use crate::ui::{theme, widgets};

/// Renders the shortcuts help modal while `app.settings.shortcuts_help_open`.
/// The close button, Escape (via [`App::handle_escape`]) and outside clicks
/// dismiss it.
pub fn show(ctx: &egui::Context, app: &mut App) {
    if !app.settings.shortcuts_help_open {
        return;
    }
    let s = i18n::strings(app.lang);
    let rows: [(&str, &str); 12] = [
        ("Space", s.shortcut_play_pause),
        ("Ctrl+← / Ctrl+→", s.shortcut_previous_next),
        ("Shift+← / Shift+→", s.shortcut_seek),
        ("Ctrl+↑ / Ctrl+↓", s.shortcut_volume),
        ("M", s.shortcut_mute),
        ("S", s.shortcut_shuffle),
        ("R", s.shortcut_repeat),
        ("L", s.shortcut_like),
        ("? / F1", s.shortcut_help),
        ("Ctrl+F", s.shortcut_search),
        ("Ctrl+Q", s.shortcut_quit),
        ("Esc", s.shortcut_escape),
    ];
    let mut close = false;
    let modal = egui::Modal::new(egui::Id::unique("shortcuts_help_modal"))
        .frame(widgets::modal_frame())
        .backdrop_color(theme::SCRIM)
        .show(ctx, |ui| {
            ui.set_width(460.0);
            ui.label(
                RichText::new(s.shortcuts_help_title)
                    .font(theme::semibold(19.0))
                    .color(theme::TEXT),
            );
            ui.add_space(12.0);
            egui::Grid::new("shortcuts_help_rows")
                .num_columns(2)
                .spacing([18.0, 8.0])
                .show(ui, |ui| {
                    for (keys, description) in rows {
                        ui.label(
                            RichText::new(keys)
                                .font(theme::semibold(13.0))
                                .color(theme::ACCENT),
                        );
                        ui.label(
                            RichText::new(description)
                                .font(theme::regular(13.5))
                                .color(theme::TEXT),
                        );
                        ui.end_row();
                    }
                });
            ui.add_space(12.0);
            ui.add(
                egui::Label::new(
                    RichText::new(s.shortcuts_help_note)
                        .font(theme::regular(12.5))
                        .color(theme::TEXT_SECONDARY),
                )
                .wrap(),
            );
            ui.add_space(14.0);
            ui.horizontal(|ui| {
                if controls::button(ui, s.shortcuts_help_close, ButtonVariant::Secondary, true)
                    .clicked()
                {
                    close = true;
                }
            });
        });
    if close || modal.should_close() {
        app.settings.shortcuts_help_open = false;
    }
}
