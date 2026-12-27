//! UI state and canvas renderer for the floating dynamic island overlay.
//!
//! [`IslandUiState`] holds only in-memory runtime state (never persisted in
//! `Prefs`): edit mode, current selection, viewport bookkeeping, and the
//! debounce timer for island preference writes. [`show_ui`] paints the island
//! canvas into an existing `egui::Ui` without creating any viewport/window.

use std::time::{Duration, Instant};

use eframe::egui::{self, Align, Align2, Color32, Label, Layout, Pos2, RichText, Stroke};

use crate::app::{App, PlaybackStatus};
use crate::covers::CoverSize;
use crate::i18n::{self, Strings};
use crate::island::{
    BadgeElement, CoverElement, IslandElementKind, IslandPrefs, IslandRect, PresetError, TextAlign,
    TextElement, TextWeight, TimeElement, format_time_value,
};
use crate::queue::QueueTrack;
use crate::ui::{theme, widgets};

/// Converts unmultiplied sRGBA bytes from `IslandPrefs` into an egui `Color32`.
pub(crate) fn color32(rgba: [u8; 4]) -> Color32 {
    Color32::from_rgba_unmultiplied(rgba[0], rgba[1], rgba[2], rgba[3])
}

/// Maps an `IslandRect` in canvas-local logical points to an egui `Rect`.
pub(crate) fn egui_rect(rect: IslandRect) -> egui::Rect {
    egui::Rect::from_min_size(
        Pos2::new(rect.x, rect.y),
        egui::vec2(rect.w.max(0.0), rect.h.max(0.0)),
    )
}

/// Runs `add` in a child scope positioned at `rect` (absolute canvas
/// coordinates), with `max_rect` and clip restricted to `rect` intersected with
/// the parent's clip rect. Returns the closure's return value.
pub(crate) fn with_element_rect<R>(
    ui: &mut egui::Ui,
    rect: IslandRect,
    add: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    let rect = egui_rect(rect);
    ui.scope_builder(egui::UiBuilder::new().max_rect(rect), |ui| {
        let intersection = rect.intersect(ui.clip_rect());
        ui.set_clip_rect(intersection);
        add(ui)
    })
    .inner
}

fn horizontal_align(align: TextAlign) -> Align {
    match align {
        TextAlign::Left => Align::Min,
        TextAlign::Center => Align::Center,
        TextAlign::Right => Align::Max,
    }
}

/// Renders the static dynamic-island canvas (background, cover, title, artist,
/// album, time and quality badge) plus the reserved Task 6 element hooks.
///
/// Does not create or manage viewports; callers provide a transparent surface.
// Wired into the island viewport by Task 7.
#[allow(dead_code)]
pub(crate) fn show_ui(ui: &mut egui::Ui, app: &mut App) {
    let prefs = app.config.prefs.island.clone();
    let s = i18n::strings(app.lang);
    let editing = app.island_ui.editing;
    let track = app
        .playback
        .track
        .clone()
        .or_else(|| app.queue.current().cloned());

    ui.set_min_size(egui::vec2(
        prefs.canvas[0].max(0.0),
        prefs.canvas[1].max(0.0),
    ));

    // 1. Background surface (and its optional configurable hairline border).
    let bg_rect = IslandRect::new(0.0, 0.0, prefs.canvas[0], prefs.canvas[1]);
    let egui_bg = egui_rect(bg_rect);
    let radius = prefs.background.corner_radius.max(0.0);
    ui.painter()
        .rect_filled(egui_bg, radius, color32(prefs.background.color));
    if prefs.background.border_width > 0.0 && prefs.background.border_color[3] > 0 {
        ui.painter().rect_stroke(
            egui_bg,
            radius,
            Stroke::new(
                prefs.background.border_width,
                color32(prefs.background.border_color),
            ),
            egui::StrokeKind::Inside,
        );
    }

    // 2. Cover (square side centered inside its element rect).
    if prefs.elements.cover.visible {
        show_cover(ui, app, &prefs.elements.cover, track.as_ref());
    }

    // 3. Progress (reserved for Task 6).
    show_progress(ui, app, &prefs, track.as_ref());

    // 4. Static text fields: title, artist, album.
    let elements = &prefs.elements;
    let title_value = track.as_ref().map(|t| t.title.as_str());
    let artist_value = track.as_ref().map(|t| {
        if t.artists.trim().is_empty() {
            t.artist.as_str()
        } else {
            t.artists.as_str()
        }
    });
    let album_value = track.as_ref().map(|t| t.album.as_str());

    show_text_element(
        ui,
        &elements.title,
        title_value,
        editing,
        Some(s.island_idle),
        s.island_element_title,
    );
    show_text_element(
        ui,
        &elements.artist,
        artist_value,
        editing,
        None,
        s.island_element_artist,
    );
    show_text_element(
        ui,
        &elements.album,
        album_value,
        editing,
        None,
        s.island_element_album,
    );

    // 5. Time.
    let time_text = if track.is_some() {
        let duration = if app.playback.duration.is_finite() && app.playback.duration > 0.0 {
            app.playback.duration
        } else {
            track.as_ref().map_or(0.0, |t| f64::from(t.duration))
        };
        format_time_value(app.current_position(), duration, elements.time.format)
    } else {
        format_time_value(0.0, 0.0, elements.time.format)
    };
    show_time_element(ui, &elements.time, &time_text, editing, s);

    // 6. Quality badge.
    show_quality(ui, &elements.quality, track.as_ref(), editing, s);

    // 7–8. Lyrics and playback controls (reserved for Task 6).
    show_lyrics(ui, app, &prefs, track.as_ref());
    show_controls(ui, app, &prefs);

    // Live position updates while playing and any time-driven element is visible.
    let playing = app.playback.status == PlaybackStatus::Playing;
    if playing && (elements.time.visible || elements.progress.visible || elements.lyrics.visible) {
        ui.ctx().request_repaint_after(Duration::from_millis(250));
    }
}

fn show_cover(ui: &mut egui::Ui, app: &mut App, el: &CoverElement, track: Option<&QueueTrack>) {
    let side = el.rect.w.min(el.rect.h).max(0.0);
    let inner = IslandRect::new(
        el.rect.x + (el.rect.w - side) * 0.5,
        el.rect.y + (el.rect.h - side) * 0.5,
        side,
        side,
    );
    let cover = track.and_then(|t| t.cover.as_deref());
    with_element_rect(ui, inner, |ui| {
        widgets::show_cover(ui, app, cover, CoverSize::Large, side, el.corner_radius);
    });
}

fn paint_label(ui: &mut egui::Ui, el: &TextElement, text: String, ghost: bool) {
    let font = match el.weight {
        TextWeight::Regular => theme::regular(el.font_size),
        TextWeight::Semibold => theme::semibold(el.font_size),
    };
    let color = if ghost {
        theme::TEXT_MUTED
    } else {
        color32(el.color)
    };
    with_element_rect(ui, el.rect, |ui| {
        ui.with_layout(Layout::top_down(horizontal_align(el.align)), |ui| {
            let mut label =
                Label::new(RichText::new(text).font(font).color(color)).selectable(false);
            if el.wrap {
                label = label.wrap();
            } else {
                label = label.truncate();
            }
            ui.add(label);
        });
    });
}

fn show_text_element(
    ui: &mut egui::Ui,
    el: &TextElement,
    value: Option<&str>,
    editing: bool,
    idle_normal: Option<&str>,
    element_label: &str,
) {
    if !el.visible {
        if editing {
            paint_label(ui, el, element_label.to_owned(), true);
        }
        return;
    }
    let (text, ghost) = match value {
        Some(v) if !v.trim().is_empty() => (v.to_owned(), false),
        Some(_) if editing => (element_label.to_owned(), true),
        Some(_) => (String::new(), false),
        None if editing => (element_label.to_owned(), true),
        None => (idle_normal.unwrap_or("").to_owned(), false),
    };
    if text.is_empty() {
        return;
    }
    paint_label(ui, el, text, ghost);
}

fn show_time_element(
    ui: &mut egui::Ui,
    el: &TimeElement,
    text: &str,
    editing: bool,
    s: &'static Strings,
) {
    if !el.visible {
        if editing {
            paint_label(
                ui,
                &el_as_text_placeholder(el),
                s.island_element_time.to_owned(),
                true,
            );
        }
        return;
    }
    if text.is_empty() {
        return;
    }
    with_element_rect(ui, el.rect, |ui| {
        ui.with_layout(Layout::top_down(horizontal_align(el.align)), |ui| {
            ui.add(
                Label::new(
                    RichText::new(text)
                        .font(theme::regular(el.font_size))
                        .color(color32(el.color)),
                )
                .truncate()
                .selectable(false),
            );
        });
    });
}

fn el_as_text_placeholder(el: &TimeElement) -> TextElement {
    TextElement {
        visible: true,
        rect: el.rect,
        font_size: el.font_size,
        weight: TextWeight::Regular,
        color: el.color,
        align: el.align,
        wrap: false,
    }
}

fn show_quality(
    ui: &mut egui::Ui,
    el: &BadgeElement,
    track: Option<&QueueTrack>,
    editing: bool,
    s: &'static Strings,
) {
    if !el.visible && !editing {
        return;
    }
    let badge = track
        .and_then(|t| t.quality_badge.as_deref())
        .map(str::trim)
        .filter(|b| !b.is_empty());
    let (text, ghost) = match badge {
        Some(b) if el.visible => (b.to_owned(), false),
        _ if editing => (s.island_placeholder_quality.to_owned(), true),
        _ => return,
    };
    with_element_rect(ui, el.rect, |ui| {
        let rect = ui.max_rect();
        let fill = if ghost {
            color32(el.bg_color).gamma_multiply(0.45)
        } else {
            color32(el.bg_color)
        };
        ui.painter().rect_filled(rect, el.radius.max(0.0), fill);
        ui.painter().text(
            rect.center(),
            Align2::CENTER_CENTER,
            text,
            theme::semibold(el.font_size),
            color32(el.text_color),
        );
    });
}

// Reserved hooks implemented in Task 6; called in the fixed paint order.
fn show_progress(
    _ui: &mut egui::Ui,
    _app: &mut App,
    _prefs: &IslandPrefs,
    _track: Option<&QueueTrack>,
) {
}

fn show_lyrics(
    _ui: &mut egui::Ui,
    _app: &mut App,
    _prefs: &IslandPrefs,
    _track: Option<&QueueTrack>,
) {
}

fn show_controls(_ui: &mut egui::Ui, _app: &mut App, _prefs: &IslandPrefs) {}

/// Runtime UI state of the dynamic island (not serialized).
#[derive(Default)]
pub struct IslandUiState {
    pub editing: bool,
    pub selected: Option<IslandElementKind>,
    pub viewport_open: bool,
    pub last_inner_size: Option<[f32; 2]>,
    pub last_mouse_passthrough: Option<bool>,
    pub prefs_dirty_since: Option<Instant>,
    pub preset_name: String,
    pub preset_error: Option<PresetError>,
}

#[cfg(test)]
mod tests {
    use super::{IslandElementKind, show_ui};
    use eframe::egui::{self, Color32, Pos2, Rect, Shape};

    use crate::app::{App, LoginUiState};
    use crate::config::{APP_DIR, Config, ConfigWriter, Paths, RepeatMode};
    use crate::i18n::{Language, strings};
    use crate::island::{IslandRect, IslandTemplate, TimeFormat, format_time_value};
    use crate::queue::{Queue, QueueTrack};

    fn test_app(dir: &tempfile::TempDir) -> App {
        let paths = Paths::at(
            dir.path().join("roaming").join(APP_DIR),
            dir.path().join("local").join(APP_DIR),
        );
        let (cmds, _cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (_event_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let writer = ConfigWriter::spawn(paths.clone());
        App::new_for_tests(
            paths,
            Config::default(),
            Language::En,
            crate::api::ApiHandle { cmds },
            api_rx,
            writer,
            LoginUiState::Idle,
        )
    }

    fn seed_track(
        app: &mut App,
        title: &str,
        artist: &str,
        album: &str,
        duration: u32,
        quality: Option<&str>,
    ) -> QueueTrack {
        let track = QueueTrack {
            id: 9001,
            title: title.to_owned(),
            artists: artist.to_owned(),
            artist: artist.to_owned(),
            album: album.to_owned(),
            duration,
            quality_badge: quality.map(str::to_owned),
            ..QueueTrack::default()
        };
        app.queue.play_now(std::slice::from_ref(&track), 0);
        app.playback.track = Some(track.clone());
        app.playback.duration = f64::from(duration);
        app.playback.position_base = 0.0;
        app.playback.position_at = None;
        track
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

    fn collect_text_bounds(
        shapes: &[egui::epaint::ClippedShape],
        intersect_clip: bool,
        out: &mut Vec<Rect>,
    ) {
        fn walk(shape: &Shape, clip: Rect, intersect_clip: bool, out: &mut Vec<Rect>) {
            match shape {
                Shape::Text(text) => {
                    let galley_rect = text.galley.rect.translate(text.pos.to_vec2());
                    out.push(if intersect_clip {
                        galley_rect.intersect(clip)
                    } else {
                        galley_rect
                    });
                }
                Shape::Vec(shapes) => {
                    for shape in shapes {
                        walk(shape, clip, intersect_clip, out);
                    }
                }
                _ => {}
            }
        }
        for clipped in shapes {
            walk(&clipped.shape, clipped.clip_rect, intersect_clip, out);
        }
    }

    fn has_background_rect(
        shapes: &[egui::epaint::ClippedShape],
        w: f32,
        h: f32,
        fill: Color32,
    ) -> bool {
        fn walk(shape: &Shape, w: f32, h: f32, fill: Color32) -> bool {
            match shape {
                Shape::Rect(rect) => {
                    (rect.rect.width() - w).abs() < 0.5
                        && (rect.rect.height() - h).abs() < 0.5
                        && rect.fill == fill
                }
                Shape::Vec(shapes) => shapes.iter().any(|s| walk(s, w, h, fill)),
                _ => false,
            }
        }
        shapes.iter().any(|c| walk(&c.shape, w, h, fill))
    }

    fn render_island(app: &mut App, size: [f32; 2]) -> (Vec<String>, egui::FullOutput) {
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(
                Pos2::ZERO,
                egui::vec2(size[0], size[1]),
            )),
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ui| {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE.fill(Color32::TRANSPARENT))
                .show(ui, |ui| show_ui(ui, app));
        });
        // Texture deltas are irrelevant for headless assertions; drop them up
        // front so a failed assertion never triggers a destructor panic.
        output.textures_delta.clear();
        let texts = rendered_texts(&output);
        (texts, output)
    }

    #[test]
    fn island_renders_background_and_static_fields_from_current_track() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = test_app(&dir);
        app.config.prefs.island.enabled = true;
        app.config
            .prefs
            .island
            .apply_template(IslandTemplate::Vertical);
        app.config.prefs.island.elements.album.visible = true;
        seed_track(
            &mut app,
            "Canción Ñandú",
            "Milo J",
            "La Vida Era Más Corta",
            180,
            None,
        );
        app.playback.position_base = 65.2;
        app.playback.position_at = None;

        let (texts, output) = render_island(&mut app, [280.0, 400.0]);
        for expected in [
            "Canción Ñandú",
            "Milo J",
            "La Vida Era Más Corta",
            "1:05 / 3:00",
        ] {
            assert!(
                texts.iter().any(|t| t == expected),
                "missing {expected:?} in {texts:?}"
            );
        }
        assert_eq!(
            format_time_value(65.2, 180.0, TimeFormat::ElapsedTotal),
            "1:05 / 3:00"
        );
        let bg_fill = super::color32(app.config.prefs.island.background.color);
        assert!(
            has_background_rect(&output.shapes, 280.0, 400.0, bg_fill),
            "background 280x400 Shape::Rect not found"
        );
        output.drop_without_applying_deltas();
    }

    #[test]
    fn island_renders_idle_placeholders_without_track() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = test_app(&dir);
        app.config.prefs.island.enabled = true;
        app.config.prefs.island.elements.lyrics.visible = true;
        app.config.prefs.island.elements.controls.visible = true;
        assert!(app.queue.is_empty());
        assert!(app.playback.track.is_none());

        let s = strings(app.lang);
        let canvas = app.config.prefs.island.canvas;
        let (texts, output) = render_island(&mut app, canvas);
        assert!(texts.iter().any(|t| t == s.island_idle), "texts: {texts:?}");
        assert!(texts.iter().any(|t| t == "Nothing playing"));
        assert!(texts.iter().any(|t| t == "0:00 / 0:00"));
        output.drop_without_applying_deltas();

        app.lang = Language::Es;
        let (texts_es, output_es) = render_island(&mut app, canvas);
        assert!(texts_es.iter().any(|t| t == "Sin reproducción"));
        output_es.drop_without_applying_deltas();
    }

    #[test]
    fn island_hides_invisible_elements_and_renders_ghosts_only_in_edit_mode() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = test_app(&dir);
        app.config
            .prefs
            .island
            .apply_template(IslandTemplate::Horizontal);
        app.config.prefs.island.elements.album.visible = false;
        app.config.prefs.island.elements.album.rect = IslandRect::new(90.0, 54.0, 200.0, 18.0);
        seed_track(&mut app, "Track", "Artist", "Álbum Secreto", 120, None);
        let s = strings(app.lang);

        let canvas = app.config.prefs.island.canvas;
        let (normal_texts, normal_out) = render_island(&mut app, canvas);
        assert!(!normal_texts.iter().any(|t| t == "Álbum Secreto"));
        assert!(!normal_texts.iter().any(|t| t == s.island_element_album));
        normal_out.drop_without_applying_deltas();

        // Also without any track, the localized ghost appears in edit mode only.
        app.queue = Queue::new(false, RepeatMode::Off);
        app.playback.track = None;
        let (idle_normal, idle_normal_out) = render_island(&mut app, canvas);
        assert!(!idle_normal.iter().any(|t| t == s.island_element_album));
        idle_normal_out.drop_without_applying_deltas();

        app.island_ui.editing = true;
        let (edit_texts, edit_out) = render_island(&mut app, canvas);
        assert!(
            edit_texts.iter().any(|t| t == s.island_element_album),
            "ghost album missing in {edit_texts:?}"
        );
        edit_out.drop_without_applying_deltas();
    }

    #[test]
    fn island_long_texts_stay_within_rect_and_do_not_panic() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = test_app(&dir);
        app.config.prefs.island.enabled = true;
        app.config
            .prefs
            .island
            .apply_template(IslandTemplate::Vertical);
        let title_text: String = std::iter::repeat_n('a', 199)
            .chain(std::iter::once('ñ'))
            .collect();
        assert_eq!(title_text.chars().count(), 200);
        let artist_text = "Björk 🎶🎧 Sørina — Señor Ñandú 🎤✨";
        seed_track(&mut app, &title_text, artist_text, "Álbum", 180, None);
        let elements = &app.config.prefs.island.elements;
        let allowed_rects = [
            elements.cover.rect,
            elements.title.rect,
            elements.artist.rect,
            elements.time.rect,
        ];
        let element_bounds: Vec<Rect> = allowed_rects
            .iter()
            .map(|r| super::egui_rect(*r).expand(2.0))
            .collect();
        let title_bounds = super::egui_rect(elements.title.rect).expand(2.0);
        let artist_bounds = super::egui_rect(elements.artist.rect).expand(2.0);

        for wrap in [false, true] {
            app.config.prefs.island.elements.title.wrap = wrap;
            app.config.prefs.island.elements.artist.wrap = wrap;
            let (_texts, output) = render_island(&mut app, [280.0, 400.0]);
            let mut bounds = Vec::new();
            collect_text_bounds(&output.shapes, wrap, &mut bounds);
            assert!(
                bounds.len() >= 4,
                "expected text shapes (wrap={wrap}): {bounds:?}"
            );
            let canvas_bounds =
                Rect::from_min_size(Pos2::ZERO, egui::vec2(280.0, 400.0)).expand(2.0);
            for rect in &bounds {
                assert!(
                    canvas_bounds.contains_rect(*rect),
                    "text bounds {rect:?} outside canvas (wrap={wrap})"
                );
            }
            if !wrap {
                for rect in &bounds {
                    assert!(
                        element_bounds.iter().any(|eb| eb.contains_rect(*rect)),
                        "text bounds {rect:?} outside all element rects + 2px: {element_bounds:?}"
                    );
                }
                assert!(bounds.iter().any(|r| title_bounds.contains_rect(*r)));
                assert!(bounds.iter().any(|r| artist_bounds.contains_rect(*r)));
            }
            output.drop_without_applying_deltas();
        }
    }

    #[test]
    fn island_quality_badge_renders_when_visible_and_present() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = test_app(&dir);
        app.config.prefs.island.enabled = true;
        app.config
            .prefs
            .island
            .apply_template(IslandTemplate::Vertical);
        app.config.prefs.island.elements.quality.visible = true;
        seed_track(&mut app, "Track", "Artist", "Album", 180, Some("MAX"));

        let (texts, output) = render_island(&mut app, [280.0, 400.0]);
        assert!(texts.iter().any(|t| t == "MAX"), "texts: {texts:?}");
        output.drop_without_applying_deltas();

        // Invisible badge in normal mode does not paint MAX.
        app.config.prefs.island.elements.quality.visible = false;
        let (hidden_texts, hidden_out) = render_island(&mut app, [280.0, 400.0]);
        assert!(!hidden_texts.iter().any(|t| t == "MAX"));
        hidden_out.drop_without_applying_deltas();

        // Editing without a track shows the localized sample placeholder.
        app.config.prefs.island.elements.quality.visible = true;
        app.queue = Queue::new(false, RepeatMode::Off);
        app.playback.track = None;
        app.island_ui.editing = true;
        app.island_ui.selected = Some(IslandElementKind::Quality);
        let s = strings(app.lang);
        let (ghost_texts, ghost_out) = render_island(&mut app, [280.0, 400.0]);
        assert!(
            ghost_texts
                .iter()
                .any(|t| t == s.island_placeholder_quality)
        );
        ghost_out.drop_without_applying_deltas();
    }
}
