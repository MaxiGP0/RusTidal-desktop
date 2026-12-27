//! Settings section for the dynamic island overlay (Task 4 basic controls).
//!
//! Every visible label, button, tooltip, placeholder and message comes from
//! [`crate::i18n::Strings`]. Edits sanitize `Prefs.island` and schedule a
//! debounced write through [`App::mark_island_prefs_dirty`].

use eframe::egui::{self, RichText};

use crate::app::App;
use crate::i18n::Strings;
use crate::island::{ISLAND_MAX_CANVAS, ISLAND_MIN_CANVAS, IslandElementKind, PresetError};
use crate::ui::controls::{self, ButtonVariant};
use crate::ui::{settings, theme};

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

/// Renders the «Isla dinámica» section inside Ajustes.
pub fn show_section(ui: &mut egui::Ui, app: &mut App, s: &'static Strings) {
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
            let name = app.island_ui.preset_name.clone();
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
            if load && app.config.prefs.island.load_preset(index) {
                app.config.prefs.island.sanitize();
                app.island_ui.preset_error = None;
                app.mark_island_prefs_dirty();
            }
            if delete && app.config.prefs.island.delete_preset(index) {
                app.config.prefs.island.sanitize();
                app.island_ui.preset_error = None;
                app.mark_island_prefs_dirty();
            }
        }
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
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 10.0;
            for kind in IslandElementKind::ALL {
                let mut visible = app.config.prefs.island.elements.visible(kind);
                if controls::checkbox(ui, &mut visible, element_label(kind, s))
                    .on_hover_text(s.island_show_element)
                    .changed()
                {
                    *app.config.prefs.island.elements.visible_mut(kind) = visible;
                    app.config.prefs.island.sanitize();
                    app.mark_island_prefs_dirty();
                }
            }
        });
    });
}

#[cfg(test)]
mod tests {
    use super::show_section;
    use crate::api::ApiHandle;
    use crate::app::{App, LoginUiState};
    use crate::config::{self, APP_DIR, Config, ConfigWriter, Paths};
    use crate::i18n::{Language, strings};
    use crate::island::{IslandElementKind, PresetError};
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
        run_section(ctx, app, screen_input(900.0, 1600.0)).drop_without_applying_deltas();
        run_section(ctx, app, screen_input(900.0, 1600.0))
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
            ..screen_input(900.0, 1600.0)
        };
        run_section(ctx, app, press).drop_without_applying_deltas();
        let release = RawInput {
            events: vec![Event::PointerButton {
                pos,
                button: PointerButton::Primary,
                pressed: false,
                modifiers: Modifiers::default(),
            }],
            ..screen_input(900.0, 1600.0)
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

        // Delete removes the saved preset.
        let output = click_text(&ctx, &mut app, s.island_preset_delete);
        output.drop_without_applying_deltas();
        assert!(app.config.prefs.island.presets.is_empty());
        assert!(rendered_texts(&render(&ctx, &mut app)).len() > 0);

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
}
