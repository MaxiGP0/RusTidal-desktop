//! Settings section for the dynamic island overlay: global controls, presets,
//! element list with visibility toggles and per-type style inspector.
//!
//! Every visible label, button, tooltip, placeholder and message comes from
//! [`crate::i18n::Strings`]. Edits sanitize `Prefs.island` and schedule a
//! debounced write through [`App::mark_island_prefs_dirty`].

use std::ops::RangeInclusive;

use eframe::egui::{self, RichText};

use crate::app::App;
use crate::i18n::{Language, Strings, strings};
use crate::island::{
    ISLAND_MAX_CANVAS, ISLAND_MIN_CANVAS, IslandElementKind, IslandPrefs, IslandRect, PresetError,
    TextAlign, TextElement, TextWeight, TimeFormat,
};
use crate::ui::controls::{self, ButtonVariant};
use crate::ui::island::PresetConfirm;
use crate::ui::{settings, theme, widgets};

/// Context temp-data key holding the language active when the section renders,
/// so helpers with fixed `(ui, prefs, kind)` signatures can resolve `Strings`.
fn lang_id() -> egui::Id {
    egui::Id::unique("island_settings_lang")
}

const FONT_SIZE_RANGE: RangeInclusive<f32> = 8.0..=72.0;
const RADIUS_RANGE: RangeInclusive<f32> = 0.0..=200.0;

/// Localized display name of an island element kind.
pub(crate) fn element_label(kind: IslandElementKind, s: &Strings) -> &'static str {
    match kind {
        IslandElementKind::Cover => s.island_element_cover,
        IslandElementKind::Title => s.island_element_title,
        IslandElementKind::Artist => s.island_element_artist,
        IslandElementKind::Album => s.island_element_album,
        IslandElementKind::Time => s.island_element_time,
        IslandElementKind::Progress => s.island_element_progress,
        IslandElementKind::Lyrics => s.island_element_lyrics,
        IslandElementKind::Controls => s.island_element_controls,
        IslandElementKind::Quality => s.island_element_quality,
    }
}

fn label(ui: &mut egui::Ui, text: &str) {
    ui.label(
        RichText::new(text)
            .font(theme::regular(13.5))
            .color(theme::TEXT),
    );
}

fn note(ui: &mut egui::Ui, text: &str) {
    ui.add(
        egui::Label::new(
            RichText::new(text)
                .font(theme::regular(12.5))
                .color(theme::TEXT_SECONDARY),
        )
        .wrap(),
    );
}

/// RGBA color row with a preview button opening egui's alpha-capable picker.
/// Returns `true` when the user edited the color this frame.
pub(crate) fn color_edit_rgba(ui: &mut egui::Ui, label_text: &str, rgba: &mut [u8; 4]) -> bool {
    ui.horizontal(|ui| {
        label(ui, label_text);
        let mut srgba = egui::Color32::from_rgba_unmultiplied(rgba[0], rgba[1], rgba[2], rgba[3]);
        let response = egui::color_picker::color_edit_button_srgba(
            ui,
            &mut srgba,
            egui::color_picker::Alpha::OnlyBlend,
        );
        if response.changed() {
            *rgba = [srgba[0], srgba[1], srgba[2], srgba[3]];
            true
        } else {
            false
        }
    })
    .inner
}

/// Writes `rect` into `prefs.elements` for `kind` and sanitizes so the whole
/// rectangle stays inside the canvas with the per-kind minimum size.
pub(crate) fn set_element_rect(prefs: &mut IslandPrefs, kind: IslandElementKind, rect: IslandRect) {
    *prefs.elements.rect_mut(kind) = rect;
    prefs.sanitize();
}

/// Position and size fields (X, Y, W, H) for `kind`, clamped to the canvas and
/// minimum size. Returns `true` when the rect was edited and sanitized.
pub(crate) fn element_rect_fields(
    ui: &mut egui::Ui,
    prefs: &mut IslandPrefs,
    kind: IslandElementKind,
) -> bool {
    let lang = ui
        .ctx()
        .data(|d| d.get_temp::<Language>(lang_id()))
        .unwrap_or(Language::Es);
    let s = strings(lang);
    let canvas = prefs.canvas;
    let min = kind.min_size();
    let mut rect = prefs.elements.rect(kind);
    let mut changed = false;

    label(ui, s.island_position);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        label(ui, s.island_x);
        changed |= ui
            .add(
                egui::DragValue::new(&mut rect.x)
                    .range(0.0..=(canvas[0] - min[0]).max(0.0))
                    .speed(1.0),
            )
            .changed();
        label(ui, s.island_y);
        changed |= ui
            .add(
                egui::DragValue::new(&mut rect.y)
                    .range(0.0..=(canvas[1] - min[1]).max(0.0))
                    .speed(1.0),
            )
            .changed();
    });
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        label(ui, s.island_width);
        changed |= ui
            .add(
                egui::DragValue::new(&mut rect.w)
                    .range(min[0].min(canvas[0])..=canvas[0])
                    .speed(1.0),
            )
            .changed();
        label(ui, s.island_height);
        changed |= ui
            .add(
                egui::DragValue::new(&mut rect.h)
                    .range(min[1].min(canvas[1])..=canvas[1])
                    .speed(1.0),
            )
            .changed();
    });

    if changed {
        set_element_rect(prefs, kind, rect);
    }
    changed
}

fn float_drag_row(
    ui: &mut egui::Ui,
    label_text: &str,
    value: &mut f32,
    range: RangeInclusive<f32>,
    speed: f32,
) -> bool {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        label(ui, label_text);
        ui.add(egui::DragValue::new(value).range(range).speed(speed))
            .changed()
    })
    .inner
}

fn weight_radios(ui: &mut egui::Ui, s: &Strings, value: &mut TextWeight) -> bool {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        label(ui, s.island_weight);
        let mut changed =
            controls::radio_value(ui, value, TextWeight::Regular, s.island_weight_regular)
                .changed();
        changed |= controls::radio_value(ui, value, TextWeight::Semibold, s.island_weight_semibold)
            .changed();
        changed
    })
    .inner
}

fn align_radios(ui: &mut egui::Ui, s: &Strings, value: &mut TextAlign) -> bool {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        label(ui, s.island_align);
        let mut changed =
            controls::radio_value(ui, value, TextAlign::Left, s.island_align_left).changed();
        changed |=
            controls::radio_value(ui, value, TextAlign::Center, s.island_align_center).changed();
        changed |=
            controls::radio_value(ui, value, TextAlign::Right, s.island_align_right).changed();
        changed
    })
    .inner
}

fn text_element_fields(ui: &mut egui::Ui, s: &Strings, el: &mut TextElement) -> bool {
    let mut changed = float_drag_row(
        ui,
        s.island_font_size,
        &mut el.font_size,
        FONT_SIZE_RANGE,
        0.5,
    );
    changed |= color_edit_rgba(ui, s.island_text_color, &mut el.color);
    changed |= weight_radios(ui, s, &mut el.weight);
    changed |= align_radios(ui, s, &mut el.align);
    changed |= controls::checkbox(ui, &mut el.wrap, s.island_wrap).changed();
    changed
}

/// Per-element style inspector below the element list. Only the selected
/// element's fields are rendered; edits sanitize and mark island prefs dirty.
fn element_inspector(ui: &mut egui::Ui, app: &mut App, s: &Strings) {
    let Some(kind) = app.island_ui.selected else {
        note(ui, s.island_select_element);
        return;
    };
    ui.add_space(10.0);
    ui.label(
        RichText::new(element_label(kind, s))
            .font(theme::semibold(14.0))
            .color(theme::ACCENT),
    );
    ui.add_space(4.0);

    let prefs = &mut app.config.prefs.island;
    let mut changed = element_rect_fields(ui, prefs, kind);
    let mut style_changed = false;
    match kind {
        IslandElementKind::Cover => {
            style_changed |= float_drag_row(
                ui,
                s.island_radius,
                &mut prefs.elements.cover.corner_radius,
                RADIUS_RANGE,
                0.5,
            );
        }
        IslandElementKind::Title => {
            style_changed |= text_element_fields(ui, s, &mut prefs.elements.title);
        }
        IslandElementKind::Artist => {
            style_changed |= text_element_fields(ui, s, &mut prefs.elements.artist);
        }
        IslandElementKind::Album => {
            style_changed |= text_element_fields(ui, s, &mut prefs.elements.album);
        }
        IslandElementKind::Time => {
            let time = &mut prefs.elements.time;
            style_changed |= float_drag_row(
                ui,
                s.island_font_size,
                &mut time.font_size,
                FONT_SIZE_RANGE,
                0.5,
            );
            style_changed |= color_edit_rgba(ui, s.island_color, &mut time.color);
            style_changed |= align_radios(ui, s, &mut time.align);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                label(ui, s.island_format);
                style_changed |= controls::radio_value(
                    ui,
                    &mut time.format,
                    TimeFormat::Elapsed,
                    s.island_time_elapsed,
                )
                .changed();
                style_changed |= controls::radio_value(
                    ui,
                    &mut time.format,
                    TimeFormat::Remaining,
                    s.island_time_remaining,
                )
                .changed();
                style_changed |= controls::radio_value(
                    ui,
                    &mut time.format,
                    TimeFormat::ElapsedTotal,
                    s.island_time_total,
                )
                .changed();
            });
        }
        IslandElementKind::Progress => {
            let progress = &mut prefs.elements.progress;
            style_changed |= color_edit_rgba(ui, s.island_track_color, &mut progress.track_color);
            style_changed |= color_edit_rgba(ui, s.island_fill_color, &mut progress.fill_color);
            style_changed |=
                float_drag_row(ui, s.island_radius, &mut progress.radius, RADIUS_RANGE, 0.5);
            style_changed |=
                controls::checkbox(ui, &mut progress.seek_on_click, s.island_seek_click).changed();
        }
        IslandElementKind::Lyrics => {
            let lyrics = &mut prefs.elements.lyrics;
            style_changed |= float_drag_row(
                ui,
                s.island_font_size,
                &mut lyrics.font_size,
                FONT_SIZE_RANGE,
                0.5,
            );
            style_changed |= color_edit_rgba(ui, s.island_active_color, &mut lyrics.active_color);
            style_changed |=
                color_edit_rgba(ui, s.island_inactive_color, &mut lyrics.inactive_color);
            style_changed |= align_radios(ui, s, &mut lyrics.align);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                label(ui, s.island_max_lines);
                style_changed |= ui
                    .add(
                        egui::DragValue::new(&mut lyrics.max_lines)
                            .range(1..=3)
                            .speed(1.0),
                    )
                    .changed();
            });
            style_changed |= weight_radios(ui, s, &mut lyrics.weight_active);
        }
        IslandElementKind::Controls => {
            let controls_el = &mut prefs.elements.controls;
            style_changed |= float_drag_row(
                ui,
                s.island_icon_size,
                &mut controls_el.icon_size,
                8.0..=48.0,
                0.5,
            );
            style_changed |= color_edit_rgba(ui, s.island_icon_color, &mut controls_el.icon_color);
            style_changed |=
                color_edit_rgba(ui, s.island_accent_color, &mut controls_el.accent_color);
            style_changed |= color_edit_rgba(ui, s.island_button_bg, &mut controls_el.button_bg);
            style_changed |= float_drag_row(
                ui,
                s.island_button_radius,
                &mut controls_el.button_radius,
                RADIUS_RANGE,
                0.5,
            );
            style_changed |= float_drag_row(
                ui,
                s.island_spacing,
                &mut controls_el.spacing,
                0.0..=40.0,
                0.5,
            );
        }
        IslandElementKind::Quality => {
            let badge = &mut prefs.elements.quality;
            style_changed |= float_drag_row(
                ui,
                s.island_font_size,
                &mut badge.font_size,
                FONT_SIZE_RANGE,
                0.5,
            );
            style_changed |= color_edit_rgba(ui, s.island_badge_text_color, &mut badge.text_color);
            style_changed |= color_edit_rgba(ui, s.island_badge_bg, &mut badge.bg_color);
            style_changed |=
                float_drag_row(ui, s.island_radius, &mut badge.radius, RADIUS_RANGE, 0.5);
        }
    }

    changed |= style_changed;
    if changed {
        app.config.prefs.island.sanitize();
        app.mark_island_prefs_dirty();
    }
}

/// Renders the pending overwrite/delete preset confirmation modal, if any.
/// Confirm performs the destructive action; Cancel, Escape and outside clicks
/// dismiss it leaving presets untouched.
fn show_preset_confirm(ctx: &egui::Context, app: &mut App, s: &Strings) {
    let Some(pending) = app.island_ui.preset_confirm.clone() else {
        return;
    };
    let mut confirm = false;
    let mut cancel = false;
    let modal = egui::Modal::new(egui::Id::unique("island_preset_confirm_modal"))
        .frame(widgets::modal_frame())
        .backdrop_color(theme::SCRIM)
        .show(ctx, |ui| {
            ui.set_width(380.0);
            let (message, confirm_label, variant) = match &pending {
                PresetConfirm::Overwrite { .. } => (
                    s.island_preset_overwrite_confirm.to_owned(),
                    s.island_preset_replace,
                    ButtonVariant::Primary,
                ),
                PresetConfirm::Delete { name, .. } => (
                    s.island_preset_delete_confirm.replace("{name}", name),
                    s.island_preset_delete_confirm_yes,
                    ButtonVariant::Danger,
                ),
            };
            ui.add(
                egui::Label::new(
                    RichText::new(message)
                        .font(theme::regular(13.5))
                        .color(theme::TEXT),
                )
                .wrap(),
            );
            ui.add_space(14.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                if controls::button(ui, confirm_label, variant, true).clicked() {
                    confirm = true;
                }
                if controls::button(ui, s.common_cancel, ButtonVariant::Secondary, true).clicked() {
                    cancel = true;
                }
            });
        });
    if confirm {
        app.island_ui.preset_confirm = None;
        match pending {
            PresetConfirm::Overwrite { name } => match app.config.prefs.island.save_preset(&name) {
                Ok(()) => {
                    app.island_ui.preset_name.clear();
                    app.island_ui.preset_error = None;
                    app.config.prefs.island.sanitize();
                    app.mark_island_prefs_dirty();
                }
                Err(err) => app.island_ui.preset_error = Some(err),
            },
            PresetConfirm::Delete { index, name } => {
                let matches = app
                    .config
                    .prefs
                    .island
                    .presets
                    .get(index)
                    .is_some_and(|preset| preset.name == name);
                if matches && app.config.prefs.island.delete_preset(index) {
                    app.config.prefs.island.sanitize();
                    app.island_ui.preset_error = None;
                    app.mark_island_prefs_dirty();
                }
            }
        }
    } else if cancel || modal.should_close() {
        app.island_ui.preset_confirm = None;
    }
}

/// Renders the «Isla dinámica» section inside Ajustes.
pub fn show_section(ui: &mut egui::Ui, app: &mut App, s: &'static Strings) {
    ui.ctx().data_mut(|d| d.insert_temp(lang_id(), app.lang));
    settings::section(ui, s.settings_island, |ui| {
        let mut enabled = app.config.prefs.island.enabled;
        if controls::checkbox(ui, &mut enabled, s.island_enabled).changed() {
            app.set_island_enabled(enabled);
        }
        note(ui, s.island_enabled_note);
        ui.add_space(6.0);

        let mut click_through = app.config.prefs.island.click_through;
        if controls::checkbox(ui, &mut click_through, s.island_click_through).changed() {
            app.set_island_click_through(click_through);
        }
        if app.config.prefs.island.click_through {
            note(ui, s.island_click_through_note);
        }
        ui.add_space(6.0);

        let enabled = app.config.prefs.island.enabled;
        let editing = app.island_ui.editing && enabled;
        let edit_label = if editing {
            s.island_edit_stop
        } else {
            s.island_edit
        };
        if controls::button(ui, edit_label, ButtonVariant::Secondary, enabled).clicked() {
            app.set_island_editing(!editing);
        }
        if !enabled {
            note(ui, s.island_edit_needs_enabled);
        }
        ui.add_space(8.0);

        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            label(ui, s.island_templates);
            for (template, text) in [
                (
                    crate::island::IslandTemplate::Horizontal,
                    s.island_template_horizontal,
                ),
                (
                    crate::island::IslandTemplate::Vertical,
                    s.island_template_vertical,
                ),
                (
                    crate::island::IslandTemplate::Square,
                    s.island_template_square,
                ),
            ] {
                if controls::small_button(ui, text, ButtonVariant::Secondary, true).clicked() {
                    app.apply_island_template(template);
                }
            }
        });
        ui.add_space(8.0);

        label(ui, s.island_presets);
        if app.config.prefs.island.presets.is_empty() {
            note(ui, s.island_preset_empty_list);
        }
        let mut save_clicked = false;
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            ui.add(
                egui::TextEdit::singleline(&mut app.island_ui.preset_name)
                    .hint_text(s.island_preset_name)
                    .desired_width(180.0),
            );
            if controls::small_button(ui, s.island_preset_save, ButtonVariant::Primary, true)
                .clicked()
            {
                save_clicked = true;
            }
        });
        if save_clicked {
            let name = app.island_ui.preset_name.trim().to_owned();
            app.island_ui.preset_confirm = None;
            let duplicates = !name.is_empty()
                && app
                    .config
                    .prefs
                    .island
                    .presets
                    .iter()
                    .any(|preset| preset.name == name);
            if duplicates {
                app.island_ui.preset_confirm = Some(PresetConfirm::Overwrite { name });
                app.island_ui.preset_error = None;
            } else {
                match app.config.prefs.island.save_preset(&name) {
                    Ok(()) => {
                        app.island_ui.preset_name.clear();
                        app.island_ui.preset_error = None;
                        app.config.prefs.island.sanitize();
                        app.mark_island_prefs_dirty();
                    }
                    Err(err) => app.island_ui.preset_error = Some(err),
                }
            }
        }
        if let Some(error) = app.island_ui.preset_error {
            ui.add(
                egui::Label::new(
                    RichText::new(match error {
                        PresetError::EmptyName => s.island_preset_empty,
                        PresetError::LimitReached => s.island_preset_limit,
                    })
                    .font(theme::regular(12.5))
                    .color(theme::ERROR),
                )
                .wrap(),
            );
        }
        for index in 0..app.config.prefs.island.presets.len() {
            let name = app.config.prefs.island.presets[index].name.clone();
            let mut load = false;
            let mut delete = false;
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                label(ui, &name);
                if controls::small_button(ui, s.island_preset_load, ButtonVariant::Secondary, true)
                    .clicked()
                {
                    load = true;
                }
                if controls::small_button(ui, s.island_preset_delete, ButtonVariant::Danger, true)
                    .clicked()
                {
                    delete = true;
                }
            });
            if load {
                app.island_ui.preset_confirm = None;
                if app.config.prefs.island.load_preset(index) {
                    app.config.prefs.island.sanitize();
                    app.island_ui.preset_error = None;
                    app.mark_island_prefs_dirty();
                }
            }
            if delete {
                app.island_ui.preset_confirm = Some(PresetConfirm::Delete { index, name });
                app.island_ui.preset_error = None;
            }
        }
        show_preset_confirm(ui.ctx(), app, s);
        ui.add_space(8.0);

        let mut canvas = app.config.prefs.island.canvas;
        let mut canvas_changed = false;
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            label(ui, s.island_canvas);
            label(ui, s.island_width);
            canvas_changed |= ui
                .add(
                    egui::DragValue::new(&mut canvas[0])
                        .range(ISLAND_MIN_CANVAS[0]..=ISLAND_MAX_CANVAS[0])
                        .speed(1.0),
                )
                .changed();
            label(ui, s.island_height);
            canvas_changed |= ui
                .add(
                    egui::DragValue::new(&mut canvas[1])
                        .range(ISLAND_MIN_CANVAS[1]..=ISLAND_MAX_CANVAS[1])
                        .speed(1.0),
                )
                .changed();
        });
        if canvas_changed {
            app.config.prefs.island.canvas = canvas;
            app.config.prefs.island.sanitize();
            app.mark_island_prefs_dirty();
        }
        ui.add_space(6.0);

        label(ui, s.island_background);
        let mut background = app.config.prefs.island.background.clone();
        let mut bg_changed = color_edit_rgba(ui, s.island_bg_color, &mut background.color);
        let mut radius = background.corner_radius;
        let mut border_width = background.border_width;
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            label(ui, s.island_radius);
            bg_changed |= ui
                .add(
                    egui::DragValue::new(&mut radius)
                        .range(0.0..=200.0)
                        .speed(0.5),
                )
                .changed();
            label(ui, s.island_border_width);
            bg_changed |= ui
                .add(
                    egui::DragValue::new(&mut border_width)
                        .range(0.0..=8.0)
                        .speed(0.1),
                )
                .changed();
        });
        bg_changed |= color_edit_rgba(ui, s.island_border_color, &mut background.border_color);
        if bg_changed {
            background.corner_radius = radius;
            background.border_width = border_width;
            app.config.prefs.island.background = background;
            app.config.prefs.island.sanitize();
            app.mark_island_prefs_dirty();
        }
        ui.add_space(8.0);

        label(ui, s.island_elements);
        for kind in IslandElementKind::ALL {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 10.0;
                let selected = app.island_ui.selected == Some(kind);
                if controls::tab_button(ui, element_label(kind, s), selected).clicked() {
                    app.island_ui.selected = Some(kind);
                }
                let mut visible = app.config.prefs.island.elements.visible(kind);
                if controls::checkbox(ui, &mut visible, s.island_show)
                    .on_hover_text(s.island_show_element)
                    .changed()
                {
                    *app.config.prefs.island.elements.visible_mut(kind) = visible;
                    app.config.prefs.island.sanitize();
                    app.mark_island_prefs_dirty();
                }
            });
        }
        ui.add_space(8.0);
        element_inspector(ui, app, s);
    });
}

#[cfg(test)]
mod tests {
    use super::{PresetConfirm, show_section};
    use crate::api::ApiHandle;
    use crate::app::{App, LoginUiState};
    use crate::config::{self, APP_DIR, Config, ConfigWriter, Paths};
    use crate::i18n::{Language, strings};
    use crate::island::{IslandElementKind, IslandRect, PresetError, TimeFormat};
    use eframe::egui::{self, Event, Modifiers, PointerButton, Pos2, RawInput, Rect, Shape};
    use tokio::sync::mpsc::unbounded_channel;

    fn test_app(dir: &tempfile::TempDir, lang: Language) -> App {
        let paths = Paths::at(
            dir.path().join("roaming").join(APP_DIR),
            dir.path().join("local").join(APP_DIR),
        );
        let (cmds, _cmd_rx) = unbounded_channel();
        let (_event_tx, api_rx) = unbounded_channel();
        let writer = ConfigWriter::spawn(paths.clone());
        App::new_for_tests(
            paths,
            Config::default(),
            lang,
            ApiHandle { cmds },
            api_rx,
            writer,
            LoginUiState::Idle,
        )
    }

    fn screen_input(w: f32, h: f32) -> RawInput {
        RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(w, h))),
            ..Default::default()
        }
    }

    fn run_section(ctx: &egui::Context, app: &mut App, input: RawInput) -> egui::FullOutput {
        ctx.run_ui(input, |ui| {
            let s = strings(app.lang);
            show_section(ui, app, s);
        })
    }

    fn render(ctx: &egui::Context, app: &mut App) -> egui::FullOutput {
        run_section(ctx, app, screen_input(1000.0, 2400.0)).drop_without_applying_deltas();
        run_section(ctx, app, screen_input(1000.0, 2400.0))
    }

    fn rendered_texts(output: &egui::FullOutput) -> Vec<String> {
        fn walk(shape: &Shape, out: &mut Vec<String>) {
            match shape {
                Shape::Text(text) => out.push(text.galley.text().to_owned()),
                Shape::Vec(shapes) => {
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
    }

    fn text_positions(output: &egui::FullOutput, needle: &str) -> Vec<Pos2> {
        fn walk(shape: &Shape, needle: &str, out: &mut Vec<Pos2>) {
            match shape {
                Shape::Text(text) => {
                    if text.galley.text() == needle {
                        out.push(text.pos + text.galley.size() / 2.0);
                    }
                }
                Shape::Vec(shapes) => {
                    for shape in shapes {
                        walk(shape, needle, out);
                    }
                }
                _ => {}
            }
        }
        let mut out = Vec::new();
        for clipped in &output.shapes {
            walk(&clipped.shape, needle, &mut out);
        }
        out
    }

    fn click_at(ctx: &egui::Context, app: &mut App, pos: Pos2) {
        let press = RawInput {
            events: vec![
                Event::PointerMoved(pos),
                Event::PointerButton {
                    pos,
                    button: PointerButton::Primary,
                    pressed: true,
                    modifiers: Modifiers::default(),
                },
            ],
            ..screen_input(1000.0, 2400.0)
        };
        run_section(ctx, app, press).drop_without_applying_deltas();
        let release = RawInput {
            events: vec![Event::PointerButton {
                pos,
                button: PointerButton::Primary,
                pressed: false,
                modifiers: Modifiers::default(),
            }],
            ..screen_input(1000.0, 2400.0)
        };
        run_section(ctx, app, release).drop_without_applying_deltas();
    }

    fn click_text(ctx: &egui::Context, app: &mut App, needle: &str) -> egui::FullOutput {
        let output = render(ctx, app);
        let positions = text_positions(&output, needle);
        let pos = *positions
            .first()
            .unwrap_or_else(|| panic!("text {needle:?} not rendered"));
        output.drop_without_applying_deltas();
        click_at(ctx, app, pos);
        render(ctx, app)
    }

    fn press_escape(ctx: &egui::Context, app: &mut App) {
        let input = RawInput {
            events: vec![Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::default(),
            }],
            ..screen_input(1000.0, 2400.0)
        };
        run_section(ctx, app, input).drop_without_applying_deltas();
    }

    #[test]
    fn island_section_renders_controls_and_click_through_note() {
        for lang in [Language::En, Language::Es] {
            let dir = tempfile::tempdir().unwrap();
            let mut app = test_app(&dir, lang);
            let s = strings(lang);
            assert!(!app.config.prefs.island.click_through);

            let ctx = egui::Context::default();
            let output = render(&ctx, &mut app);
            let texts = rendered_texts(&output);
            for expected in [
                s.settings_island,
                s.island_enabled,
                s.island_enabled_note,
                s.island_click_through,
                s.island_edit,
                s.island_edit_needs_enabled,
                s.island_templates,
                s.island_template_horizontal,
                s.island_template_vertical,
                s.island_template_square,
                s.island_presets,
                s.island_preset_name,
                s.island_preset_save,
                s.island_canvas,
                s.island_width,
                s.island_height,
                s.island_background,
                s.island_bg_color,
                s.island_radius,
                s.island_border_color,
                s.island_border_width,
                s.island_elements,
                s.island_element_cover,
                s.island_element_title,
                s.island_element_artist,
                s.island_element_album,
                s.island_element_time,
                s.island_element_progress,
                s.island_element_lyrics,
                s.island_element_controls,
                s.island_element_quality,
            ] {
                assert!(
                    texts.iter().any(|text| text == expected),
                    "{lang:?} missing {expected:?} in {texts:?}"
                );
            }
            assert!(
                !texts.iter().any(|text| text == s.island_click_through_note),
                "{lang:?} click-through note must stay hidden while click_through is off"
            );
            output.drop_without_applying_deltas();

            // Programmatic setter shows the localized click-through note.
            app.set_island_click_through(true);
            assert!(app.config.prefs.island.click_through);
            assert!(app.island_ui.prefs_dirty_since.is_some());
            let output = render(&ctx, &mut app);
            assert!(
                rendered_texts(&output)
                    .iter()
                    .any(|text| text == s.island_click_through_note),
                "{lang:?} click-through note must appear when enabled"
            );
            output.drop_without_applying_deltas();

            // Clicking the checkbox toggles click-through back off.
            let output = click_text(&ctx, &mut app, s.island_click_through);
            assert!(!app.config.prefs.island.click_through);
            assert!(
                !rendered_texts(&output)
                    .iter()
                    .any(|text| text == s.island_click_through_note)
            );
            output.drop_without_applying_deltas();
        }
    }

    #[test]
    fn edit_button_disabled_until_island_enabled_and_disabling_stops_editing() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = test_app(&dir, Language::En);
        let s = strings(Language::En);
        let ctx = egui::Context::default();
        assert!(!app.config.prefs.island.enabled);

        let output = render(&ctx, &mut app);
        assert!(
            rendered_texts(&output)
                .iter()
                .any(|text| text == s.island_edit_needs_enabled)
        );
        output.drop_without_applying_deltas();

        // Clicking the disabled Edit button must not start editing.
        let output = click_text(&ctx, &mut app, s.island_edit);
        assert!(!app.island_ui.editing);
        output.drop_without_applying_deltas();

        // Enabling the island removes the gating note and enables Edit.
        app.set_island_enabled(true);
        assert!(app.config.prefs.island.enabled);
        let output = click_text(&ctx, &mut app, s.island_edit);
        assert!(app.island_ui.editing);
        assert!(
            !rendered_texts(&output)
                .iter()
                .any(|text| text == s.island_edit_needs_enabled),
            "needs-enabled note must disappear once island is enabled"
        );
        assert!(
            rendered_texts(&output)
                .iter()
                .any(|text| text == s.island_edit_stop)
        );
        output.drop_without_applying_deltas();

        // Stopping editing via the toggle works, and re-entering + disabling
        // the island stops editing and clears selection.
        app.set_island_editing(true);
        app.island_ui.selected = Some(IslandElementKind::Title);
        assert!(app.island_ui.editing);
        app.set_island_enabled(false);
        assert!(!app.config.prefs.island.enabled);
        assert!(!app.island_ui.editing);
        assert_eq!(app.island_ui.selected, None);

        // Direct set_island_editing(true) with island off cannot enter edit mode.
        app.set_island_editing(true);
        assert!(!app.island_ui.editing);
    }

    #[test]
    fn template_and_preset_controls_update_prefs() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = test_app(&dir, Language::En);
        let s = strings(Language::En);
        let ctx = egui::Context::default();

        // Clicking Vertical applies the Vertical template canvas/layout.
        let output = click_text(&ctx, &mut app, s.island_template_vertical);
        output.drop_without_applying_deltas();
        assert_eq!(app.config.prefs.island.canvas, [280.0, 400.0]);
        assert!(app.island_ui.prefs_dirty_since.is_some());

        // Empty name shows localized preset error and adds nothing.
        let output = click_text(&ctx, &mut app, s.island_preset_save);
        assert_eq!(app.island_ui.preset_error, Some(PresetError::EmptyName));
        assert!(app.config.prefs.island.presets.is_empty());
        assert!(
            rendered_texts(&output)
                .iter()
                .any(|text| text == s.island_preset_empty)
        );
        output.drop_without_applying_deltas();

        // Saving a named preset adds one preset and clears the name field.
        app.island_ui.preset_name = "Noche".to_owned();
        let output = click_text(&ctx, &mut app, s.island_preset_save);
        output.drop_without_applying_deltas();
        assert_eq!(app.config.prefs.island.presets.len(), 1);
        assert_eq!(app.config.prefs.island.presets[0].name, "Noche");
        assert!(app.island_ui.preset_name.is_empty());
        assert_eq!(app.island_ui.preset_error, None);

        // Load restores a preset's canvas after switching templates.
        let output = click_text(&ctx, &mut app, s.island_template_square);
        output.drop_without_applying_deltas();
        assert_eq!(app.config.prefs.island.canvas, [320.0, 320.0]);
        let output = click_text(&ctx, &mut app, s.island_preset_load);
        output.drop_without_applying_deltas();
        assert_eq!(app.config.prefs.island.canvas, [280.0, 400.0]);

        // Delete asks for confirmation, then removes the saved preset.
        let output = click_text(&ctx, &mut app, s.island_preset_delete);
        output.drop_without_applying_deltas();
        assert_eq!(app.config.prefs.island.presets.len(), 1);
        let output = click_text(&ctx, &mut app, s.island_preset_delete_confirm_yes);
        output.drop_without_applying_deltas();
        assert!(app.config.prefs.island.presets.is_empty());
        assert!(!rendered_texts(&render(&ctx, &mut app)).is_empty());

        // Canvas size edits are sanitized/clamped through prefs sanitize.
        app.config.prefs.island.canvas = [10.0, 99999.0];
        app.config.prefs.island.sanitize();
        assert_eq!(
            app.config.prefs.island.canvas[0],
            crate::island::ISLAND_MIN_CANVAS[0]
        );
        assert_eq!(
            app.config.prefs.island.canvas[1],
            crate::island::ISLAND_MAX_CANVAS[1]
        );

        // Flush config writer cleanly before drop.
        config::save_config(&app.paths, &app.config).unwrap();
        app.flush_config().unwrap();
    }

    fn click_row_visibility_checkbox(
        ctx: &egui::Context,
        app: &mut App,
        row_label: &str,
        checkbox_label: &str,
    ) {
        let output = render(ctx, app);
        let label_pos = text_positions(&output, row_label)[0];
        let checkbox_pos = text_positions(&output, checkbox_label)
            .into_iter()
            .find(|p| (p.y - label_pos.y).abs() < 8.0)
            .unwrap_or_else(|| {
                panic!("checkbox {checkbox_label:?} on row {row_label:?} not found")
            });
        output.drop_without_applying_deltas();
        click_at(ctx, app, checkbox_pos);
    }

    #[test]
    fn element_list_lists_all_nine_elements_with_visibility_toggles() {
        for lang in [Language::Es, Language::En] {
            let dir = tempfile::tempdir().unwrap();
            let mut app = test_app(&dir, lang);
            let s = strings(lang);
            app.set_island_enabled(true);
            app.island_ui.prefs_dirty_since = None;
            let ctx = egui::Context::default();

            let output = render(&ctx, &mut app);
            let texts = rendered_texts(&output);
            for kind in IslandElementKind::ALL {
                let name = super::element_label(kind, s);
                assert!(
                    texts.iter().any(|text| text == name),
                    "{lang:?} missing element name {name:?}"
                );
            }
            assert!(
                texts.iter().any(|text| text == s.island_select_element),
                "{lang:?} missing select-element hint"
            );
            output.drop_without_applying_deltas();
            assert_eq!(app.island_ui.selected, None);

            // Toggling Album visibility flips its flag and marks island prefs dirty.
            let album_name = super::element_label(IslandElementKind::Album, s);
            assert!(!app.config.prefs.island.elements.album.visible);
            click_row_visibility_checkbox(&ctx, &mut app, album_name, s.island_show);
            assert!(app.config.prefs.island.elements.album.visible);
            assert!(app.island_ui.prefs_dirty_since.is_some());

            app.island_ui.prefs_dirty_since = None;
            click_row_visibility_checkbox(&ctx, &mut app, album_name, s.island_show);
            assert!(!app.config.prefs.island.elements.album.visible);
            assert!(app.island_ui.prefs_dirty_since.is_some());

            // Clicking the element's row button selects it and shows its inspector.
            let output = click_text(&ctx, &mut app, album_name);
            assert_eq!(
                app.island_ui.selected,
                Some(IslandElementKind::Album),
                "{lang:?} row click should select Album"
            );
            let texts = rendered_texts(&output);
            assert!(!texts.iter().any(|text| text == s.island_select_element));
            assert!(texts.iter().any(|text| text == s.island_font_size));
            output.drop_without_applying_deltas();
        }
    }

    #[test]
    fn selecting_each_element_shows_its_specific_inspector() {
        for lang in [Language::Es, Language::En] {
            let dir = tempfile::tempdir().unwrap();
            let mut app = test_app(&dir, lang);
            let s = strings(lang);
            app.set_island_enabled(true);
            let ctx = egui::Context::default();

            for kind in IslandElementKind::ALL {
                app.island_ui.selected = Some(kind);
                let output = render(&ctx, &mut app);
                let texts = rendered_texts(&output);
                output.drop_without_applying_deltas();

                for common in [
                    s.island_position,
                    s.island_x,
                    s.island_y,
                    s.island_width,
                    s.island_height,
                ] {
                    assert!(
                        texts.iter().any(|text| text == common),
                        "{lang:?} {kind:?} missing rect label {common:?}"
                    );
                }
                assert!(
                    !texts.iter().any(|text| text == s.island_select_element),
                    "{lang:?} {kind:?} should hide select-element hint"
                );

                let specific: &[&str] = match kind {
                    IslandElementKind::Cover => &[s.island_radius],
                    IslandElementKind::Title
                    | IslandElementKind::Artist
                    | IslandElementKind::Album => &[
                        s.island_font_size,
                        s.island_weight,
                        s.island_weight_regular,
                        s.island_weight_semibold,
                        s.island_align,
                        s.island_align_left,
                        s.island_align_center,
                        s.island_align_right,
                        s.island_wrap,
                        s.island_text_color,
                    ],
                    IslandElementKind::Time => &[
                        s.island_format,
                        s.island_time_elapsed,
                        s.island_time_remaining,
                        s.island_time_total,
                        s.island_font_size,
                    ],
                    IslandElementKind::Progress => &[
                        s.island_track_color,
                        s.island_fill_color,
                        s.island_radius,
                        s.island_seek_click,
                    ],
                    IslandElementKind::Lyrics => &[
                        s.island_active_color,
                        s.island_inactive_color,
                        s.island_max_lines,
                        s.island_font_size,
                    ],
                    IslandElementKind::Controls => &[
                        s.island_icon_size,
                        s.island_icon_color,
                        s.island_accent_color,
                        s.island_button_bg,
                        s.island_button_radius,
                        s.island_spacing,
                    ],
                    IslandElementKind::Quality => &[
                        s.island_badge_text_color,
                        s.island_badge_bg,
                        s.island_radius,
                    ],
                };
                for label in specific {
                    assert!(
                        texts.iter().any(|text| text == label),
                        "{lang:?} {kind:?} missing inspector label {label:?} in {texts:?}"
                    );
                }

                if kind == IslandElementKind::Cover {
                    assert!(
                        !texts.iter().any(|text| text == s.island_font_size),
                        "{lang:?} Cover inspector must not show font size"
                    );
                }
                if kind == IslandElementKind::Progress {
                    assert!(
                        !texts.iter().any(|text| text == s.island_weight),
                        "{lang:?} Progress inspector must not show text weight"
                    );
                }
            }
        }
    }

    #[test]
    fn inspector_numeric_fields_update_rect_and_sanitize() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = test_app(&dir, Language::En);
        let s = strings(Language::En);
        app.set_island_enabled(true);
        app.island_ui.selected = Some(IslandElementKind::Title);
        let ctx = egui::Context::default();

        // Direct rect update helper clamps position and size inside the canvas.
        super::set_element_rect(
            &mut app.config.prefs.island,
            IslandElementKind::Title,
            IslandRect::new(-80.0, 5000.0, 4000.0, 1.0),
        );
        let canvas = app.config.prefs.island.canvas;
        let rect = app
            .config
            .prefs
            .island
            .elements
            .rect(IslandElementKind::Title);
        assert!(rect.x >= 0.0 && rect.y >= 0.0, "clamped pos {rect:?}");
        assert!(
            rect.x + rect.w <= canvas[0] + 0.01,
            "rect exceeds width: {rect:?}"
        );
        assert!(
            rect.y + rect.h <= canvas[1] + 0.01,
            "rect exceeds height: {rect:?}"
        );
        assert!(rect.w >= IslandElementKind::Title.min_size()[0]);
        assert!(rect.h >= IslandElementKind::Title.min_size()[1]);

        super::set_element_rect(
            &mut app.config.prefs.island,
            IslandElementKind::Title,
            IslandRect::new(canvas[0] + 50.0, -200.0, 2.0, 9000.0),
        );
        let rect = app
            .config
            .prefs
            .island
            .elements
            .rect(IslandElementKind::Title);
        assert!(rect.x >= 0.0 && rect.y >= 0.0);
        assert!(rect.x + rect.w <= canvas[0] + 0.01);
        assert!(rect.y + rect.h <= canvas[1] + 0.01);
        assert!(rect.w >= IslandElementKind::Title.min_size()[0]);
        assert!(rect.h >= IslandElementKind::Title.min_size()[1]);

        // Dragging the W DragValue in the rendered inspector updates prefs and marks dirty.
        app.config.prefs.island.elements.title.rect = IslandRect::new(20.0, 12.0, 200.0, 26.0);
        app.config.prefs.island.sanitize();
        app.island_ui.prefs_dirty_since = None;
        let output = render(&ctx, &mut app);
        let w_label = text_positions(&output, s.island_width);
        let pos = w_label[w_label.len() - 1] + egui::vec2(45.0, 0.0);
        output.drop_without_applying_deltas();
        let press = RawInput {
            events: vec![
                Event::PointerMoved(pos),
                Event::PointerButton {
                    pos,
                    button: PointerButton::Primary,
                    pressed: true,
                    modifiers: Modifiers::default(),
                },
            ],
            ..screen_input(1000.0, 2400.0)
        };
        run_section(&ctx, &mut app, press).drop_without_applying_deltas();
        for step in 1..=4 {
            let move_input = RawInput {
                events: vec![Event::PointerMoved(
                    pos + egui::vec2(20.0 * step as f32, 0.0),
                )],
                ..screen_input(1000.0, 2400.0)
            };
            run_section(&ctx, &mut app, move_input).drop_without_applying_deltas();
        }
        let release = RawInput {
            events: vec![Event::PointerButton {
                pos: pos + egui::vec2(80.0, 0.0),
                button: PointerButton::Primary,
                pressed: false,
                modifiers: Modifiers::default(),
            }],
            ..screen_input(1000.0, 2400.0)
        };
        run_section(&ctx, &mut app, release).drop_without_applying_deltas();
        let dragged = app
            .config
            .prefs
            .island
            .elements
            .rect(IslandElementKind::Title);
        assert_ne!(
            dragged.w, 200.0,
            "dragging W DragValue must edit rect width"
        );
        assert!(dragged.x + dragged.w <= canvas[0] + 0.01);
        assert!(dragged.y + dragged.h <= canvas[1] + 0.01);
        assert!(app.island_ui.prefs_dirty_since.is_some());

        // Also exercise element_rect_fields directly without input events.
        let mut standalone_prefs = app.config.prefs.island.clone();
        ctx.run_ui(screen_input(1000.0, 2400.0), |ui| {
            assert!(!super::element_rect_fields(
                ui,
                &mut standalone_prefs,
                IslandElementKind::Cover,
            ));
        })
        .drop_without_applying_deltas();

        // Changing time format to Remaining via radio updates prefs and marks dirty.
        app.island_ui.selected = Some(IslandElementKind::Time);
        app.config.prefs.island.elements.time.format = TimeFormat::ElapsedTotal;
        app.island_ui.prefs_dirty_since = None;
        let output = click_text(&ctx, &mut app, s.island_time_remaining);
        output.drop_without_applying_deltas();
        assert_eq!(
            app.config.prefs.island.elements.time.format,
            TimeFormat::Remaining
        );
        assert!(app.island_ui.prefs_dirty_since.is_some());
    }

    #[test]
    fn preset_empty_list_note_and_preset_load_switches_all_fields() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = test_app(&dir, Language::Es);
        let s = strings(Language::Es);
        app.set_island_enabled(true);
        let ctx = egui::Context::default();

        assert!(app.config.prefs.island.presets.is_empty());
        let output = render(&ctx, &mut app);
        assert!(
            rendered_texts(&output)
                .iter()
                .any(|text| text == s.island_preset_empty_list)
        );
        output.drop_without_applying_deltas();

        // Build a Vertical preset with custom background and title font size.
        let output = click_text(&ctx, &mut app, s.island_template_vertical);
        output.drop_without_applying_deltas();
        app.config.prefs.island.background.corner_radius = 33.0;
        app.config.prefs.island.background.color = [10, 20, 30, 200];
        app.config.prefs.island.elements.title.font_size = 21.0;
        app.config.prefs.island.sanitize();
        let saved_canvas = app.config.prefs.island.canvas;
        let saved_background = app.config.prefs.island.background.clone();
        let saved_elements = app.config.prefs.island.elements.clone();

        app.island_ui.preset_name = "Vertical mío".to_owned();
        let output = click_text(&ctx, &mut app, s.island_preset_save);
        output.drop_without_applying_deltas();
        assert_eq!(app.config.prefs.island.presets.len(), 1);
        let output = render(&ctx, &mut app);
        assert!(
            !rendered_texts(&output)
                .iter()
                .any(|text| text == s.island_preset_empty_list),
            "empty-list note must disappear once a preset exists"
        );
        output.drop_without_applying_deltas();

        // Switch to Horizontal and alter background so restoration is observable.
        let output = click_text(&ctx, &mut app, s.island_template_horizontal);
        output.drop_without_applying_deltas();
        assert_eq!(app.config.prefs.island.canvas, [440.0, 88.0]);
        app.config.prefs.island.background.color = [255, 0, 0, 255];
        assert_ne!(app.config.prefs.island.background, saved_background);

        // Select Title from the list, then load the saved preset.
        let output = click_text(&ctx, &mut app, s.island_element_title);
        output.drop_without_applying_deltas();
        assert_eq!(app.island_ui.selected, Some(IslandElementKind::Title));

        app.island_ui.prefs_dirty_since = None;
        let output = click_text(&ctx, &mut app, s.island_preset_load);
        let texts = rendered_texts(&output);
        output.drop_without_applying_deltas();
        assert_eq!(app.config.prefs.island.canvas, saved_canvas);
        assert_eq!(app.config.prefs.island.background, saved_background);
        assert_eq!(app.config.prefs.island.elements, saved_elements);
        assert!(app.island_ui.prefs_dirty_since.is_some());
        assert_eq!(app.island_ui.selected, Some(IslandElementKind::Title));
        assert!(texts.iter().any(|text| text == s.island_font_size));

        // Selecting another element from the list keeps inspector coherent.
        let output = click_text(&ctx, &mut app, s.island_element_controls);
        let texts = rendered_texts(&output);
        output.drop_without_applying_deltas();
        assert_eq!(app.island_ui.selected, Some(IslandElementKind::Controls));
        assert!(texts.iter().any(|text| text == s.island_icon_size));
        assert!(!texts.iter().any(|text| text == s.island_select_element));
    }

    #[test]
    fn duplicate_preset_save_requires_confirmation_before_overwriting() {
        for lang in [Language::Es, Language::En] {
            let dir = tempfile::tempdir().unwrap();
            let mut app = test_app(&dir, lang);
            let s = strings(lang);
            let ctx = egui::Context::default();

            // Save "Noche" from the Vertical template.
            let output = click_text(&ctx, &mut app, s.island_template_vertical);
            output.drop_without_applying_deltas();
            app.island_ui.preset_name = "Noche".to_owned();
            let output = click_text(&ctx, &mut app, s.island_preset_save);
            output.drop_without_applying_deltas();
            assert_eq!(app.config.prefs.island.presets.len(), 1);
            let original = app.config.prefs.island.presets[0].clone();
            assert_eq!(original.canvas, [280.0, 400.0]);

            // Saving with an existing name (trimmed match) asks first and does not overwrite.
            let output = click_text(&ctx, &mut app, s.island_template_square);
            output.drop_without_applying_deltas();
            app.island_ui.preset_name = "  Noche  ".to_owned();
            app.island_ui.prefs_dirty_since = None;
            let output = click_text(&ctx, &mut app, s.island_preset_save);
            let texts = rendered_texts(&output);
            output.drop_without_applying_deltas();
            assert_eq!(
                app.island_ui.preset_confirm,
                Some(PresetConfirm::Overwrite {
                    name: "Noche".to_owned()
                }),
                "{lang:?}"
            );
            assert_eq!(app.config.prefs.island.presets.len(), 1);
            assert_eq!(app.config.prefs.island.presets[0], original);
            assert!(texts.iter().any(|t| t == s.island_preset_overwrite_confirm));
            assert!(texts.iter().any(|t| t == s.island_preset_replace));
            assert!(texts.iter().any(|t| t == s.common_cancel));
            assert_eq!(app.island_ui.preset_error, None);
            assert!(app.island_ui.prefs_dirty_since.is_none());

            // Cancel leaves the original preset untouched and clears the confirmation.
            let output = click_text(&ctx, &mut app, s.common_cancel);
            output.drop_without_applying_deltas();
            assert_eq!(app.island_ui.preset_confirm, None);
            assert_eq!(app.config.prefs.island.presets.len(), 1);
            assert_eq!(app.config.prefs.island.presets[0], original);
            assert_eq!(app.island_ui.preset_name, "  Noche  ");
            let texts = rendered_texts(&render(&ctx, &mut app));
            assert!(!texts.iter().any(|t| t == s.island_preset_overwrite_confirm));

            // Escape dismisses the confirmation without touching the preset.
            let output = click_text(&ctx, &mut app, s.island_preset_save);
            output.drop_without_applying_deltas();
            assert!(app.island_ui.preset_confirm.is_some());
            press_escape(&ctx, &mut app);
            assert_eq!(app.island_ui.preset_confirm, None);
            assert_eq!(app.config.prefs.island.presets.len(), 1);
            assert_eq!(app.config.prefs.island.presets[0], original);

            // Saving under a new name works directly after cancelling.
            app.island_ui.preset_name = "Día".to_owned();
            let output = click_text(&ctx, &mut app, s.island_preset_save);
            output.drop_without_applying_deltas();
            assert_eq!(app.island_ui.preset_confirm, None);
            assert_eq!(app.config.prefs.island.presets.len(), 2);
            assert_eq!(app.config.prefs.island.presets[1].name, "Día");
            assert!(app.island_ui.preset_name.is_empty());

            // Confirming replaces the existing preset in place and keeps the list length.
            app.config.prefs.island.canvas = [300.0, 300.0];
            app.island_ui.preset_name = "Noche".to_owned();
            app.island_ui.prefs_dirty_since = None;
            let output = click_text(&ctx, &mut app, s.island_preset_save);
            output.drop_without_applying_deltas();
            assert!(app.island_ui.preset_confirm.is_some());
            let output = click_text(&ctx, &mut app, s.island_preset_replace);
            output.drop_without_applying_deltas();
            assert_eq!(app.island_ui.preset_confirm, None);
            assert_eq!(app.config.prefs.island.presets.len(), 2);
            assert_eq!(app.config.prefs.island.presets[0].name, "Noche");
            assert_eq!(app.config.prefs.island.presets[0].canvas, [300.0, 300.0]);
            assert_ne!(app.config.prefs.island.presets[0], original);
            assert!(app.island_ui.preset_name.is_empty());
            assert_eq!(app.island_ui.preset_error, None);
            assert!(app.island_ui.prefs_dirty_since.is_some());
            let texts = rendered_texts(&render(&ctx, &mut app));
            assert!(!texts.iter().any(|t| t == s.island_preset_overwrite_confirm));
        }
    }

    #[test]
    fn deleting_preset_requires_confirmation_and_guards_stale_index() {
        for lang in [Language::Es, Language::En] {
            let dir = tempfile::tempdir().unwrap();
            let mut app = test_app(&dir, lang);
            let s = strings(lang);
            let ctx = egui::Context::default();

            for name in ["Uno", "Dos"] {
                app.island_ui.preset_name = name.to_owned();
                let output = click_text(&ctx, &mut app, s.island_preset_save);
                output.drop_without_applying_deltas();
            }
            assert_eq!(app.config.prefs.island.presets.len(), 2);

            // Clicking Delete only requests confirmation; the preset is still there.
            app.island_ui.prefs_dirty_since = None;
            let output = click_text(&ctx, &mut app, s.island_preset_delete);
            let texts = rendered_texts(&output);
            output.drop_without_applying_deltas();
            assert_eq!(
                app.island_ui.preset_confirm,
                Some(PresetConfirm::Delete {
                    index: 0,
                    name: "Uno".to_owned()
                }),
                "{lang:?}"
            );
            assert_eq!(app.config.prefs.island.presets.len(), 2);
            assert_eq!(app.config.prefs.island.presets[0].name, "Uno");
            let message = s.island_preset_delete_confirm.replace("{name}", "Uno");
            assert!(texts.iter().any(|t| t == &message));
            assert!(
                texts
                    .iter()
                    .any(|t| t == s.island_preset_delete_confirm_yes)
            );
            assert!(texts.iter().any(|t| t == s.common_cancel));
            assert!(app.island_ui.prefs_dirty_since.is_none());

            // Cancel keeps the preset.
            let output = click_text(&ctx, &mut app, s.common_cancel);
            output.drop_without_applying_deltas();
            assert_eq!(app.island_ui.preset_confirm, None);
            assert_eq!(app.config.prefs.island.presets.len(), 2);
            let texts = rendered_texts(&render(&ctx, &mut app));
            assert!(
                !texts
                    .iter()
                    .any(|t| t == s.island_preset_delete_confirm_yes)
            );

            // Escape dismisses the confirmation without deleting.
            let output = click_text(&ctx, &mut app, s.island_preset_delete);
            output.drop_without_applying_deltas();
            assert!(app.island_ui.preset_confirm.is_some());
            press_escape(&ctx, &mut app);
            assert_eq!(app.island_ui.preset_confirm, None);
            assert_eq!(app.config.prefs.island.presets.len(), 2);

            // A stale pending index/name does nothing if the list changed meanwhile.
            let output = click_text(&ctx, &mut app, s.island_preset_delete);
            output.drop_without_applying_deltas();
            assert_eq!(
                app.island_ui.preset_confirm,
                Some(PresetConfirm::Delete {
                    index: 0,
                    name: "Uno".to_owned()
                })
            );
            assert!(app.config.prefs.island.delete_preset(0));
            app.island_ui.prefs_dirty_since = None;
            let output = click_text(&ctx, &mut app, s.island_preset_delete_confirm_yes);
            output.drop_without_applying_deltas();
            assert_eq!(app.island_ui.preset_confirm, None);
            assert_eq!(app.config.prefs.island.presets.len(), 1);
            assert_eq!(app.config.prefs.island.presets[0].name, "Dos");
            assert!(app.island_ui.prefs_dirty_since.is_none());

            // Confirming deletes the preset and marks island prefs dirty.
            let output = click_text(&ctx, &mut app, s.island_preset_delete);
            output.drop_without_applying_deltas();
            assert!(app.island_ui.preset_confirm.is_some());
            let output = click_text(&ctx, &mut app, s.island_preset_delete_confirm_yes);
            output.drop_without_applying_deltas();
            assert_eq!(app.island_ui.preset_confirm, None);
            assert!(app.config.prefs.island.presets.is_empty());
            assert!(app.island_ui.prefs_dirty_since.is_some());
        }
    }
}
