//! UI state and canvas renderer for the floating dynamic island overlay.
//!
//! [`IslandUiState`] holds only in-memory runtime state (never persisted in
//! `Prefs`): edit mode, current selection, viewport bookkeeping, and the
//! debounce timer for island preference writes. [`show_ui`] paints the island
//! canvas into an existing `egui::Ui` without creating any viewport/window.

use std::time::{Duration, Instant};

use eframe::egui::{self, Align, Align2, Color32, Label, Layout, Pos2, RichText, Stroke};

use crate::app::{App, LyricsState, PlaybackStatus};
use crate::covers::CoverSize;
use crate::i18n::{self, Strings};
use crate::island::{
    BadgeElement, CoverElement, IslandElementKind, IslandPrefs, IslandRect, PresetError,
    ResizeCorner, TextAlign, TextElement, TextWeight, TimeElement, clamp_canvas_size,
    control_button_rects, corner_handles, default_window_position, dragged_window_position,
    format_time_value, lyric_display_lines, progress_fraction, recover_window_position,
    seek_target,
};
#[cfg(target_os = "windows")]
use crate::island_native;
use crate::queue::QueueTrack;
use crate::ui::island_settings::element_label;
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

/// Renders the dynamic-island canvas (background, cover, progress, title,
/// artist, album, time, quality badge, lyrics and playback controls).
///
/// Does not create or manage viewports; callers provide a transparent surface.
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

    // 3. Progress.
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

    // 7–8. Lyrics and playback controls.
    show_lyrics(ui, app, &prefs, track.as_ref());
    show_controls(ui, app, &prefs);

    // 9. Freeform live edit overlay (outlines, ghosts, selection, handles).
    if editing {
        show_edit_overlay(ui, app, s);
    } else {
        app.island_ui.drag = None;
        if app.island_ui.canvas_resize.take().is_some() {
            end_canvas_resize_capture();
        }
    }

    // 10. Whole-window dragging from non-interactive areas.
    update_window_drag(ui, app, &prefs, editing);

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

/// Interactive element controls only respond outside edit mode and when the
/// island does not pass clicks through to the window underneath.
fn interactive(prefs: &IslandPrefs, editing: bool) -> bool {
    !editing && !prefs.click_through
}

fn show_progress(
    ui: &mut egui::Ui,
    app: &mut App,
    prefs: &IslandPrefs,
    track: Option<&QueueTrack>,
) {
    let el = &prefs.elements.progress;
    if !el.visible {
        return;
    }
    let rect = egui_rect(el.rect);
    if rect.width() <= 0.0 || rect.height() <= 0.0 {
        return;
    }

    // Same fallback as the time element: until mpv reports its duration, use
    // the known track metadata so the bar is not inert for the first moments.
    let playback_duration = app.playback.duration;
    let duration = if playback_duration.is_finite() && playback_duration > 0.0 {
        playback_duration
    } else {
        track.map_or(0.0, |t| f64::from(t.duration))
    };
    // Compute the raw position against the fallback duration too: App's
    // current_position() clamps to playback.duration, which is still 0 until
    // mpv reports it, so the bar would remain empty for those first frames.
    let elapsed = if app.playback.status == PlaybackStatus::Playing {
        let since = app
            .playback
            .position_at
            .map(|at| at.elapsed().as_secs_f64())
            .unwrap_or(0.0);
        app.playback.position_base + since
    } else {
        app.playback.position_base
    };
    let fraction = progress_fraction(elapsed, duration);
    let radius = el.radius.clamp(0.0, rect.height() * 0.5);
    ui.painter()
        .rect_filled(rect, radius, color32(el.track_color));
    if fraction > 0.0 {
        let fill = egui::Rect::from_min_max(
            rect.min,
            Pos2::new(rect.left() + rect.width() * fraction, rect.bottom()),
        );
        ui.painter()
            .rect_filled(fill, radius.min(fill.width() * 0.5), color32(el.fill_color));
    }

    if interactive(prefs, app.island_ui.editing) && el.seek_on_click {
        let response = ui.interact(
            rect,
            ui.scope_id().with("island_progress"),
            egui::Sense::click_and_drag(),
        );
        if (response.clicked() || response.dragged())
            && playback_duration.is_finite()
            && playback_duration > 0.0
            && let Some(pos) = response
                .interact_pointer_pos()
                .or_else(|| ui.input(|i| i.pointer.interact_pos()))
        {
            let local = ((pos.x - rect.left()) / rect.width()).clamp(0.0, 1.0);
            app.seek_to(seek_target(local, playback_duration));
        }
    }
}

fn show_lyrics(ui: &mut egui::Ui, app: &mut App, prefs: &IslandPrefs, track: Option<&QueueTrack>) {
    let el = &prefs.elements.lyrics;
    let editing = app.island_ui.editing;

    // Request before borrowing `app.lyrics` for rendering; the request moves
    // the state to `Loading` (and `request_lyrics_for_current` also dedups by
    // track id), so subsequent frames never re-send the same request. Gate on
    // the queue too: when the queue is empty (e.g. only `playback.track` left
    // from a cleared queue) the callee only clears lyrics state, which would
    // otherwise re-run every frame.
    if el.visible
        && track.is_some()
        && app.queue.current().is_some()
        && matches!(app.lyrics, LyricsState::Empty)
    {
        app.request_lyrics_for_current();
    }

    let position = app.current_position();
    let lines = if el.visible {
        match &app.lyrics {
            LyricsState::Loaded { lyrics, .. } => {
                lyric_display_lines(lyrics, position, el.max_lines)
            }
            _ => Vec::new(),
        }
    } else {
        Vec::new()
    };

    if el.visible && !lines.is_empty() {
        with_element_rect(ui, el.rect, |ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            ui.with_layout(Layout::top_down(horizontal_align(el.align)), |ui| {
                for line in &lines {
                    let font = if line.active {
                        match el.weight_active {
                            TextWeight::Semibold => theme::semibold(el.font_size),
                            TextWeight::Regular => theme::regular(el.font_size),
                        }
                    } else {
                        theme::regular(el.font_size)
                    };
                    let color = if line.active {
                        color32(el.active_color)
                    } else {
                        color32(el.inactive_color)
                    };
                    ui.add(
                        Label::new(RichText::new(&line.text).font(font).color(color))
                            .halign(horizontal_align(el.align))
                            .wrap()
                            .selectable(false),
                    );
                }
            });
        });
        return;
    }

    if editing {
        let s = i18n::strings(app.lang);
        with_element_rect(ui, el.rect, |ui| {
            ui.with_layout(Layout::top_down(horizontal_align(el.align)), |ui| {
                ui.add(
                    Label::new(
                        RichText::new(s.island_element_lyrics)
                            .font(theme::regular(el.font_size))
                            .color(theme::TEXT_MUTED),
                    )
                    .halign(horizontal_align(el.align))
                    .wrap()
                    .selectable(false),
                );
            });
        });
    }
}

fn show_controls(ui: &mut egui::Ui, app: &mut App, prefs: &IslandPrefs) {
    let el = &prefs.elements.controls;
    if !el.visible {
        return;
    }
    let s = i18n::strings(app.lang);
    let can_interact = interactive(prefs, app.island_ui.editing);
    let enabled = !(app.queue.is_empty() && app.playback.track.is_none());
    let playing = app.playback.status == PlaybackStatus::Playing;
    let tips = [
        s.island_prev,
        if playing {
            s.island_pause
        } else {
            s.island_play
        },
        s.island_next,
    ];
    let buttons = control_button_rects(el.rect, el.spacing);
    let mut clicked = [false; 3];

    for (index, button) in buttons.into_iter().enumerate() {
        let rect = egui_rect(button);
        if rect.width() <= 0.0 || rect.height() <= 0.0 {
            continue;
        }
        let mut hovered = false;
        let mut pressed = false;
        if can_interact {
            let sense = if enabled {
                egui::Sense::click()
            } else {
                egui::Sense::hover()
            };
            let response = ui.interact(rect, ui.scope_id().with(("island_control", index)), sense);
            hovered = enabled && response.hovered();
            pressed = enabled && response.is_pointer_button_down_on();
            if hovered {
                ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
            }
            if enabled && response.clicked() {
                clicked[index] = true;
            }
            let _ = response.on_hover_text(tips[index]);
        }

        let mut bg = color32(el.button_bg);
        if !enabled {
            bg = bg.gamma_multiply(0.55);
        } else if pressed {
            bg = bg.gamma_multiply(2.0);
        } else if hovered {
            bg = bg.gamma_multiply(1.5);
        }
        let base_icon = if index == 1 {
            color32(el.accent_color)
        } else {
            color32(el.icon_color)
        };
        let icon_color = if enabled {
            base_icon
        } else {
            base_icon.gamma_multiply(0.5)
        };
        let radius = el
            .button_radius
            .clamp(0.0, rect.width().min(rect.height()) * 0.5);
        ui.painter().rect_filled(rect, radius, bg);
        paint_control_icon(ui, index, playing, rect, el.icon_size.max(4.0), icon_color);
    }

    if clicked[0] {
        app.previous_manual();
    }
    if clicked[1] {
        app.toggle_play_pause();
    }
    if clicked[2] {
        app.next_manual();
    }
}

/// Vector transport icons (previous/next = bar + triangle, play = triangle,
/// pause = two bars) scaled to `icon_size`, matching the main player dock.
fn paint_control_icon(
    ui: &egui::Ui,
    index: usize,
    playing: bool,
    rect: egui::Rect,
    icon_size: f32,
    color: Color32,
) {
    let painter = ui.painter();
    let c = rect.center();
    let s = icon_size;
    let bar_w = (s * 0.13).max(1.0);
    let triangle = |points: [Pos2; 3]| {
        painter.add(egui::Shape::convex_polygon(
            points.to_vec(),
            color,
            Stroke::NONE,
        ));
    };
    match index {
        0 => {
            painter.rect_filled(
                egui::Rect::from_center_size(
                    Pos2::new(c.x - s * 0.32, c.y),
                    egui::vec2(bar_w, s * 0.72),
                ),
                1.0,
                color,
            );
            triangle([
                Pos2::new(c.x + s * 0.32, c.y - s * 0.36),
                Pos2::new(c.x - s * 0.20, c.y),
                Pos2::new(c.x + s * 0.32, c.y + s * 0.36),
            ]);
        }
        1 if playing => {
            for offset in [-s * 0.16, s * 0.16] {
                painter.rect_filled(
                    egui::Rect::from_center_size(
                        Pos2::new(c.x + offset, c.y),
                        egui::vec2(bar_w, s * 0.68),
                    ),
                    1.0,
                    color,
                );
            }
        }
        1 => {
            triangle([
                Pos2::new(c.x - s * 0.24, c.y - s * 0.35),
                Pos2::new(c.x + s * 0.34, c.y),
                Pos2::new(c.x - s * 0.24, c.y + s * 0.35),
            ]);
        }
        _ => {
            triangle([
                Pos2::new(c.x - s * 0.32, c.y - s * 0.36),
                Pos2::new(c.x + s * 0.20, c.y),
                Pos2::new(c.x - s * 0.32, c.y + s * 0.36),
            ]);
            painter.rect_filled(
                egui::Rect::from_center_size(
                    Pos2::new(c.x + s * 0.32, c.y),
                    egui::vec2(bar_w, s * 0.72),
                ),
                1.0,
                color,
            );
        }
    }
}

/// Handles live freeform editing inside the island canvas: selection, move and
/// corner-resize drags, dashed canvas/ghost outlines and resize handles.
///
/// Playback controls and progress seeking already gate on `interactive(prefs,
/// editing)` and stay passive here. Background presses clear selection and may
/// start a whole-window drag; the bottom-right canvas handle resizes the canvas.
fn show_edit_overlay(ui: &mut egui::Ui, app: &mut App, s: &Strings) {
    let (pressed, released, down, pointer) = ui.input(|i| {
        (
            i.pointer.button_pressed(egui::PointerButton::Primary),
            i.pointer.button_released(egui::PointerButton::Primary),
            i.pointer.button_down(egui::PointerButton::Primary),
            i.pointer.interact_pos().or_else(|| i.pointer.latest_pos()),
        )
    });

    let canvas_handle_rect = canvas_resize_handle_rect(app.config.prefs.island.canvas);

    // Start a new canvas/element resize or move drag (or clear selection) on press.
    if pressed && let Some(pos) = pointer {
        let p = [pos.x, pos.y];
        let handle_hit = app.island_ui.selected.and_then(|kind| {
            let rect = app.config.prefs.island.elements.rect(kind);
            corner_handles(rect, EDIT_HANDLE_SIZE)
                .into_iter()
                .find(|(_, handle)| handle.contains(p))
                .map(|(corner, _)| (kind, rect, corner))
        });
        if canvas_handle_rect.contains(p) {
            app.island_ui.drag = None;
            start_canvas_resize(app, p);
        } else if let Some((kind, start_rect, corner)) = handle_hit {
            app.island_ui.drag = Some(ElementDrag {
                kind,
                corner: Some(corner),
                start_rect,
                start_pointer: p,
            });
        } else {
            let hit = app.config.prefs.island.elements.hit_test(p, true);
            match hit {
                Some(kind) => {
                    let start_rect = app.config.prefs.island.elements.rect(kind);
                    app.island_ui.selected = Some(kind);
                    app.island_ui.drag = Some(ElementDrag {
                        kind,
                        corner: None,
                        start_rect,
                        start_pointer: p,
                    });
                }
                None => {
                    app.island_ui.selected = None;
                    app.island_ui.drag = None;
                }
            }
        }
    }

    // Apply active element drag from its immutable anchor, then clear on release.
    if let Some(drag) = app.island_ui.drag {
        if let Some(pos) = pointer.filter(|_| down || released) {
            let delta = [pos.x - drag.start_pointer[0], pos.y - drag.start_pointer[1]];
            let canvas = app.config.prefs.island.canvas;
            let min = drag.kind.min_size();
            let next = match drag.corner {
                Some(corner) => drag.start_rect.resized(corner, delta, canvas, min),
                None => drag.start_rect.moved(delta, canvas, min),
            };
            if next != app.config.prefs.island.elements.rect(drag.kind) {
                *app.config.prefs.island.elements.rect_mut(drag.kind) = next;
                app.mark_island_prefs_dirty();
            }
        }
        if !down || released {
            app.island_ui.drag = None;
        } else {
            ui.ctx().request_repaint();
        }
    }

    // Apply active canvas resize from its immutable anchor, then persist on release.
    if let Some(resize) = app.island_ui.canvas_resize {
        #[cfg(target_os = "windows")]
        let global_cursor = island_native::cursor_position();
        #[cfg(not(target_os = "windows"))]
        let global_cursor = None;
        let pointer_arr = pointer.map(|pos| [pos.x, pos.y]);
        if let Some(next) =
            resize.next_canvas(global_cursor, pointer_arr, ui.ctx().pixels_per_point())
        {
            apply_canvas_resize(ui.ctx(), app, next);
        }
        if !down || released {
            end_canvas_resize_capture();
            app.island_ui.canvas_resize = None;
            app.persist_island_prefs_now();
        } else {
            ui.ctx().request_repaint();
        }
    }

    // Resize / move cursor feedback while hovering handles or elements.
    if let Some(pos) = pointer {
        let p = [pos.x, pos.y];
        let island = &app.config.prefs.island;
        let hover_corner = app.island_ui.selected.and_then(|kind| {
            corner_handles(island.elements.rect(kind), EDIT_HANDLE_SIZE)
                .into_iter()
                .find(|(_, handle)| handle.contains(p))
                .map(|(corner, _)| corner)
        });
        let active_corner = app
            .island_ui
            .drag
            .as_ref()
            .and_then(|d| d.corner)
            .or(hover_corner);
        let icon = if app.island_ui.canvas_resize.is_some() || canvas_handle_rect.contains(p) {
            Some(egui::CursorIcon::ResizeNwSe)
        } else {
            match active_corner {
                Some(ResizeCorner::TopLeft | ResizeCorner::BottomRight) => {
                    Some(egui::CursorIcon::ResizeNwSe)
                }
                Some(ResizeCorner::TopRight | ResizeCorner::BottomLeft) => {
                    Some(egui::CursorIcon::ResizeNeSw)
                }
                None if app.island_ui.drag.is_some() => Some(egui::CursorIcon::Grabbing),
                None if island.elements.hit_test(p, true).is_some() => Some(egui::CursorIcon::Grab),
                None => None,
            }
        };
        if let Some(icon) = icon {
            ui.ctx().set_cursor_icon(icon);
        }
    }

    // Paint canvas dashed border and per-element outlines/ghosts from current prefs.
    let island = &app.config.prefs.island;
    let canvas_border = egui::Rect::from_min_size(
        Pos2::ZERO,
        egui::vec2(island.canvas[0].max(0.0), island.canvas[1].max(0.0)),
    )
    .shrink(0.5);
    dashed_rect(
        ui,
        canvas_border,
        Stroke::new(1.0, theme::ACCENT.gamma_multiply(0.7)),
        6.0,
        4.0,
    );

    for kind in IslandElementKind::ALL {
        let rect = egui_rect(island.elements.rect(kind));
        if island.elements.visible(kind) {
            if app.island_ui.selected != Some(kind) {
                ui.painter().rect_stroke(
                    rect,
                    2.0,
                    Stroke::new(1.0, theme::ACCENT.gamma_multiply(0.3)),
                    egui::StrokeKind::Inside,
                );
            }
        } else {
            dashed_rect(
                ui,
                rect,
                Stroke::new(1.0, theme::TEXT_MUTED.gamma_multiply(0.8)),
                4.0,
                3.0,
            );
            // Text/time/quality/lyrics already paint their localized ghost label
            // in edit mode; only draw the missing labels for non-text elements
            // (cover, progress, controls) so labels never overlap duplicates.
            let already_labeled = matches!(
                kind,
                IslandElementKind::Title
                    | IslandElementKind::Artist
                    | IslandElementKind::Album
                    | IslandElementKind::Time
                    | IslandElementKind::Quality
                    | IslandElementKind::Lyrics
            );
            if !already_labeled {
                with_element_rect(ui, island.elements.rect(kind), |ui| {
                    ui.painter().text(
                        ui.max_rect().center(),
                        Align2::CENTER_CENTER,
                        element_label(kind, s),
                        theme::regular(11.0),
                        theme::TEXT_MUTED,
                    );
                });
            }
        }
    }

    // Selected element highlight and its four corner handles on top.
    if let Some(kind) = app.island_ui.selected {
        let selected = island.elements.rect(kind);
        ui.painter().rect_stroke(
            egui_rect(selected),
            2.0,
            Stroke::new(1.5, theme::ACCENT),
            egui::StrokeKind::Inside,
        );
        for (_, handle) in corner_handles(selected, EDIT_HANDLE_SIZE) {
            let hrect = egui_rect(handle);
            ui.painter().rect_filled(hrect, 1.5, theme::ACCENT);
            ui.painter().rect_stroke(
                hrect,
                1.5,
                Stroke::new(1.0, theme::BG),
                egui::StrokeKind::Outside,
            );
        }
    }

    // Canvas resize handle on top of every element outline.
    let canvas_handle = egui_rect(canvas_resize_handle_rect(island.canvas));
    ui.painter().rect_filled(canvas_handle, 1.5, theme::ACCENT);
    ui.painter().rect_stroke(
        canvas_handle,
        1.5,
        Stroke::new(1.0, theme::BG),
        egui::StrokeKind::Outside,
    );
}

fn dashed_rect(ui: &egui::Ui, rect: egui::Rect, stroke: Stroke, dash: f32, gap: f32) {
    let tl = Pos2::new(rect.left(), rect.top());
    let tr = Pos2::new(rect.right(), rect.top());
    let br = Pos2::new(rect.right(), rect.bottom());
    let bl = Pos2::new(rect.left(), rect.bottom());
    dashed_line(ui, tl, tr, stroke, dash, gap);
    dashed_line(ui, tr, br, stroke, dash, gap);
    dashed_line(ui, br, bl, stroke, dash, gap);
    dashed_line(ui, bl, tl, stroke, dash, gap);
}

fn dashed_line(ui: &egui::Ui, from: Pos2, to: Pos2, stroke: Stroke, dash: f32, gap: f32) {
    let delta = to - from;
    let length = delta.length();
    if !length.is_finite() || length <= 0.01 {
        return;
    }
    let dir = delta / length;
    let step = (dash + gap).max(1.0);
    let dash_len = dash.clamp(0.5, step);
    let mut offset = 0.0;
    while offset < length {
        let end = (offset + dash_len).min(length);
        ui.painter()
            .line_segment([from + dir * offset, from + dir * end], stroke);
        offset += step;
    }
}

const EDIT_HANDLE_SIZE: f32 = 8.0;
const CANVAS_RESIZE_HANDLE_SIZE: f32 = 10.0;

fn canvas_resize_handle_rect(canvas: [f32; 2]) -> IslandRect {
    let w = canvas[0].max(0.0);
    let h = canvas[1].max(0.0);
    let handle_w = CANVAS_RESIZE_HANDLE_SIZE.min(w);
    let handle_h = CANVAS_RESIZE_HANDLE_SIZE.min(h);
    IslandRect::new(w - handle_w, h - handle_h, handle_w, handle_h)
}

fn start_canvas_resize(app: &mut App, pointer_pos: [f32; 2]) {
    let start_canvas = app.config.prefs.island.canvas;
    app.island_ui.selected = None;
    #[cfg(target_os = "windows")]
    {
        let _ = pointer_pos;
        let anchor_cursor = island_native::cursor_position();
        if let Some(hwnd) = app
            .island_ui
            .native_hwnd
            .filter(|&h| island_native::window_exists(h))
        {
            island_native::begin_mouse_capture(hwnd);
        }
        app.island_ui.canvas_resize = Some(CanvasResizeState {
            start_canvas,
            anchor_cursor,
            start_pointer: None,
        });
    }
    #[cfg(not(target_os = "windows"))]
    {
        app.island_ui.canvas_resize = Some(CanvasResizeState {
            start_canvas,
            anchor_cursor: None,
            start_pointer: Some(pointer_pos),
        });
    }
}

fn end_canvas_resize_capture() {
    #[cfg(target_os = "windows")]
    island_native::end_mouse_capture();
}

/// Applies a clamped canvas size to prefs, keeps elements inside it, emits the
/// inner-size command for the island viewport and marks prefs dirty.
pub(crate) fn apply_canvas_resize(ctx: &egui::Context, app: &mut App, new_canvas: [f32; 2]) {
    if app.config.prefs.island.canvas != new_canvas {
        app.config.prefs.island.canvas = new_canvas;
        app.config.prefs.island.sanitize();
        app.mark_island_prefs_dirty();
    }
    app.island_ui.last_inner_size = Some(new_canvas);
    ctx.send_viewport_cmd_to(
        island_viewport_id(),
        egui::ViewportCommand::InnerSize(egui::vec2(new_canvas[0], new_canvas[1])),
    );
}

/// Whether a normal-mode background press must not start a window drag because
/// it landed on interactive playback controls or the seek bar.
pub(crate) fn normal_drag_blocked(prefs: &IslandPrefs, point: [f32; 2]) -> bool {
    let controls = &prefs.elements.controls;
    if controls.visible && controls.rect.contains(point) {
        return true;
    }
    let progress = &prefs.elements.progress;
    progress.visible && progress.rect.contains(point)
}

/// Computes the initial native outer position from saved prefs or the default
/// top-center placement, recovering offscreen positions into `primary`.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn initial_native_position(
    prefs: &IslandPrefs,
    outer_size: [i32; 2],
    monitors: &[[i32; 4]],
    primary: [i32; 4],
) -> [i32; 2] {
    match prefs.position {
        Some(saved) => recover_window_position(saved, outer_size, monitors, primary),
        None => default_window_position(primary, outer_size),
    }
}

fn update_window_drag(ui: &mut egui::Ui, app: &mut App, prefs: &IslandPrefs, editing: bool) {
    let (pressed, down, pointer_pos) = ui.input(|i| {
        (
            i.pointer.button_pressed(egui::PointerButton::Primary),
            i.pointer.primary_down(),
            i.pointer.interact_pos().or_else(|| i.pointer.latest_pos()),
        )
    });

    if let Some(drag) = app.island_ui.window_drag {
        #[cfg(target_os = "windows")]
        {
            let exists = island_native::window_exists(drag.hwnd);
            if exists && let Some(cursor) = island_native::cursor_position() {
                let next = drag.position_for_cursor(cursor);
                island_native::set_window_position(drag.hwnd, next);
                app.config.prefs.island.position = Some(next);
                app.mark_island_prefs_dirty();
            }
            if !down || !exists {
                island_native::end_mouse_capture();
                app.island_ui.window_drag = None;
                app.persist_island_prefs_now();
            } else {
                ui.ctx().request_repaint();
                ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
            }
        }
        #[cfg(not(target_os = "windows"))]
        {
            app.island_ui.window_drag = None;
        }
        return;
    }

    if !pressed {
        return;
    }

    if editing {
        // `show_edit_overlay` already cleared selection on a background press
        // without starting an element or canvas-handle drag.
        if app.island_ui.drag.is_none() && app.island_ui.canvas_resize.is_none() {
            start_window_drag(ui.ctx(), app);
        }
    } else if !prefs.click_through
        && let Some(pos) = pointer_pos
        && !normal_drag_blocked(prefs, [pos.x, pos.y])
    {
        start_window_drag(ui.ctx(), app);
    }
}

fn start_window_drag(ctx: &egui::Context, app: &mut App) {
    #[cfg(target_os = "windows")]
    {
        let _ = ctx;
        if let Some(hwnd) = app
            .island_ui
            .native_hwnd
            .filter(|&h| island_native::window_exists(h))
            && let (Some(anchor_window), Some(anchor_cursor)) = (
                island_native::window_position(hwnd),
                island_native::cursor_position(),
            )
        {
            island_native::begin_mouse_capture(hwnd);
            app.island_ui.window_drag = Some(WindowDragState {
                hwnd,
                anchor_window,
                anchor_cursor,
            });
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        app.island_ui.window_drag = None;
        ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
    }
}

/// Active pointer drag of an island element during live edit mode.
///
/// Position and size are always derived from `start_rect` and `start_pointer`
/// (plus the current pointer position), never from incremental per-frame
/// deltas, so intermediate frames cannot accumulate rounding drift.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ElementDrag {
    pub kind: IslandElementKind,
    pub corner: Option<ResizeCorner>,
    pub start_rect: IslandRect,
    pub start_pointer: [f32; 2],
}

/// Active whole-window drag anchored to global physical cursor coordinates.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowDragState {
    pub hwnd: isize,
    pub anchor_window: [i32; 2],
    pub anchor_cursor: [i32; 2],
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
impl WindowDragState {
    /// Window top-left position for a new global cursor position.
    pub fn position_for_cursor(&self, cursor: [i32; 2]) -> [i32; 2] {
        dragged_window_position(self.anchor_window, self.anchor_cursor, cursor)
    }
}

/// Active canvas resize from the bottom-right handle in edit mode.
///
/// Windows uses `anchor_cursor` (global physical pixels); other platforms use
/// `start_pointer` (logical canvas points).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CanvasResizeState {
    pub start_canvas: [f32; 2],
    pub anchor_cursor: Option<[i32; 2]>,
    pub start_pointer: Option<[f32; 2]>,
}

impl CanvasResizeState {
    /// Computes the next canvas size clamped to spec limits from the global
    /// physical cursor (divided by `pixels_per_point`) or pointer delta.
    pub(crate) fn next_canvas(
        &self,
        cursor: Option<[i32; 2]>,
        pointer: Option<[f32; 2]>,
        pixels_per_point: f32,
    ) -> Option<[f32; 2]> {
        let delta = if let (Some(anchor), Some(current)) = (self.anchor_cursor, cursor) {
            let scale = if pixels_per_point.is_finite() && pixels_per_point > 0.0 {
                pixels_per_point
            } else {
                1.0
            };
            [
                (i64::from(current[0]) - i64::from(anchor[0])) as f32 / scale,
                (i64::from(current[1]) - i64::from(anchor[1])) as f32 / scale,
            ]
        } else if let (Some(start), Some(current)) = (self.start_pointer, pointer) {
            [current[0] - start[0], current[1] - start[1]]
        } else {
            return None;
        };
        Some(clamp_canvas_size([
            self.start_canvas[0] + delta[0],
            self.start_canvas[1] + delta[1],
        ]))
    }
}

/// Pending confirmation for a destructive preset action in Settings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PresetConfirm {
    /// Saving with `name` would overwrite an existing preset.
    Overwrite { name: String },
    /// Deleting the preset currently at `index` named `name`.
    Delete { index: usize, name: String },
}

/// Runtime UI state of the dynamic island (not serialized).
#[derive(Default)]
pub struct IslandUiState {
    pub editing: bool,
    pub selected: Option<IslandElementKind>,
    pub drag: Option<ElementDrag>,
    pub viewport_open: bool,
    pub last_inner_size: Option<[f32; 2]>,
    pub last_mouse_passthrough: Option<bool>,
    pub prefs_dirty_since: Option<Instant>,
    pub preset_name: String,
    pub preset_error: Option<PresetError>,
    pub preset_confirm: Option<PresetConfirm>,
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    pub native_hwnd: Option<isize>,
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    pub topmost_assert_at: Option<Instant>,
    pub window_drag: Option<WindowDragState>,
    pub canvas_resize: Option<CanvasResizeState>,
}

/// Stable viewport id for the floating island window.
pub(crate) fn island_viewport_id() -> egui::ViewportId {
    egui::ViewportId::from_hash_of("rustidal_island")
}

/// Builds the borderless, transparent, always-on-top, taskbar-hidden viewport
/// configuration for the island overlay.
pub(crate) fn viewport_builder(
    prefs: &IslandPrefs,
    editing: bool,
    position: Option<Pos2>,
) -> egui::ViewportBuilder {
    let mut builder = egui::ViewportBuilder::default()
        .with_title(crate::island::ISLAND_VIEWPORT_TITLE)
        .with_decorations(false)
        .with_transparent(true)
        .with_taskbar(false)
        .with_window_level(egui::WindowLevel::AlwaysOnTop)
        .with_resizable(false)
        .with_has_shadow(false)
        .with_active(false)
        .with_inner_size(egui::vec2(prefs.canvas[0], prefs.canvas[1]))
        .with_mouse_passthrough(edited_click_through(prefs, editing));
    if let Some(position) = position {
        builder = builder.with_position(position);
    }
    builder
}

/// Click-through only applies outside live edit mode (and sync skips disabled
/// islands entirely).
pub(crate) fn edited_click_through(prefs: &IslandPrefs, editing: bool) -> bool {
    prefs.click_through && !editing
}

/// Computes the minimal `ViewportCommand` list needed to reconcile the native
/// island window with `prefs` and `editing`, updating the cached values in
/// `state` so unchanged frames emit no commands.
pub(crate) fn sync_viewport_commands(
    prefs: &IslandPrefs,
    editing: bool,
    state: &mut IslandUiState,
) -> Vec<egui::ViewportCommand> {
    let mut commands = Vec::new();
    if !prefs.enabled {
        state.last_inner_size = None;
        state.last_mouse_passthrough = None;
        state.native_hwnd = None;
        state.topmost_assert_at = None;
        state.window_drag = None;
        state.canvas_resize = None;
        state.drag = None;
        if state.viewport_open {
            commands.push(egui::ViewportCommand::Close);
            state.viewport_open = false;
        }
        return commands;
    }

    let inner_size = [prefs.canvas[0], prefs.canvas[1]];
    if state.last_inner_size != Some(inner_size) {
        commands.push(egui::ViewportCommand::InnerSize(egui::vec2(
            inner_size[0],
            inner_size[1],
        )));
        state.last_inner_size = Some(inner_size);
    }

    let mouse_passthrough = edited_click_through(prefs, editing);
    if state.last_mouse_passthrough != Some(mouse_passthrough) {
        commands.push(egui::ViewportCommand::MousePassthrough(mouse_passthrough));
        state.last_mouse_passthrough = Some(mouse_passthrough);
    }

    state.viewport_open = true;
    commands
}

/// Shows the immediate-mode island viewport (or closes it when disabled).
///
/// Must be called from `App::ui` on the root viewport's context so child
/// viewports stay parented to the main window and close with it.
pub(crate) fn show_window(ctx: &egui::Context, app: &mut App) {
    let prefs = app.config.prefs.island.clone();
    let id = island_viewport_id();
    if !prefs.enabled {
        #[cfg(target_os = "windows")]
        if app.island_ui.window_drag.is_some() || app.island_ui.canvas_resize.is_some() {
            island_native::end_mouse_capture();
        }
        for cmd in sync_viewport_commands(&prefs, app.island_ui.editing, &mut app.island_ui) {
            ctx.send_viewport_cmd_to(id, cmd);
        }
        return;
    }

    let editing = app.island_ui.editing;
    #[cfg(target_os = "windows")]
    let position = {
        // Native shim positions the window directly in physical pixels below.
        None
    };
    #[cfg(not(target_os = "windows"))]
    let position = {
        if let Some([x, y]) = prefs.position {
            let ppp = ctx.pixels_per_point();
            let scale = if ppp.is_finite() && ppp > 0.0 {
                ppp
            } else {
                1.0
            };
            Some(Pos2::new(x as f32 / scale, y as f32 / scale))
        } else {
            let monitor_size = ctx.input(|input| input.viewport().monitor_size);
            monitor_size.map(|size| Pos2::new(((size.x - prefs.canvas[0]) * 0.5).max(0.0), 0.0))
        }
    };

    let builder = viewport_builder(&prefs, editing, position);
    ctx.show_viewport_immediate(id, builder, |ui, _class| {
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(Color32::TRANSPARENT))
            .show(ui, |ui| show_ui(ui, app));
    });

    // Re-read prefs after `show_ui` so in-canvas edits (canvas resize, etc.) are
    // not overwritten by the pre-frame snapshot.
    let current_prefs = app.config.prefs.island.clone();
    let current_editing = app.island_ui.editing;
    #[cfg(target_os = "windows")]
    sync_native_window(ctx, app);
    for cmd in sync_viewport_commands(&current_prefs, current_editing, &mut app.island_ui) {
        ctx.send_viewport_cmd_to(id, cmd);
    }
}

/// Resolves/caches the island HWND, applies Win32 overlay styles on first find,
/// places/recovers the window in physical pixels and reasserts topmost at <=1 Hz.
#[cfg(target_os = "windows")]
fn sync_native_window(ctx: &egui::Context, app: &mut App) {
    let now = Instant::now();
    let cached_valid = app
        .island_ui
        .native_hwnd
        .filter(|&hwnd| island_native::window_exists(hwnd));
    if cached_valid != app.island_ui.native_hwnd {
        if app.island_ui.window_drag.is_some() || app.island_ui.canvas_resize.is_some() {
            island_native::end_mouse_capture();
        }
        app.island_ui.window_drag = None;
        app.island_ui.canvas_resize = None;
        app.island_ui.native_hwnd = None;
        app.island_ui.topmost_assert_at = None;
    }

    if let Some(hwnd) = app.island_ui.native_hwnd {
        let due = app
            .island_ui
            .topmost_assert_at
            .is_none_or(|at| now.saturating_duration_since(at) >= Duration::from_secs(1));
        if due {
            island_native::assert_topmost(hwnd);
            app.island_ui.topmost_assert_at = Some(now);
        }
        ctx.request_repaint_after(Duration::from_secs(1));
        return;
    }

    if let Some(hwnd) =
        island_native::find_island_window().filter(|&h| island_native::window_exists(h))
    {
        island_native::apply_island_styles(hwnd);
        island_native::assert_topmost(hwnd);

        let ppp = ctx.pixels_per_point();
        let scale = if ppp.is_finite() && ppp > 0.0 {
            ppp
        } else {
            1.0
        };
        let fallback_outer = [
            (app.config.prefs.island.canvas[0] * scale).round() as i32,
            (app.config.prefs.island.canvas[1] * scale).round() as i32,
        ];
        let outer_size = island_native::window_rect(hwnd)
            .map(|r| [r[2], r[3]])
            .filter(|size| size[0] > 0 && size[1] > 0)
            .unwrap_or(fallback_outer);
        let monitors = island_native::work_areas();
        let primary = island_native::primary_work_area().or_else(|| monitors.first().copied());
        if let Some(primary) = primary {
            let target =
                initial_native_position(&app.config.prefs.island, outer_size, &monitors, primary);
            if island_native::window_position(hwnd) != Some(target) {
                island_native::set_window_position(hwnd, target);
            }
            let actual = island_native::window_position(hwnd).unwrap_or(target);
            if app.config.prefs.island.position != Some(actual) {
                app.config.prefs.island.position = Some(actual);
                app.mark_island_prefs_dirty();
            }
        }
        app.island_ui.native_hwnd = Some(hwnd);
        app.island_ui.topmost_assert_at = Some(now);
    }

    // Poll briefly while the native child window finishes being created.
    ctx.request_repaint_after(Duration::from_millis(100));
}

#[cfg(test)]
mod tests {
    use super::{IslandElementKind, show_ui};
    use eframe::egui::{self, Color32, Event, Modifiers, PointerButton, Pos2, Rect, Shape};
    use tokio::sync::mpsc::UnboundedReceiver;

    use crate::api::ApiRequest;
    use crate::api::worker::WorkerCmd;
    use crate::app::{App, LoginUiState, LyricsState, PlaybackStatus};
    use crate::config::{APP_DIR, Config, ConfigWriter, Paths, RepeatMode};
    use crate::i18n::{Language, strings};
    use crate::island::{
        IslandRect, IslandTemplate, ResizeCorner, TimeFormat, control_button_rects, corner_handles,
        format_time_value,
    };
    use crate::lyrics::{LyricLine, ParsedLyrics};
    use crate::player::{PlaySource, PlayerCmd};
    use crate::queue::{Queue, QueueTrack};

    fn test_app_with_rx(dir: &tempfile::TempDir) -> (App, UnboundedReceiver<WorkerCmd>) {
        let paths = Paths::at(
            dir.path().join("roaming").join(APP_DIR),
            dir.path().join("local").join(APP_DIR),
        );
        let (cmds, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (_event_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let writer = ConfigWriter::spawn(paths.clone());
        let app = App::new_for_tests(
            paths,
            Config::default(),
            Language::En,
            crate::api::ApiHandle { cmds },
            api_rx,
            writer,
            LoginUiState::Idle,
        );
        (app, cmd_rx)
    }

    fn test_app(dir: &tempfile::TempDir) -> App {
        test_app_with_rx(dir).0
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

    fn collect_text_shapes(shapes: &[egui::epaint::ClippedShape], out: &mut Vec<(Rect, Rect)>) {
        fn walk(shape: &Shape, clip: Rect, out: &mut Vec<(Rect, Rect)>) {
            match shape {
                Shape::Text(text) => {
                    let galley_rect = text.galley.rect.translate(text.pos.to_vec2());
                    out.push((galley_rect, clip));
                }
                Shape::Vec(shapes) => {
                    for shape in shapes {
                        walk(shape, clip, out);
                    }
                }
                _ => {}
            }
        }
        for clipped in shapes {
            walk(&clipped.shape, clipped.clip_rect, out);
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
            let mut shapes = Vec::new();
            collect_text_shapes(&output.shapes, &mut shapes);
            assert!(
                shapes.len() >= 4,
                "expected text shapes (wrap={wrap}): {shapes:?}"
            );
            let canvas_bounds =
                Rect::from_min_size(Pos2::ZERO, egui::vec2(280.0, 400.0)).expand(2.0);
            for (raw, clip) in &shapes {
                let clipped = raw.intersect(*clip);
                assert!(
                    canvas_bounds.contains_rect(clipped),
                    "clipped text {clipped:?} outside canvas (wrap={wrap}, raw={raw:?}, clip={clip:?})"
                );
                // Non-tautological containment: the clip itself must belong to
                // an element rect (a whole-canvas clip would let long text
                // spill visually), and the visible clipped galley must stay in
                // that same element area too.
                assert!(
                    element_bounds.iter().any(|eb| eb.contains_rect(*clip)),
                    "text clip {clip:?} outside all element rects + 2px (wrap={wrap}): {element_bounds:?}"
                );
                assert!(
                    element_bounds.iter().any(|eb| eb.contains_rect(clipped)),
                    "clipped text {clipped:?} outside all element rects + 2px (wrap={wrap}): {element_bounds:?}"
                );
            }
            assert!(
                shapes
                    .iter()
                    .any(|(_, clip)| title_bounds.contains_rect(*clip))
            );
            assert!(
                shapes
                    .iter()
                    .any(|(_, clip)| artist_bounds.contains_rect(*clip))
            );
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

    fn run_island_frame(
        ctx: &egui::Context,
        app: &mut App,
        size: [f32; 2],
        events: Vec<Event>,
    ) -> egui::FullOutput {
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(
                Pos2::ZERO,
                egui::vec2(size[0], size[1]),
            )),
            events,
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ui| {
            egui::CentralPanel::default()
                .frame(egui::Frame::NONE.fill(Color32::TRANSPARENT))
                .show(ui, |ui| show_ui(ui, app));
        });
        output.textures_delta.clear();
        output
    }

    fn click_at(ctx: &egui::Context, app: &mut App, size: [f32; 2], pos: Pos2) {
        let press = run_island_frame(
            ctx,
            app,
            size,
            vec![
                Event::PointerMoved(pos),
                Event::PointerButton {
                    pos,
                    button: PointerButton::Primary,
                    pressed: true,
                    modifiers: Modifiers::default(),
                },
            ],
        );
        press.drop_without_applying_deltas();
        let release = run_island_frame(
            ctx,
            app,
            size,
            vec![Event::PointerButton {
                pos,
                button: PointerButton::Primary,
                pressed: false,
                modifiers: Modifiers::default(),
            }],
        );
        release.drop_without_applying_deltas();
    }

    fn rect_center(rect: IslandRect) -> Pos2 {
        super::egui_rect(rect).center()
    }

    fn drain_player_cmds(rx: &mut UnboundedReceiver<PlayerCmd>) -> Vec<PlayerCmd> {
        let mut out = Vec::new();
        while let Ok(cmd) = rx.try_recv() {
            out.push(cmd);
        }
        out
    }

    fn drain_lyrics_requests(rx: &mut UnboundedReceiver<WorkerCmd>) -> Vec<u64> {
        let mut out = Vec::new();
        while let Ok(cmd) = rx.try_recv() {
            if let WorkerCmd::Request {
                req: ApiRequest::Lyrics { track_id },
                ..
            } = cmd
            {
                out.push(track_id);
            }
        }
        out
    }

    fn text_color(output: &egui::FullOutput, needle: &str) -> Option<Color32> {
        fn color_of(text: &egui::epaint::TextShape) -> Color32 {
            if let Some(color) = text.override_text_color {
                return color;
            }
            text.galley
                .job
                .sections
                .iter()
                .map(|section| section.format.color)
                .find(|color| *color != Color32::PLACEHOLDER)
                .unwrap_or(text.fallback_color)
        }
        fn walk(shape: &Shape, needle: &str, out: &mut Option<Color32>) {
            match shape {
                Shape::Text(text) => {
                    if out.is_none() && text.galley.text() == needle {
                        *out = Some(color_of(text));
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
        let mut out = None;
        for clipped in &output.shapes {
            walk(&clipped.shape, needle, &mut out);
        }
        out
    }

    #[test]
    fn island_progress_click_seeks_only_when_interactive() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = test_app(&dir);
        app.config.prefs.island.enabled = true;
        app.config.prefs.island.elements.progress.visible = true;
        seed_track(&mut app, "Track", "Artist", "Album", 200, None);
        app.playback.status = PlaybackStatus::Paused;
        app.playback.current_source = Some(PlaySource::Local(std::path::PathBuf::from(
            "seek-test.flac",
        )));
        let (mut player_rx, _player_tx) = app.install_test_player();
        let size = app.config.prefs.island.canvas;
        let center = rect_center(app.config.prefs.island.elements.progress.rect);
        let ctx = egui::Context::default();
        run_island_frame(&ctx, &mut app, size, Vec::new()).drop_without_applying_deltas();

        // Normal interactive mode: click at bar center seeks to half of 200 s.
        click_at(&ctx, &mut app, size, center);
        assert!(
            (app.playback.position_base - 100.0).abs() <= 1.0,
            "position_base after center click: {}",
            app.playback.position_base
        );
        assert!((app.current_position() - 100.0).abs() <= 1.0);
        let cmds = drain_player_cmds(&mut player_rx);
        assert!(
            cmds.iter()
                .any(|cmd| matches!(cmd, PlayerCmd::Seek(v) if (*v - 100.0).abs() <= 1.0)),
            "expected Seek command, got {cmds:?}"
        );

        // click_through disables seeking.
        app.playback.position_base = 0.0;
        app.playback.position_at = None;
        app.config.prefs.island.click_through = true;
        drain_player_cmds(&mut player_rx);
        click_at(&ctx, &mut app, size, center);
        assert_eq!(app.playback.position_base, 0.0);
        assert!(
            !drain_player_cmds(&mut player_rx)
                .iter()
                .any(|cmd| matches!(cmd, PlayerCmd::Seek(_)))
        );

        // Edit mode disables seeking even without click_through.
        app.config.prefs.island.click_through = false;
        app.island_ui.editing = true;
        click_at(&ctx, &mut app, size, center);
        assert_eq!(app.playback.position_base, 0.0);
        assert!(
            !drain_player_cmds(&mut player_rx)
                .iter()
                .any(|cmd| matches!(cmd, PlayerCmd::Seek(_)))
        );

        // seek_on_click = false also keeps the bar passive.
        app.island_ui.editing = false;
        app.config.prefs.island.elements.progress.seek_on_click = false;
        click_at(&ctx, &mut app, size, center);
        assert_eq!(app.playback.position_base, 0.0);
    }

    #[test]
    fn island_progress_uses_track_duration_fallback_and_ignores_unknown_duration() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = test_app(&dir);
        app.config.prefs.island.elements.progress.visible = true;
        seed_track(&mut app, "Track", "Artist", "Album", 200, None);
        app.playback.status = PlaybackStatus::Paused;
        app.playback.position_base = 25.0;
        app.playback.position_at = None;
        app.playback.current_source =
            Some(PlaySource::Local(std::path::PathBuf::from("zero-dur.flac")));
        let (mut player_rx, _player_tx) = app.install_test_player();
        let size = app.config.prefs.island.canvas;
        let center = rect_center(app.config.prefs.island.elements.progress.rect);
        let ctx = egui::Context::default();

        // Before mpv reports playback.duration, track metadata drives the fill.
        app.playback.duration = 0.0;
        let (_, out) = render_island(&mut app, size);
        let fill = super::color32(app.config.prefs.island.elements.progress.fill_color);
        let progress_rect = super::egui_rect(app.config.prefs.island.elements.progress.rect);
        fn walk(shape: &Shape, fill: Color32, out: &mut Vec<Rect>) {
            match shape {
                Shape::Rect(r) if r.fill == fill => out.push(r.rect),
                Shape::Vec(shapes) => {
                    for shape in shapes {
                        walk(shape, fill, out);
                    }
                }
                _ => {}
            }
        }
        let mut fills = Vec::new();
        for clipped in &out.shapes {
            walk(&clipped.shape, fill, &mut fills);
        }
        out.drop_without_applying_deltas();
        let bar_fill = fills
            .into_iter()
            .find(|r| progress_rect.contains_rect(*r) && r.width() < progress_rect.width() - 0.5)
            .expect("progress fill rect from track-duration fallback");
        let expected_width = progress_rect.width() * 25.0 / 200.0;
        assert!(
            (bar_fill.width() - expected_width).abs() <= 0.6,
            "fallback fill width {} vs expected {expected_width}",
            bar_fill.width()
        );

        // Seeks stay gated on the authoritative playback duration: clicking
        // before mpv reports it must not reset the position to 0.
        click_at(&ctx, &mut app, size, center);
        assert_eq!(app.playback.position_base, 25.0);
        assert!(
            !drain_player_cmds(&mut player_rx)
                .iter()
                .any(|cmd| matches!(cmd, PlayerCmd::Seek(_)))
        );

        // Unknown duration: neither playback nor track metadata has a duration.
        app.queue = Queue::new(false, RepeatMode::Off);
        app.playback.track = None;
        for duration in [0.0, f64::NAN] {
            app.playback.duration = duration;
            app.playback.position_base = 25.0;
            app.playback.position_at = None;
            app.playback.resume_at = None;
            click_at(&ctx, &mut app, size, center);
            assert_eq!(
                app.playback.position_base, 25.0,
                "seek must not run for duration {duration}"
            );
            assert!(app.playback.resume_at.is_none());
            assert!(
                !drain_player_cmds(&mut player_rx)
                    .iter()
                    .any(|cmd| matches!(cmd, PlayerCmd::Seek(_)))
            );
        }
    }

    #[test]
    fn island_controls_trigger_previous_toggle_and_next() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = test_app(&dir);
        let tracks: Vec<QueueTrack> = (1..=3)
            .map(|id| QueueTrack {
                id: 100 + id,
                title: format!("Track {id}"),
                duration: 180,
                ..QueueTrack::default()
            })
            .collect();
        app.queue = Queue::new(false, RepeatMode::Off);
        app.queue.play_now(&tracks, 1);
        app.playback.track = app.queue.current().cloned();
        app.playback.status = PlaybackStatus::Playing;
        app.playback.duration = 180.0;
        app.playback.position_base = 0.0;
        app.playback.position_at = None;
        app.playback.current_source =
            Some(PlaySource::Local(std::path::PathBuf::from("controls.flac")));
        let (mut player_rx, _player_tx) = app.install_test_player();

        let size = app.config.prefs.island.canvas;
        let controls = app.config.prefs.island.elements.controls.clone();
        assert!(controls.visible);
        let buttons = control_button_rects(controls.rect, controls.spacing);
        let centers = [
            rect_center(buttons[0]),
            rect_center(buttons[1]),
            rect_center(buttons[2]),
        ];
        let ctx = egui::Context::default();
        run_island_frame(&ctx, &mut app, size, Vec::new()).drop_without_applying_deltas();

        // Play/pause click dispatches TogglePause on the active player.
        click_at(&ctx, &mut app, size, centers[1]);
        assert!(
            drain_player_cmds(&mut player_rx)
                .iter()
                .any(|cmd| matches!(cmd, PlayerCmd::TogglePause)),
            "expected TogglePause after play button click"
        );

        // Next advances the queue cursor from index 1 to 2 (track id 103).
        click_at(&ctx, &mut app, size, centers[2]);
        assert_eq!(app.queue.current().map(|t| t.id), Some(103));

        // Previous before 3 s moves back one entry (to index 1, track id 102).
        app.playback.position_base = 0.0;
        app.playback.position_at = None;
        click_at(&ctx, &mut app, size, centers[0]);
        assert_eq!(app.queue.current().map(|t| t.id), Some(102));

        // click_through disables every transport button.
        app.config.prefs.island.click_through = true;
        drain_player_cmds(&mut player_rx);
        for center in centers {
            click_at(&ctx, &mut app, size, center);
        }
        assert_eq!(app.queue.current().map(|t| t.id), Some(102));
        assert!(drain_player_cmds(&mut player_rx).is_empty());

        // Edit mode disables every transport button too.
        app.config.prefs.island.click_through = false;
        app.island_ui.editing = true;
        for center in centers {
            click_at(&ctx, &mut app, size, center);
        }
        assert_eq!(app.queue.current().map(|t| t.id), Some(102));
        assert!(drain_player_cmds(&mut player_rx).is_empty());

        // Empty queue and no playback.track: buttons are disabled and inert.
        app.island_ui.editing = false;
        app.queue = Queue::new(false, RepeatMode::Off);
        app.playback.track = None;
        app.playback.status = PlaybackStatus::Stopped;
        app.playback.position_base = 0.0;
        for center in centers {
            click_at(&ctx, &mut app, size, center);
        }
        assert!(app.queue.is_empty());
        assert!(app.playback.track.is_none());
        assert_eq!(app.playback.status, PlaybackStatus::Stopped);
        assert!(drain_player_cmds(&mut player_rx).is_empty());
    }

    #[test]
    fn island_lyrics_render_active_and_following_lines() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = test_app(&dir);
        app.config
            .prefs
            .island
            .apply_template(IslandTemplate::Vertical);
        let track = seed_track(&mut app, "Song", "Artist", "Album", 180, None);
        let el = &mut app.config.prefs.island.elements.lyrics;
        el.visible = true;
        el.max_lines = 2;
        el.active_color = [220, 50, 70, 255];
        el.inactive_color = [50, 190, 110, 255];
        let expected_active = super::color32(el.active_color);
        let expected_inactive = super::color32(el.inactive_color);
        let lyrics_rect = el.rect;
        let rect = super::egui_rect(lyrics_rect);
        assert!(rect.bottom() <= app.config.prefs.island.canvas[1]);

        app.lyrics = LyricsState::Loaded {
            track_id: track.id,
            lyrics: ParsedLyrics {
                synced: vec![
                    LyricLine {
                        time_secs: Some(0.0),
                        text: "Intro line".to_owned(),
                    },
                    LyricLine {
                        time_secs: Some(5.0),
                        text: "Active line".to_owned(),
                    },
                    LyricLine {
                        time_secs: Some(10.0),
                        text: "Next line".to_owned(),
                    },
                    LyricLine {
                        time_secs: Some(15.0),
                        text: "Later line".to_owned(),
                    },
                ],
                plain: None,
            },
        };
        app.playback.status = PlaybackStatus::Paused;
        app.playback.position_base = 6.0;
        app.playback.position_at = None;

        let size = app.config.prefs.island.canvas;
        let (texts, output) = render_island(&mut app, size);
        assert!(
            texts.iter().any(|t| t == "Active line"),
            "active line missing: {texts:?}"
        );
        assert!(
            texts.iter().any(|t| t == "Next line"),
            "following line missing: {texts:?}"
        );
        assert!(!texts.iter().any(|t| t == "Intro line"), "{texts:?}");
        assert!(!texts.iter().any(|t| t == "Later line"), "{texts:?}");
        assert_eq!(text_color(&output, "Active line"), Some(expected_active));
        assert_eq!(text_color(&output, "Next line"), Some(expected_inactive));
        output.drop_without_applying_deltas();

        // Without lyrics: no placeholder in normal mode, localized ghost in edit mode.
        let s = strings(app.lang);
        app.lyrics = LyricsState::NotFound { track_id: track.id };
        let (normal_texts, normal_out) = render_island(&mut app, size);
        assert!(
            !normal_texts.iter().any(|t| t == s.island_element_lyrics),
            "lyrics placeholder must not appear in normal mode: {normal_texts:?}"
        );
        normal_out.drop_without_applying_deltas();

        app.island_ui.editing = true;
        let (edit_texts, edit_out) = render_island(&mut app, size);
        assert!(
            edit_texts.iter().any(|t| t == s.island_element_lyrics),
            "lyrics ghost missing in edit mode: {edit_texts:?}"
        );
        edit_out.drop_without_applying_deltas();
    }

    #[test]
    fn island_lyrics_plain_fallback_and_no_lyrics_request_when_visible() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app_with_rx(&dir);
        app.config
            .prefs
            .island
            .apply_template(IslandTemplate::Vertical);
        let track = seed_track(&mut app, "Song", "Artist", "Album", 180, None);
        assert!(cmd_rx.try_recv().is_err(), "seeding must not hit the API");

        // Plain-only lyrics render the first max_lines non-empty lines.
        app.lyrics = LyricsState::Loaded {
            track_id: track.id,
            lyrics: ParsedLyrics {
                synced: Vec::new(),
                plain: Some("Plain one\n\nPlain two\nPlain three".to_owned()),
            },
        };
        app.config.prefs.island.elements.lyrics.max_lines = 2;
        let size = app.config.prefs.island.canvas;
        let (texts, output) = render_island(&mut app, size);
        assert!(texts.iter().any(|t| t == "Plain one"), "{texts:?}");
        assert!(texts.iter().any(|t| t == "Plain two"), "{texts:?}");
        assert!(!texts.iter().any(|t| t == "Plain three"), "{texts:?}");
        output.drop_without_applying_deltas();

        // Empty lyrics + current track + visible lyrics element: one Lyrics request,
        // and no duplicate request on the following frame.
        let ctx = egui::Context::default();
        app.lyrics = LyricsState::Empty;
        run_island_frame(&ctx, &mut app, size, Vec::new()).drop_without_applying_deltas();
        assert_eq!(drain_lyrics_requests(&mut cmd_rx), vec![track.id]);
        run_island_frame(&ctx, &mut app, size, Vec::new()).drop_without_applying_deltas();
        assert!(drain_lyrics_requests(&mut cmd_rx).is_empty());

        // Hidden lyrics element with Empty state must not request lyrics.
        app.lyrics = LyricsState::Empty;
        app.config.prefs.island.elements.lyrics.visible = false;
        run_island_frame(&ctx, &mut app, size, Vec::new()).drop_without_applying_deltas();
        assert!(drain_lyrics_requests(&mut cmd_rx).is_empty());
        assert!(matches!(app.lyrics, LyricsState::Empty));
    }

    #[test]
    fn island_lyrics_ignores_empty_queue_even_with_playback_track() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app_with_rx(&dir);
        let track = seed_track(&mut app, "Song", "Artist", "Album", 180, None);
        app.lyrics = LyricsState::Empty;
        app.request_lyrics_for_current();
        assert_eq!(app.pending_lyrics_request_track(), Some(track.id));
        assert_eq!(drain_lyrics_requests(&mut cmd_rx), vec![track.id]);
        app.queue = Queue::new(false, RepeatMode::Off);
        app.lyrics = LyricsState::Empty;
        let ctx = egui::Context::default();
        let size = app.config.prefs.island.canvas;
        run_island_frame(&ctx, &mut app, size, Vec::new()).drop_without_applying_deltas();
        assert_eq!(
            app.pending_lyrics_request_track(),
            Some(track.id),
            "empty queue must not clear lyrics state every frame"
        );
        assert!(matches!(app.lyrics, LyricsState::Empty));
        assert!(drain_lyrics_requests(&mut cmd_rx).is_empty());
    }

    #[test]
    fn island_viewport_id_is_stable_hash() {
        assert_eq!(
            super::island_viewport_id(),
            egui::ViewportId::from_hash_of("rustidal_island")
        );
        assert_ne!(super::island_viewport_id(), egui::ViewportId::ROOT);
    }

    #[test]
    fn viewport_builder_is_borderless_transparent_topmost_and_hidden_from_taskbar() {
        use egui::WindowLevel;

        let mut prefs = crate::island::IslandPrefs {
            canvas: [480.0, 96.0],
            click_through: true,
            ..Default::default()
        };
        let pos = Pos2::new(120.0, 40.0);

        let builder = super::viewport_builder(&prefs, false, Some(pos));
        assert_eq!(builder.decorations, Some(false));
        assert_eq!(builder.transparent, Some(true));
        assert_eq!(builder.taskbar, Some(false));
        assert_eq!(builder.window_level, Some(WindowLevel::AlwaysOnTop));
        assert_eq!(builder.resizable, Some(false));
        assert_eq!(builder.has_shadow, Some(false));
        assert_eq!(builder.inner_size, Some(egui::vec2(480.0, 96.0)));
        assert_eq!(builder.mouse_passthrough, Some(true));
        assert_eq!(builder.active, Some(false));
        assert_eq!(builder.position, Some(pos));
        assert_eq!(
            builder.title.as_deref(),
            Some(crate::island::ISLAND_VIEWPORT_TITLE)
        );

        // Editing forces mouse passthrough off even when click_through is on.
        let editing_builder = super::viewport_builder(&prefs, true, None);
        assert_eq!(editing_builder.mouse_passthrough, Some(false));
        assert_eq!(editing_builder.position, None);

        prefs.click_through = false;
        let non_passthrough = super::viewport_builder(&prefs, false, None);
        assert_eq!(non_passthrough.mouse_passthrough, Some(false));
    }

    #[test]
    fn sync_viewport_commands_emit_size_and_passthrough_on_changes_and_never_duplicate() {
        use egui::ViewportCommand as Cmd;

        let mut prefs = crate::island::IslandPrefs {
            enabled: true,
            canvas: [400.0, 80.0],
            click_through: true,
            ..Default::default()
        };
        let mut state = super::IslandUiState::default();

        // First enable: size then passthrough, in that order.
        let cmds = super::sync_viewport_commands(&prefs, false, &mut state);
        assert_eq!(
            cmds,
            vec![
                Cmd::InnerSize(egui::vec2(400.0, 80.0)),
                Cmd::MousePassthrough(true)
            ]
        );

        // Unchanged next frame: no duplicate commands.
        assert!(super::sync_viewport_commands(&prefs, false, &mut state).is_empty());

        // Canvas change emits only InnerSize.
        prefs.canvas = [520.0, 100.0];
        assert_eq!(
            super::sync_viewport_commands(&prefs, false, &mut state),
            vec![Cmd::InnerSize(egui::vec2(520.0, 100.0))]
        );
        assert!(super::sync_viewport_commands(&prefs, false, &mut state).is_empty());

        // click_through toggle emits only MousePassthrough.
        prefs.click_through = false;
        assert_eq!(
            super::sync_viewport_commands(&prefs, false, &mut state),
            vec![Cmd::MousePassthrough(false)]
        );
        prefs.click_through = true;
        assert_eq!(
            super::sync_viewport_commands(&prefs, false, &mut state),
            vec![Cmd::MousePassthrough(true)]
        );

        // Entering editing with click_through=true turns passthrough off; leaving turns it back on.
        assert_eq!(
            super::sync_viewport_commands(&prefs, true, &mut state),
            vec![Cmd::MousePassthrough(false)]
        );
        assert_eq!(
            super::sync_viewport_commands(&prefs, false, &mut state),
            vec![Cmd::MousePassthrough(true)]
        );

        // Disabling with an open viewport emits Close once and resets tracking.
        state.native_hwnd = Some(4242);
        state.topmost_assert_at = Some(std::time::Instant::now());
        state.window_drag = Some(super::WindowDragState {
            hwnd: 4242,
            anchor_window: [10, 20],
            anchor_cursor: [30, 40],
        });
        state.canvas_resize = Some(super::CanvasResizeState {
            start_canvas: [400.0, 80.0],
            anchor_cursor: Some([100, 100]),
            start_pointer: None,
        });
        prefs.enabled = false;
        state.viewport_open = true;
        assert_eq!(
            super::sync_viewport_commands(&prefs, false, &mut state),
            vec![Cmd::Close]
        );
        assert!(!state.viewport_open);
        assert_eq!(state.last_inner_size, None);
        assert_eq!(state.last_mouse_passthrough, None);
        assert_eq!(state.native_hwnd, None);
        assert_eq!(state.topmost_assert_at, None);
        assert_eq!(state.window_drag, None);
        assert_eq!(state.canvas_resize, None);

        // Re-enabling outside edit mode keeps click-through passthrough intact.
        prefs.enabled = true;
        assert_eq!(
            super::sync_viewport_commands(&prefs, false, &mut state),
            vec![
                Cmd::InnerSize(egui::vec2(520.0, 100.0)),
                Cmd::MousePassthrough(true),
            ]
        );
        assert!(super::sync_viewport_commands(&prefs, false, &mut state).is_empty());
    }

    #[test]
    fn initial_native_position_uses_saved_recovered_or_default() {
        let monitors = [[0, 0, 1920, 1080], [-1920, 0, 1920, 1080]];
        let primary = [0, 0, 1920, 1080];
        let outer_size = [400, 100];

        let mut prefs = crate::island::IslandPrefs::default();
        assert_eq!(
            super::initial_native_position(&prefs, outer_size, &monitors, primary),
            [760, 24],
            "None position must default to primary top-center with 24px margin"
        );

        for saved in [[1200, 300], [-1500, 40], [1880, 50]] {
            prefs.position = Some(saved);
            assert_eq!(
                super::initial_native_position(&prefs, outer_size, &monitors, primary),
                saved,
                "visible saved position {saved:?} must be kept"
            );
        }

        for offscreen in [[5000, 5000], [-2500, 0], [0, -4000]] {
            prefs.position = Some(offscreen);
            assert_eq!(
                super::initial_native_position(&prefs, outer_size, &monitors, primary),
                [760, 24],
                "offscreen position {offscreen:?} must be relocated"
            );
        }
    }

    #[test]
    fn normal_window_drag_skips_controls_and_progress_only() {
        let mut prefs = crate::island::IslandPrefs {
            canvas: [440.0, 88.0],
            ..Default::default()
        };
        assert!(super::normal_drag_blocked(&prefs, [370.0, 44.0]));
        assert!(super::normal_drag_blocked(&prefs, [150.0, 70.0]));
        assert!(!super::normal_drag_blocked(&prefs, [150.0, 20.0]));
        assert!(!super::normal_drag_blocked(&prefs, [4.0, 4.0]));

        prefs.elements.controls.visible = false;
        prefs.elements.progress.visible = false;
        assert!(!super::normal_drag_blocked(&prefs, [370.0, 44.0]));
        assert!(!super::normal_drag_blocked(&prefs, [150.0, 70.0]));
    }

    #[test]
    fn window_drag_state_updates_position_from_global_cursor() {
        use crate::island::dragged_window_position;

        let drag = super::WindowDragState {
            hwnd: 77,
            anchor_window: [100, 200],
            anchor_cursor: [500, 500],
        };
        assert_eq!(drag.hwnd, 77);
        for (cursor, expected) in [
            ([530, 480], [130, 180]),
            ([600, 550], [200, 250]),
            ([-100, 50], [-500, -250]),
            ([500, 500], [100, 200]),
        ] {
            assert_eq!(drag.position_for_cursor(cursor), expected);
            assert_eq!(
                drag.position_for_cursor(cursor),
                dragged_window_position(drag.anchor_window, drag.anchor_cursor, cursor)
            );
        }
    }

    #[test]
    fn canvas_resize_from_pointer_delta_clamps_spec_and_marks_dirty() {
        use crate::island::{ISLAND_MAX_CANVAS, ISLAND_MIN_CANVAS};

        let dir = tempfile::tempdir().unwrap();
        let mut app = test_app(&dir);
        app.config.prefs.island.enabled = true;
        app.config.prefs.island.canvas = [400.0, 100.0];
        app.island_ui.editing = true;

        // Pointer-delta path (no global cursor anchor).
        let resize = super::CanvasResizeState {
            start_canvas: [400.0, 100.0],
            anchor_cursor: None,
            start_pointer: Some([395.0, 95.0]),
        };
        let grown = resize
            .next_canvas(Some([9999, 9999]), Some([445.0, 125.0]), 2.0)
            .expect("pointer delta available");
        assert_eq!(grown, [450.0, 130.0]);

        let ctx = egui::Context::default();
        super::apply_canvas_resize(&ctx, &mut app, grown);
        assert_eq!(app.config.prefs.island.canvas, [450.0, 130.0]);
        assert!(app.island_ui.prefs_dirty_since.is_some());
        assert_eq!(app.island_ui.last_inner_size, Some([450.0, 130.0]));

        // Physical cursor path converts physical delta to logical via ppp.
        let native_resize = super::CanvasResizeState {
            start_canvas: [450.0, 130.0],
            anchor_cursor: Some([1000, 500]),
            start_pointer: None,
        };
        assert_eq!(
            native_resize.next_canvas(Some([1080, 540]), Some([0.0, 0.0]), 2.0),
            Some([490.0, 150.0])
        );

        // Min and max spec limits are enforced and elements stay inside canvas.
        let shrunk = resize
            .next_canvas(None, Some([-5000.0, -5000.0]), 1.0)
            .unwrap();
        assert_eq!(shrunk, ISLAND_MIN_CANVAS);
        app.island_ui.prefs_dirty_since = None;
        super::apply_canvas_resize(&ctx, &mut app, shrunk);
        assert_eq!(app.config.prefs.island.canvas, ISLAND_MIN_CANVAS);
        assert!(app.island_ui.prefs_dirty_since.is_some());
        for kind in IslandElementKind::ALL {
            let r = app.config.prefs.island.elements.rect(kind);
            assert!(r.x >= 0.0 && r.y >= 0.0);
            assert!(r.x + r.w <= ISLAND_MIN_CANVAS[0] + f32::EPSILON);
            assert!(r.y + r.h <= ISLAND_MIN_CANVAS[1] + f32::EPSILON);
        }

        let maxed = resize
            .next_canvas(None, Some([5000.0, 5000.0]), 1.0)
            .unwrap();
        assert_eq!(maxed, ISLAND_MAX_CANVAS);

        // Edit mode draws the 10x10 accent canvas resize handle flush inside
        // the bottom-right corner so it is fully visible and clickable.
        app.island_ui.prefs_dirty_since = None;
        let canvas = app.config.prefs.island.canvas;
        let (_texts, out) = render_island(&mut app, canvas);
        let expected_handle = Pos2::new((canvas[0] - 10.0).max(0.0), (canvas[1] - 10.0).max(0.0));
        fn is_handle(s: &Shape, min: Pos2) -> bool {
            match s {
                Shape::Rect(r) => {
                    r.fill == crate::ui::theme::ACCENT
                        && (r.rect.width() - 10.0).abs() < 0.5
                        && (r.rect.height() - 10.0).abs() < 0.5
                        && (r.rect.min - min).length() < 0.6
                }
                Shape::Vec(items) => items.iter().any(|s| is_handle(s, min)),
                _ => false,
            }
        }
        assert!(
            out.shapes
                .iter()
                .any(|c| is_handle(&c.shape, expected_handle)),
            "expected 10x10 accent handle near {expected_handle:?}"
        );
        out.drop_without_applying_deltas();
    }

    #[test]
    fn canvas_resize_handle_is_flush_inside_bottom_right_and_press_starts_resize() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = test_app(&dir);
        app.config.prefs.island.enabled = true;
        app.island_ui.editing = true;
        let canvas = app.config.prefs.island.canvas;
        let handle = super::canvas_resize_handle_rect(canvas);
        assert_eq!(
            handle,
            IslandRect::new(canvas[0] - 10.0, canvas[1] - 10.0, 10.0, 10.0)
        );
        assert_eq!(handle.x + handle.w, canvas[0]);
        assert_eq!(handle.y + handle.h, canvas[1]);

        // A point inside the flush inset handle but outside the old
        // half-clipped handle (centered on the corner) must start a resize.
        let ctx = egui::Context::default();
        let pos = Pos2::new(canvas[0] - 8.0, canvas[1] - 8.0);
        pointer_press(&ctx, &mut app, canvas, pos);
        assert!(
            app.island_ui.canvas_resize.is_some(),
            "pressing the flush canvas handle must start a canvas resize"
        );
        pointer_release(&ctx, &mut app, canvas, pos);
        assert!(app.island_ui.canvas_resize.is_none());
    }

    #[test]
    fn editing_is_ignored_when_island_disabled() {
        use egui::ViewportCommand as Cmd;

        let prefs = crate::island::IslandPrefs {
            click_through: true,
            ..Default::default()
        };
        let mut state = super::IslandUiState::default();

        // Not open yet: enabling editing on a disabled island must not open it
        // or emit any size/passthrough commands.
        let cmds = super::sync_viewport_commands(&prefs, true, &mut state);
        assert!(
            cmds.is_empty(),
            "expected no opening commands, got {cmds:?}"
        );
        assert!(!state.viewport_open);
        assert_eq!(state.last_mouse_passthrough, None);

        // Already open: disabling wins over editing and closes once.
        state.viewport_open = true;
        assert_eq!(
            super::sync_viewport_commands(&prefs, true, &mut state),
            vec![Cmd::Close]
        );
        assert!(!state.viewport_open);
    }

    fn count_line_segments(shapes: &[egui::epaint::ClippedShape]) -> usize {
        fn walk(shape: &Shape) -> usize {
            match shape {
                Shape::LineSegment { .. } => 1,
                Shape::Vec(shapes) => shapes.iter().map(walk).sum(),
                _ => 0,
            }
        }
        shapes.iter().map(|c| walk(&c.shape)).sum()
    }

    fn count_stroked_rects(shapes: &[egui::epaint::ClippedShape]) -> usize {
        fn walk(shape: &Shape) -> usize {
            match shape {
                Shape::Rect(r) if r.stroke.width > 0.0 && r.stroke.color.a() > 0 => 1,
                Shape::Vec(shapes) => shapes.iter().map(walk).sum(),
                _ => 0,
            }
        }
        shapes.iter().map(|c| walk(&c.shape)).sum()
    }

    fn pointer_press(ctx: &egui::Context, app: &mut App, size: [f32; 2], pos: Pos2) {
        run_island_frame(
            ctx,
            app,
            size,
            vec![
                Event::PointerMoved(pos),
                Event::PointerButton {
                    pos,
                    button: PointerButton::Primary,
                    pressed: true,
                    modifiers: Modifiers::default(),
                },
            ],
        )
        .drop_without_applying_deltas();
    }

    fn pointer_move(ctx: &egui::Context, app: &mut App, size: [f32; 2], pos: Pos2) {
        run_island_frame(ctx, app, size, vec![Event::PointerMoved(pos)])
            .drop_without_applying_deltas();
    }

    fn pointer_release(ctx: &egui::Context, app: &mut App, size: [f32; 2], pos: Pos2) {
        run_island_frame(
            ctx,
            app,
            size,
            vec![
                Event::PointerMoved(pos),
                Event::PointerButton {
                    pos,
                    button: PointerButton::Primary,
                    pressed: false,
                    modifiers: Modifiers::default(),
                },
            ],
        )
        .drop_without_applying_deltas();
    }

    fn drag_pointer(
        ctx: &egui::Context,
        app: &mut App,
        size: [f32; 2],
        from: Pos2,
        to: Pos2,
    ) -> egui::FullOutput {
        pointer_press(ctx, app, size, from);
        let mid = from + (to - from) * 0.5;
        pointer_move(ctx, app, size, mid);
        pointer_move(ctx, app, size, to);
        pointer_release(ctx, app, size, to);
        // One extra idle frame with button up to observe steady post-drag state.
        run_island_frame(ctx, app, size, Vec::new())
    }

    fn handle_center(rect: IslandRect, corner: ResizeCorner) -> Pos2 {
        let handles = corner_handles(rect, 8.0);
        let (_, handle) = handles
            .into_iter()
            .find(|(c, _)| *c == corner)
            .expect("corner present");
        rect_center(handle)
    }

    fn assert_close(actual: f32, expected: f32, label: &str) {
        assert!(
            (actual - expected).abs() <= 0.5,
            "{label}: expected {expected}, got {actual}"
        );
    }

    #[test]
    fn edit_mode_draws_outlines_and_ghost_for_hidden_elements() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = test_app(&dir);
        app.config.prefs.island.enabled = true;
        app.config.prefs.island.elements.album.visible = false;
        assert!(app.playback.track.is_none() && app.queue.is_empty());
        let s = strings(app.lang);
        let canvas = app.config.prefs.island.canvas;

        let (normal_texts, normal_out) = render_island(&mut app, canvas);
        assert!(!normal_texts.iter().any(|t| t == s.island_element_album));
        assert_eq!(count_line_segments(&normal_out.shapes), 0);
        let normal_strokes = count_stroked_rects(&normal_out.shapes);
        normal_out.drop_without_applying_deltas();

        app.island_ui.editing = true;
        let (edit_texts, edit_out) = render_island(&mut app, canvas);
        assert!(
            edit_texts.iter().any(|t| t == s.island_element_album),
            "missing album ghost label in {edit_texts:?}"
        );
        assert_eq!(
            edit_texts
                .iter()
                .filter(|t| *t == s.island_element_album)
                .count(),
            1,
            "album ghost label must not be drawn twice: {edit_texts:?}"
        );
        assert!(
            count_line_segments(&edit_out.shapes) > 0,
            "expected dashed canvas/ghost outline line segments"
        );
        assert!(
            count_stroked_rects(&edit_out.shapes) > normal_strokes,
            "expected additional element outline strokes in edit mode"
        );
        edit_out.drop_without_applying_deltas();
    }

    #[test]
    fn edit_mode_clips_hidden_progress_ghost_label_to_its_element_rect() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = test_app(&dir);
        app.config.prefs.island.enabled = true;
        let progress = app.config.prefs.island.elements.progress.rect;
        app.config.prefs.island.elements.progress.visible = false;
        app.island_ui.editing = true;
        let s = strings(app.lang);
        let canvas = app.config.prefs.island.canvas;
        let (_texts, out) = render_island(&mut app, canvas);
        fn walk(shape: &Shape, clip: Rect, needle: &str, out: &mut Vec<Rect>) {
            match shape {
                Shape::Text(text) if text.galley.text() == needle => out.push(clip),
                Shape::Vec(shapes) => {
                    for shape in shapes {
                        walk(shape, clip, needle, out);
                    }
                }
                _ => {}
            }
        }
        let mut clips = Vec::new();
        for clipped in &out.shapes {
            walk(
                &clipped.shape,
                clipped.clip_rect,
                s.island_element_progress,
                &mut clips,
            );
        }
        assert!(!clips.is_empty(), "hidden progress ghost label missing");
        let bounds = super::egui_rect(progress).expand(0.5);
        for clip in clips {
            assert!(
                bounds.contains_rect(clip),
                "progress ghost clip {clip:?} escapes {bounds:?}"
            );
        }
        out.drop_without_applying_deltas();
    }

    #[test]
    fn edit_drag_moves_selected_element_and_clamps_to_canvas() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = test_app(&dir);
        app.config.prefs.island.enabled = true;
        app.config
            .prefs
            .island
            .apply_template(IslandTemplate::Square);
        app.config.prefs.island.elements.title.rect = IslandRect::new(10.0, 10.0, 120.0, 30.0);
        app.island_ui.editing = true;
        let size = app.config.prefs.island.canvas;
        let ctx = egui::Context::default();
        run_island_frame(&ctx, &mut app, size, Vec::new()).drop_without_applying_deltas();

        // Plain click inside title selects it without moving it.
        let inside = Pos2::new(40.0, 20.0);
        pointer_press(&ctx, &mut app, size, inside);
        assert_eq!(
            app.island_ui.selected,
            Some(IslandElementKind::Title),
            "click inside title should select it"
        );
        pointer_release(&ctx, &mut app, size, inside);
        assert_close(
            app.config.prefs.island.elements.title.rect.x,
            10.0,
            "click x",
        );
        assert_close(
            app.config.prefs.island.elements.title.rect.y,
            10.0,
            "click y",
        );

        // Drag +40, +25 moves the title by exactly that delta.
        drag_pointer(
            &ctx,
            &mut app,
            size,
            Pos2::new(40.0, 20.0),
            Pos2::new(80.0, 45.0),
        )
        .drop_without_applying_deltas();
        let moved = app.config.prefs.island.elements.title.rect;
        assert_close(moved.x, 50.0, "moved x");
        assert_close(moved.y, 35.0, "moved y");
        assert_close(moved.w, 120.0, "moved w");
        assert_close(moved.h, 30.0, "moved h");
        assert_eq!(app.island_ui.selected, Some(IslandElementKind::Title));
        assert!(app.island_ui.prefs_dirty_since.is_some());

        // Huge negative drag clamps the title to the top-left canvas corner.
        let grab = rect_center(moved);
        let target = Pos2::new(grab.x - 500.0, grab.y - 500.0);
        drag_pointer(&ctx, &mut app, size, grab, target).drop_without_applying_deltas();
        let clamped = app.config.prefs.island.elements.title.rect;
        assert_close(clamped.x, 0.0, "clamped x");
        assert_close(clamped.y, 0.0, "clamped y");
        assert_close(clamped.w, 120.0, "clamped w");
        assert_eq!(app.island_ui.selected, Some(IslandElementKind::Title));
    }

    #[test]
    fn edit_handle_resizes_element_with_min_size_and_canvas_clamp() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = test_app(&dir);
        app.config.prefs.island.enabled = true;
        app.config
            .prefs
            .island
            .apply_template(IslandTemplate::Square);
        app.island_ui.editing = true;
        let size = app.config.prefs.island.canvas;
        let ctx = egui::Context::default();
        run_island_frame(&ctx, &mut app, size, Vec::new()).drop_without_applying_deltas();

        // Click cover to select it.
        let cover_rect = app.config.prefs.island.elements.cover.rect;
        click_at(&ctx, &mut app, size, rect_center(cover_rect));
        assert_eq!(app.island_ui.selected, Some(IslandElementKind::Cover));

        // BottomRight +50,+30 grows width/height.
        let br = handle_center(cover_rect, ResizeCorner::BottomRight);
        drag_pointer(
            &ctx,
            &mut app,
            size,
            br,
            Pos2::new(br.x + 50.0, br.y + 30.0),
        )
        .drop_without_applying_deltas();
        let grown = app.config.prefs.island.elements.cover.rect;
        assert_close(grown.x, cover_rect.x, "BR keeps x");
        assert_close(grown.y, cover_rect.y, "BR keeps y");
        assert_close(grown.w, cover_rect.w + 50.0, "BR grows w");
        assert_close(grown.h, cover_rect.h + 30.0, "BR grows h");

        // BottomRight huge negative delta clamps to Cover min_size (24x24).
        let br2 = handle_center(grown, ResizeCorner::BottomRight);
        drag_pointer(
            &ctx,
            &mut app,
            size,
            br2,
            Pos2::new(br2.x - 1000.0, br2.y - 1000.0),
        )
        .drop_without_applying_deltas();
        let shrunk = app.config.prefs.island.elements.cover.rect;
        assert_close(shrunk.w, 24.0, "min w");
        assert_close(shrunk.h, 24.0, "min h");
        assert!(shrunk.x >= 0.0 && shrunk.y >= 0.0);
        assert!(shrunk.x + shrunk.w <= size[0] + 0.5);
        assert!(shrunk.y + shrunk.h <= size[1] + 0.5);

        // TopLeft drag outward (-10, -12) moves x/y/w/h and anchors bottom-right.
        let tl = handle_center(shrunk, ResizeCorner::TopLeft);
        let br_before = (shrunk.x + shrunk.w, shrunk.y + shrunk.h);
        drag_pointer(
            &ctx,
            &mut app,
            size,
            tl,
            Pos2::new(tl.x - 10.0, tl.y - 12.0),
        )
        .drop_without_applying_deltas();
        let tl_moved = app.config.prefs.island.elements.cover.rect;
        assert_close(tl_moved.x, shrunk.x - 10.0, "TL x");
        assert_close(tl_moved.y, shrunk.y - 12.0, "TL y");
        assert_close(tl_moved.w, shrunk.w + 10.0, "TL w");
        assert_close(tl_moved.h, shrunk.h + 12.0, "TL h");
        assert_close(tl_moved.x + tl_moved.w, br_before.0, "TL anchors right");
        assert_close(tl_moved.y + tl_moved.h, br_before.1, "TL anchors bottom");
    }

    #[test]
    fn edit_mode_blocks_playback_controls_progress_and_canvas_drag() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = test_app(&dir);
        app.config.prefs.island.enabled = true;
        app.config
            .prefs
            .island
            .apply_template(IslandTemplate::Square);
        app.config.prefs.island.elements.progress.visible = true;
        app.config.prefs.island.elements.progress.seek_on_click = true;
        seed_track(&mut app, "Track", "Artist", "Album", 200, None);
        app.playback.status = PlaybackStatus::Paused;
        app.playback.position_base = 40.0;
        app.playback.position_at = None;
        app.playback.current_source = Some(PlaySource::Local(std::path::PathBuf::from(
            "edit-block.flac",
        )));
        let (mut player_rx, _player_tx) = app.install_test_player();
        app.island_ui.editing = true;

        let size = app.config.prefs.island.canvas;
        let ctx = egui::Context::default();
        run_island_frame(&ctx, &mut app, size, Vec::new()).drop_without_applying_deltas();
        drain_player_cmds(&mut player_rx);

        // Clicking progress in edit mode does not seek.
        let progress_center = rect_center(app.config.prefs.island.elements.progress.rect);
        click_at(&ctx, &mut app, size, progress_center);
        assert!((app.playback.position_base - 40.0).abs() <= 0.5);
        assert!(
            !drain_player_cmds(&mut player_rx)
                .iter()
                .any(|cmd| matches!(cmd, PlayerCmd::Seek(_)))
        );

        // Clicking transport buttons in edit mode does not trigger actions.
        let controls = app.config.prefs.island.elements.controls.clone();
        let buttons = control_button_rects(controls.rect, controls.spacing);
        for button in buttons {
            click_at(&ctx, &mut app, size, rect_center(button));
        }
        assert_eq!(app.queue.current().map(|t| t.id), Some(9001));
        assert_eq!(app.playback.status, PlaybackStatus::Paused);
        assert!(drain_player_cmds(&mut player_rx).is_empty());

        // Dragging empty canvas background deselects without moving window or elements.
        let island = &app.config.prefs.island;
        let bg_point = (0..40)
            .flat_map(|ix| (0..40).map(move |iy| [ix as f32 * 8.0 + 4.0, iy as f32 * 8.0 + 4.0]))
            .find(|&p| {
                island.elements.hit_test(p, true).is_none()
                    && corner_handles(island.elements.title.rect, 8.0)
                        .iter()
                        .all(|(_, h)| !h.contains(p))
            })
            .expect("free background point exists");
        app.island_ui.selected = Some(IslandElementKind::Title);
        app.config.prefs.island.position = Some([120, 340]);
        let before_elements = app.config.prefs.island.elements.clone();
        let bg_pos = Pos2::new(bg_point[0], bg_point[1]);
        pointer_press(&ctx, &mut app, size, bg_pos);
        assert_eq!(app.island_ui.selected, None);
        let out = drag_pointer(
            &ctx,
            &mut app,
            size,
            bg_pos,
            Pos2::new(bg_pos.x + 25.0, bg_pos.y + 15.0),
        );
        assert_eq!(app.island_ui.selected, None);
        assert_eq!(app.config.prefs.island.elements, before_elements);
        assert_eq!(app.config.prefs.island.position, Some([120, 340]));
        assert!(app.island_ui.prefs_dirty_since.is_none());
        for viewport_out in out.viewport_output.values() {
            assert!(
                !viewport_out
                    .commands
                    .iter()
                    .any(|cmd| matches!(cmd, egui::ViewportCommand::OuterPosition(_))),
                "background drag must not move native window in edit mode"
            );
        }
        out.drop_without_applying_deltas();

        // Leaving edit mode restores playback control interaction.
        app.set_island_editing(false);
        run_island_frame(&ctx, &mut app, size, Vec::new()).drop_without_applying_deltas();
        click_at(&ctx, &mut app, size, rect_center(buttons[1]));
        assert!(
            drain_player_cmds(&mut player_rx)
                .iter()
                .any(|cmd| matches!(cmd, PlayerCmd::TogglePause)),
            "play/pause click should work again after leaving edit mode"
        );
    }

    #[test]
    fn edit_drag_of_hidden_element_via_ghost_works_if_no_visible_hit() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = test_app(&dir);
        app.config.prefs.island.enabled = true;
        app.config
            .prefs
            .island
            .apply_template(IslandTemplate::Square);
        app.config.prefs.island.elements.album.visible = false;
        // Free area not covered by any visible element in the Square layout.
        app.config.prefs.island.elements.album.rect = IslandRect::new(8.0, 140.0, 130.0, 24.0);
        app.island_ui.editing = true;

        let size = app.config.prefs.island.canvas;
        let ctx = egui::Context::default();
        run_island_frame(&ctx, &mut app, size, Vec::new()).drop_without_applying_deltas();

        let ghost_rect = app.config.prefs.island.elements.album.rect;
        let ghost_center = rect_center(ghost_rect);
        assert!(
            app.config
                .prefs
                .island
                .elements
                .hit_test([ghost_center.x, ghost_center.y], false)
                .is_none(),
            "test setup: ghost center must have no visible element underneath"
        );

        pointer_press(&ctx, &mut app, size, ghost_center);
        assert_eq!(
            app.island_ui.selected,
            Some(IslandElementKind::Album),
            "clicking hidden album ghost selects it"
        );
        let target = Pos2::new(ghost_center.x + 15.0, ghost_center.y + 20.0);
        pointer_move(&ctx, &mut app, size, target);
        pointer_release(&ctx, &mut app, size, target);

        let moved = app.config.prefs.island.elements.album.rect;
        assert_close(moved.x, ghost_rect.x + 15.0, "ghost drag x");
        assert_close(moved.y, ghost_rect.y + 20.0, "ghost drag y");
        assert_eq!(app.island_ui.selected, Some(IslandElementKind::Album));

        // When a visible element overlaps the hidden ghost, the visible wins.
        let time_rect = app.config.prefs.island.elements.time.rect;
        app.config.prefs.island.elements.album.rect = time_rect;
        let overlap_center = rect_center(time_rect);
        pointer_press(&ctx, &mut app, size, overlap_center);
        assert_eq!(
            app.island_ui.selected,
            Some(IslandElementKind::Time),
            "visible element must win hit test over hidden ghost"
        );
        pointer_release(&ctx, &mut app, size, overlap_center);
    }
}
