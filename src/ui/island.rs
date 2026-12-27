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
    BadgeElement, CoverElement, IslandElementKind, IslandPrefs, IslandRect, PresetError, TextAlign,
    TextElement, TextWeight, TimeElement, control_button_rects, format_time_value,
    lyric_display_lines, progress_fraction, seek_target,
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
    _track: Option<&QueueTrack>,
) {
    let el = &prefs.elements.progress;
    if !el.visible {
        return;
    }
    let rect = egui_rect(el.rect);
    if rect.width() <= 0.0 || rect.height() <= 0.0 {
        return;
    }

    let duration = app.playback.duration;
    let fraction = progress_fraction(app.current_position(), duration);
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
            && duration.is_finite()
            && duration > 0.0
            && let Some(pos) = response
                .interact_pointer_pos()
                .or_else(|| ui.input(|i| i.pointer.interact_pos()))
        {
            let local = ((pos.x - rect.left()) / rect.width()).clamp(0.0, 1.0);
            app.seek_to(seek_target(local, duration));
        }
    }
}

fn show_lyrics(ui: &mut egui::Ui, app: &mut App, prefs: &IslandPrefs, track: Option<&QueueTrack>) {
    let el = &prefs.elements.lyrics;
    let editing = app.island_ui.editing;

    // Request before borrowing `app.lyrics` for rendering; the request moves
    // the state to `Loading` (and `request_lyrics_for_current` also dedups by
    // track id), so subsequent frames never re-send the same request.
    if el.visible && track.is_some() && matches!(app.lyrics, LyricsState::Empty) {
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
        .with_mouse_passthrough(prefs.click_through && !editing);
    if let Some(position) = position {
        builder = builder.with_position(position);
    }
    builder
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
        if state.viewport_open {
            commands.push(egui::ViewportCommand::Close);
            state.viewport_open = false;
        }
        return commands;
    }

    let effective_editing = editing && prefs.enabled;
    let inner_size = [prefs.canvas[0], prefs.canvas[1]];
    if state.last_inner_size != Some(inner_size) {
        commands.push(egui::ViewportCommand::InnerSize(egui::vec2(
            inner_size[0],
            inner_size[1],
        )));
        state.last_inner_size = Some(inner_size);
    }

    let mouse_passthrough = prefs.click_through && !effective_editing;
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
        for cmd in sync_viewport_commands(&prefs, app.island_ui.editing, &mut app.island_ui) {
            ctx.send_viewport_cmd_to(id, cmd);
        }
        return;
    }

    let editing = app.island_ui.editing && prefs.enabled;
    #[cfg(target_os = "windows")]
    let position = {
        // Task 11 native shim positions the window on Windows.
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

    for cmd in sync_viewport_commands(&prefs, editing, &mut app.island_ui) {
        ctx.send_viewport_cmd_to(id, cmd);
    }
    app.island_ui.viewport_open = true;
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
        IslandRect, IslandTemplate, TimeFormat, control_button_rects, format_time_value,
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
    fn island_progress_click_ignores_zero_or_unknown_duration() {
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
        run_island_frame(&ctx, &mut app, size, Vec::new()).drop_without_applying_deltas();

        for duration in [0.0, f64::NAN] {
            app.playback.duration = duration;
            app.playback.position_base = 25.0;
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

        let mut prefs = crate::island::IslandPrefs::default();
        prefs.canvas = [480.0, 96.0];
        prefs.click_through = true;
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

        let mut prefs = crate::island::IslandPrefs::default();
        prefs.enabled = true;
        prefs.canvas = [400.0, 80.0];
        prefs.click_through = true;
        let mut state = super::IslandUiState::default();

        // First enable: size then passthrough, in that order.
        let cmds = super::sync_viewport_commands(&prefs, false, &mut state);
        assert_eq!(
            cmds,
            vec![Cmd::InnerSize(egui::vec2(400.0, 80.0)), Cmd::MousePassthrough(true)]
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
        prefs.enabled = false;
        state.viewport_open = true;
        assert_eq!(
            super::sync_viewport_commands(&prefs, false, &mut state),
            vec![Cmd::Close]
        );
        assert!(!state.viewport_open);
        assert_eq!(state.last_inner_size, None);
        assert_eq!(state.last_mouse_passthrough, None);
        assert!(super::sync_viewport_commands(&prefs, false, &mut state).is_empty());
    }

    #[test]
    fn editing_is_ignored_when_island_disabled() {
        use egui::ViewportCommand as Cmd;

        let mut prefs = crate::island::IslandPrefs::default();
        prefs.enabled = false;
        prefs.click_through = true;
        let mut state = super::IslandUiState::default();

        // Not open yet: enabling editing on a disabled island must not open it
        // or emit any size/passthrough commands.
        let cmds = super::sync_viewport_commands(&prefs, true, &mut state);
        assert!(cmds.is_empty(), "expected no opening commands, got {cmds:?}");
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
}
