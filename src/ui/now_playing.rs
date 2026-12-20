//! Now-playing bar pinned to the bottom of the shell (full window width).
//!
//! Every visible label comes from [`crate::i18n::strings`]; this module never
//! hardcodes user-facing copy.

use std::time::Duration;

use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, Layout, Margin, Pos2, Rect, RichText, Sense, Shape,
    Stroke, Vec2,
};

use crate::api::{StreamCodec, StreamInfo};
use crate::app::{App, PlaybackStatus, View};
use crate::config::{RepeatMode, RightPanelTab};
use crate::covers::CoverSize;
use crate::i18n::{self, Strings};
use crate::ui::theme;

/// Height of the bottom panel in points.
pub const NOW_PLAYING_HEIGHT: f32 = 96.0;
/// Repaint cadence while a track is playing so the progress bar advances.
pub const REPAINT_INTERVAL: Duration = Duration::from_millis(250);

/// Formats seconds as `m:ss`, or `h:mm:ss` once the duration reaches an hour.
/// Negative, non-finite or zero values render as `0:00`.
pub fn format_time(secs: f64) -> String {
    let total = if secs.is_finite() && secs > 0.0 {
        secs.floor() as u64
    } else {
        0
    };
    let hours = total / 3600;
    let minutes = (total % 3600) / 60;
    let seconds = total % 60;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

/// Position shown by the seek bar: `base + elapsed_secs` while playing,
/// frozen at `base` otherwise, always clamped to `[0, duration]`.
pub fn interpolated_position(base: f64, elapsed_secs: f64, playing: bool, duration: f64) -> f64 {
    let max = if duration.is_finite() && duration > 0.0 {
        duration
    } else {
        0.0
    };
    if !base.is_finite() {
        return 0.0;
    }
    let elapsed = if playing && !elapsed_secs.is_nan() {
        elapsed_secs.max(0.0)
    } else {
        0.0
    };
    let pos = base + elapsed;
    if pos.is_nan() {
        0.0
    } else {
        pos.clamp(0.0, max)
    }
}

/// Localized quality badge text for the resolved stream.
pub fn quality_badge_text(stream: &StreamInfo, s: &'static Strings) -> String {
    match stream.codec {
        StreamCodec::Flac => {
            let bits = stream
                .delivered
                .bit_depth
                .map(|b| b.to_string())
                .unwrap_or_else(|| "?".to_owned());
            let khz = stream
                .delivered
                .sample_rate
                .map(|rate| {
                    let khz = rate as f64 / 1000.0;
                    if (khz - khz.round()).abs() < 0.001 {
                        format!("{khz:.0}")
                    } else {
                        format!("{khz:.1}")
                    }
                })
                .unwrap_or_else(|| "?".to_owned());
            s.quality_flac
                .replace("{bit_depth}", &bits)
                .replace("{khz}", &khz)
        }
        StreamCodec::Aac => s.quality_aac.replace("{kbps}", "320"),
    }
}

/// Paints the full-width bottom now-playing panel.
pub fn show(ui: &mut egui::Ui, app: &mut App) {
    let s = i18n::strings(app.lang);
    egui::Panel::bottom("now_playing")
        .exact_size(NOW_PLAYING_HEIGHT)
        .resizable(false)
        .show_separator_line(false)
        .frame(
            egui::Frame::new()
                .fill(theme::SURFACE_ELEVATED)
                .inner_margin(Margin::symmetric(20, 12)),
        )
        .show(ui, |ui| bar(ui, app, s));
    if app.playback.status == PlaybackStatus::Playing {
        ui.ctx().request_repaint_after(REPAINT_INTERVAL);
    }
}

fn bar(ui: &mut egui::Ui, app: &mut App, s: &'static Strings) {
    let total_w = ui.available_width();
    let total_h = ui.available_height().max(64.0);
    let gap = 16.0;
    let left_w = (total_w * 0.24).clamp(190.0, 290.0);
    let right_w = (total_w * 0.34).clamp(270.0, 360.0);
    let center_w = (total_w - left_w - right_w - gap * 2.0).max(180.0);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        ui.allocate_ui_with_layout(
            Vec2::new(left_w, total_h),
            Layout::left_to_right(Align::Center),
            |ui| left_section(ui, app, s),
        );
        ui.add_space(gap);
        ui.allocate_ui_with_layout(
            Vec2::new(center_w, total_h),
            Layout::top_down(Align::Center),
            |ui| center_section(ui, app, s, center_w),
        );
        ui.add_space(gap);
        ui.allocate_ui_with_layout(
            Vec2::new(right_w, total_h),
            Layout::left_to_right(Align::Center),
            |ui| right_section(ui, app, s),
        );
    });
}

/// Places `widget` in a fixed `width x height` slot, left-aligned, so
/// truncating labels always measure against the slot width.
fn text_slot(
    ui: &mut egui::Ui,
    width: f32,
    height: f32,
    widget: impl egui::Widget,
) -> egui::Response {
    ui.allocate_ui_with_layout(
        Vec2::new(width, height),
        Layout::left_to_right(Align::Center),
        |ui| ui.add(widget),
    )
    .inner
}

// ---------------------------------------------------------------------------
// Left: cover art + track metadata
// ---------------------------------------------------------------------------

fn left_section(ui: &mut egui::Ui, app: &mut App, s: &'static Strings) {
    let track = app.playback.track.clone();
    let cover = track.as_ref().and_then(|t| t.cover.as_deref());
    crate::ui::widgets::show_cover(
        ui,
        app,
        cover,
        CoverSize::Thumb,
        64.0,
        f32::from(theme::RADIUS_MD),
    );
    ui.add_space(12.0);
    let text_w = (ui.available_width() - 2.0).max(60.0);
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 2.0;
        let Some(t) = track else {
            text_slot(
                ui,
                text_w,
                20.0,
                egui::Label::new(
                    RichText::new(s.now_playing_empty)
                        .font(theme::regular(13.5))
                        .color(theme::TEXT_SECONDARY),
                )
                .truncate(),
            );
            return;
        };
        let album_id = t.album_id;
        let clickable = if album_id.is_some() {
            Sense::click()
        } else {
            Sense::hover()
        };
        let mut open_album = false;

        let title = text_slot(
            ui,
            text_w,
            19.0,
            egui::Label::new(
                RichText::new(&t.title)
                    .font(theme::semibold(14.0))
                    .color(theme::TEXT),
            )
            .truncate()
            .sense(clickable),
        );
        if album_id.is_some() {
            let title = title.on_hover_cursor(egui::CursorIcon::PointingHand);
            if title.clicked() {
                open_album = true;
            }
        }
        if !t.artists.is_empty() {
            text_slot(
                ui,
                text_w,
                16.0,
                egui::Label::new(
                    RichText::new(&t.artists)
                        .font(theme::regular(12.5))
                        .color(theme::TEXT_SECONDARY),
                )
                .truncate(),
            );
        }
        if !t.album.is_empty() {
            let album = text_slot(
                ui,
                text_w,
                16.0,
                egui::Label::new(
                    RichText::new(&t.album)
                        .font(theme::regular(12.0))
                        .color(theme::TEXT_SECONDARY),
                )
                .truncate()
                .sense(clickable),
            );
            if album_id.is_some() {
                let album = album.on_hover_cursor(egui::CursorIcon::PointingHand);
                if album.clicked() {
                    open_album = true;
                }
            }
        }
        if open_album && let Some(id) = album_id {
            app.open_view(View::Album(id));
        }
    });
}

// ---------------------------------------------------------------------------
// Center: transport controls + seek bar
// ---------------------------------------------------------------------------

fn center_section(ui: &mut egui::Ui, app: &mut App, s: &'static Strings, width: f32) {
    let has_track = app.playback.track.is_some();
    ui.add_space(2.0);

    // Transport row: shuffle, previous, play/pause, next, repeat.
    let controls_w = 30.0 * 4.0 + 40.0 + 4.0 * 6.0;
    let pad = ((width - controls_w) / 2.0).max(0.0);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        ui.add_space(pad);

        let shuffle_on = app.queue.shuffle_enabled();
        if icon_button(
            ui,
            30.0,
            s.shuffle,
            shuffle_on,
            has_track,
            paint_shuffle_icon,
        )
        .clicked()
        {
            app.toggle_shuffle_pref();
        }
        if icon_button(ui, 30.0, s.previous, false, has_track, paint_prev_icon).clicked() {
            app.previous_manual();
        }

        if play_pause_button(ui, &app.playback.status, has_track, s).clicked() {
            app.toggle_play_pause();
        }

        if icon_button(ui, 30.0, s.next, false, has_track, paint_next_icon).clicked() {
            app.next_manual();
        }

        let repeat = app.queue.repeat_mode();
        let repeat_label = match repeat {
            RepeatMode::Off => s.repeat_off,
            RepeatMode::Queue => s.repeat_queue,
            RepeatMode::Track => s.repeat_track,
        };
        let repeat_tip = format!("{}: {}", s.repeat, repeat_label);
        let repeat_on = repeat != RepeatMode::Off;
        if icon_button(ui, 30.0, &repeat_tip, repeat_on, has_track, |p, r, c| {
            paint_repeat_icon(p, r, c);
            if repeat == RepeatMode::Track {
                // Distinct "repeat one" badge.
                p.text(
                    r.center() + Vec2::new(0.0, 4.5),
                    Align2::CENTER_CENTER,
                    "1",
                    theme::semibold(9.0),
                    c,
                );
            }
        })
        .clicked()
        {
            app.cycle_repeat_pref();
        }
    });

    ui.add_space(4.0);

    // Seek row: elapsed, slider, total.
    let pos = app.current_position();
    let duration = app.playback.duration.max(0.0);
    let elapsed = format_time(pos);
    let total = format_time(duration);
    let time_w = 38.0;
    // Leave ~16 pt of slack for the slider handle so the row stays centered.
    let slider_w = (width - time_w * 2.0 - 32.0).max(60.0);
    let row_w = time_w * 2.0 + slider_w + 16.0;
    let pad = ((width - row_w) / 2.0).max(0.0);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        ui.add_space(pad);
        text_slot(
            ui,
            time_w,
            16.0,
            egui::Label::new(
                RichText::new(elapsed)
                    .font(theme::regular(11.5))
                    .color(theme::TEXT_SECONDARY),
            ),
        );
        ui.spacing_mut().slider_width = slider_w;
        let enabled = has_track && duration > 0.0;
        let mut value = if enabled {
            pos.clamp(0.0, duration)
        } else {
            0.0
        };
        let slider = egui::Slider::new(&mut value, 0.0..=duration.max(0.001)).show_value(false);
        let response = ui.add_enabled(enabled, slider);
        if response.changed() {
            app.seek_to(value);
        }
        text_slot(
            ui,
            time_w,
            16.0,
            egui::Label::new(
                RichText::new(total)
                    .font(theme::regular(11.5))
                    .color(theme::TEXT_SECONDARY),
            ),
        );
    });
}

fn play_pause_button(
    ui: &mut egui::Ui,
    status: &PlaybackStatus,
    enabled: bool,
    s: &'static Strings,
) -> egui::Response {
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(40.0), sense);
    let hovered = enabled && response.hovered();
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let time = ui.input(|i| i.time) as f32;
    let painter = ui.painter();
    let fill = if !enabled {
        theme::groove()
    } else if hovered {
        theme::ACCENT.gamma_multiply(0.9)
    } else {
        theme::ACCENT
    };
    painter.circle_filled(rect.center(), 18.0, fill);
    let icon_color = if enabled {
        theme::BG
    } else {
        theme::TEXT_SECONDARY.gamma_multiply(0.55)
    };
    match status {
        PlaybackStatus::Loading => paint_spinner(painter, rect, icon_color, time),
        PlaybackStatus::Playing => paint_pause_icon(painter, rect, icon_color),
        _ => paint_play_icon(painter, rect, icon_color),
    }
    let tip = match status {
        PlaybackStatus::Loading => s.common_loading,
        PlaybackStatus::Playing => s.pause,
        _ => s.play,
    };
    response.on_hover_text(tip)
}

// ---------------------------------------------------------------------------
// Right: quality badge, mute/volume, queue and lyrics toggles
// ---------------------------------------------------------------------------

fn right_section(ui: &mut egui::Ui, app: &mut App, s: &'static Strings) {
    let queue_active = app.config.prefs.queue_panel_open
        && app.config.prefs.right_panel_tab == RightPanelTab::Queue;
    let lyrics_active = app.config.prefs.queue_panel_open
        && app.config.prefs.right_panel_tab == RightPanelTab::Lyrics;
    let volume = app.playback.volume;
    let muted = volume == 0;
    let quality = app.playback.quality.clone();
    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
        ui.spacing_mut().item_spacing.x = 6.0;

        if icon_button(ui, 30.0, s.lyrics, lyrics_active, true, paint_lyrics_icon).clicked() {
            app.toggle_lyrics_panel();
        }
        if icon_button(ui, 30.0, s.queue, queue_active, true, paint_queue_icon).clicked() {
            app.toggle_queue_panel();
        }

        ui.spacing_mut().slider_width = 72.0;
        let mut vol = volume.min(100) as u32;
        let response = ui.add(egui::Slider::new(&mut vol, 0..=100).show_value(false));
        if response.changed() {
            app.set_volume(vol.min(100) as u8);
            if !response.dragged() {
                app.persist_prefs();
            }
        } else if response.drag_stopped() {
            app.persist_prefs();
        }

        if icon_button(ui, 28.0, s.mute, muted, true, |p, r, c| {
            paint_volume_icon(p, r, c, muted)
        })
        .clicked()
        {
            app.toggle_mute();
        }

        if let Some(stream) = &quality {
            let text = quality_badge_text(stream, s);
            egui::Frame::new()
                .fill(theme::SURFACE)
                .corner_radius(CornerRadius::same(6))
                .inner_margin(Margin::symmetric(7, 3))
                .show(ui, |ui| {
                    ui.label(
                        RichText::new(text)
                            .font(theme::semibold(10.5))
                            .color(theme::ACCENT),
                    );
                });
        }
    });
}

// ---------------------------------------------------------------------------
// Custom icon buttons + painting helpers
// ---------------------------------------------------------------------------

fn icon_button(
    ui: &mut egui::Ui,
    size: f32,
    tooltip: &str,
    active: bool,
    enabled: bool,
    paint: impl FnOnce(&egui::Painter, Rect, Color32),
) -> egui::Response {
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(size), sense);
    let hovered = enabled && response.hovered();
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let painter = ui.painter();
    if hovered {
        painter.rect_filled(rect, CornerRadius::same(theme::RADIUS_SM), theme::SURFACE);
    }
    let color = if !enabled {
        theme::TEXT_SECONDARY.gamma_multiply(0.45)
    } else if active {
        theme::ACCENT
    } else if hovered {
        theme::TEXT
    } else {
        theme::TEXT_SECONDARY
    };
    paint(painter, rect, color);
    response.on_hover_text(tooltip)
}

fn fill_triangle(p: &egui::Painter, points: [Pos2; 3], color: Color32) {
    p.add(Shape::convex_polygon(points.to_vec(), color, Stroke::NONE));
}

fn paint_play_icon(p: &egui::Painter, rect: Rect, color: Color32) {
    let s = 11.0;
    let c = rect.center();
    fill_triangle(
        p,
        [
            Pos2::new(c.x - s * 0.42, c.y - s * 0.60),
            Pos2::new(c.x + s * 0.62, c.y),
            Pos2::new(c.x - s * 0.42, c.y + s * 0.60),
        ],
        color,
    );
}

fn paint_pause_icon(p: &egui::Painter, rect: Rect, color: Color32) {
    let c = rect.center();
    let bar = Vec2::new(3.6, 12.0);
    p.rect_filled(
        Rect::from_center_size(Pos2::new(c.x - 3.4, c.y), bar),
        CornerRadius::same(1),
        color,
    );
    p.rect_filled(
        Rect::from_center_size(Pos2::new(c.x + 3.4, c.y), bar),
        CornerRadius::same(1),
        color,
    );
}

fn paint_prev_icon(p: &egui::Painter, rect: Rect, color: Color32) {
    let s = 9.0;
    let c = rect.center();
    fill_triangle(
        p,
        [
            Pos2::new(c.x + s * 0.55, c.y - s * 0.60),
            Pos2::new(c.x - s * 0.45, c.y),
            Pos2::new(c.x + s * 0.55, c.y + s * 0.60),
        ],
        color,
    );
    p.rect_filled(
        Rect::from_center_size(Pos2::new(c.x - s * 0.65, c.y), Vec2::new(2.0, s * 1.2)),
        CornerRadius::same(1),
        color,
    );
}

fn paint_next_icon(p: &egui::Painter, rect: Rect, color: Color32) {
    let s = 9.0;
    let c = rect.center();
    fill_triangle(
        p,
        [
            Pos2::new(c.x - s * 0.55, c.y - s * 0.60),
            Pos2::new(c.x + s * 0.45, c.y),
            Pos2::new(c.x - s * 0.55, c.y + s * 0.60),
        ],
        color,
    );
    p.rect_filled(
        Rect::from_center_size(Pos2::new(c.x + s * 0.65, c.y), Vec2::new(2.0, s * 1.2)),
        CornerRadius::same(1),
        color,
    );
}

fn paint_shuffle_icon(p: &egui::Painter, rect: Rect, color: Color32) {
    let c = rect.center();
    let stroke = Stroke::new(1.6, color);
    let w = 8.5;
    let h = 5.0;
    // Top-left -> bottom-right diagonal.
    p.line_segment(
        [Pos2::new(c.x - w, c.y - h), Pos2::new(c.x + w, c.y + h)],
        stroke,
    );
    // Bottom-left -> top-right diagonal.
    p.line_segment(
        [Pos2::new(c.x - w, c.y + h), Pos2::new(c.x + w, c.y - h)],
        stroke,
    );
    // Arrow heads at the right ends.
    for y in [c.y - h, c.y + h] {
        p.line_segment(
            [Pos2::new(c.x + w - 4.0, y - 3.5), Pos2::new(c.x + w, y)],
            stroke,
        );
        p.line_segment(
            [Pos2::new(c.x + w - 4.0, y + 3.5), Pos2::new(c.x + w, y)],
            stroke,
        );
    }
}

fn paint_repeat_icon(p: &egui::Painter, rect: Rect, color: Color32) {
    let c = rect.center();
    let stroke = Stroke::new(1.6, color);
    let w = 8.5;
    let h = 4.5;
    // Top arrow pointing right.
    p.line_segment(
        [Pos2::new(c.x - w, c.y - h), Pos2::new(c.x + w, c.y - h)],
        stroke,
    );
    p.line_segment(
        [
            Pos2::new(c.x + w - 4.0, c.y - h - 3.5),
            Pos2::new(c.x + w, c.y - h),
        ],
        stroke,
    );
    p.line_segment(
        [
            Pos2::new(c.x + w - 4.0, c.y - h + 3.5),
            Pos2::new(c.x + w, c.y - h),
        ],
        stroke,
    );
    // Bottom arrow pointing left.
    p.line_segment(
        [Pos2::new(c.x + w, c.y + h), Pos2::new(c.x - w, c.y + h)],
        stroke,
    );
    p.line_segment(
        [
            Pos2::new(c.x - w + 4.0, c.y + h - 3.5),
            Pos2::new(c.x - w, c.y + h),
        ],
        stroke,
    );
    p.line_segment(
        [
            Pos2::new(c.x - w + 4.0, c.y + h + 3.5),
            Pos2::new(c.x - w, c.y + h),
        ],
        stroke,
    );
}

fn paint_volume_icon(p: &egui::Painter, rect: Rect, color: Color32, muted: bool) {
    let c = rect.center();
    let stroke = Stroke::new(1.5, color);
    // Speaker cone.
    p.rect_filled(
        Rect::from_center_size(Pos2::new(c.x - 4.0, c.y), Vec2::new(3.5, 4.5)),
        CornerRadius::same(1),
        color,
    );
    fill_triangle(
        p,
        [
            Pos2::new(c.x - 2.0, c.y - 5.5),
            Pos2::new(c.x - 2.0, c.y + 5.5),
            Pos2::new(c.x + 2.5, c.y + 2.25),
        ],
        color,
    );
    fill_triangle(
        p,
        [
            Pos2::new(c.x + 2.5, c.y - 2.25),
            Pos2::new(c.x - 2.0, c.y - 5.5),
            Pos2::new(c.x + 2.5, c.y + 2.25),
        ],
        color,
    );
    if muted {
        // Cross for muted state.
        p.line_segment(
            [
                Pos2::new(c.x + 4.5, c.y - 3.5),
                Pos2::new(c.x + 9.0, c.y + 3.5),
            ],
            stroke,
        );
        p.line_segment(
            [
                Pos2::new(c.x + 4.5, c.y + 3.5),
                Pos2::new(c.x + 9.0, c.y - 3.5),
            ],
            stroke,
        );
    } else {
        // Sound waves.
        p.line_segment(
            [Pos2::new(c.x + 5.0, c.y - 2.5), Pos2::new(c.x + 6.5, c.y)],
            stroke,
        );
        p.line_segment(
            [Pos2::new(c.x + 6.5, c.y), Pos2::new(c.x + 5.0, c.y + 2.5)],
            stroke,
        );
        p.line_segment(
            [Pos2::new(c.x + 7.8, c.y - 5.0), Pos2::new(c.x + 10.0, c.y)],
            stroke,
        );
        p.line_segment(
            [Pos2::new(c.x + 10.0, c.y), Pos2::new(c.x + 7.8, c.y + 5.0)],
            stroke,
        );
    }
}

fn paint_queue_icon(p: &egui::Painter, rect: Rect, color: Color32) {
    let c = rect.center();
    let stroke = Stroke::new(1.6, color);
    let left = c.x - 8.5;
    let right = c.x + 8.5;
    for y in [c.y - 5.0, c.y, c.y + 5.0] {
        p.circle_filled(Pos2::new(left + 1.5, y), 1.5, color);
        p.line_segment([Pos2::new(left + 5.5, y), Pos2::new(right, y)], stroke);
    }
}

fn paint_lyrics_icon(p: &egui::Painter, rect: Rect, color: Color32) {
    let c = rect.center();
    let stroke = Stroke::new(1.6, color);
    // Microphone capsule.
    p.rect_filled(
        Rect::from_center_size(Pos2::new(c.x, c.y - 3.5), Vec2::new(6.0, 10.0)),
        CornerRadius::same(3),
        color,
    );
    // Cradle + stem + base.
    let cradle_y = c.y;
    let cradle_r = 6.0;
    let mut cradle = Vec::with_capacity(12);
    for i in 0..=10 {
        let t = i as f32 / 10.0;
        let angle = std::f32::consts::PI * t;
        cradle.push(Pos2::new(
            c.x + angle.cos() * cradle_r,
            cradle_y + angle.sin() * cradle_r * 0.85,
        ));
    }
    p.add(Shape::line(cradle, stroke));
    p.line_segment(
        [
            Pos2::new(c.x, cradle_y + cradle_r * 0.85),
            Pos2::new(c.x, c.y + 8.0),
        ],
        stroke,
    );
    p.line_segment(
        [
            Pos2::new(c.x - 4.0, c.y + 8.0),
            Pos2::new(c.x + 4.0, c.y + 8.0),
        ],
        stroke,
    );
}

fn paint_spinner(p: &egui::Painter, rect: Rect, color: Color32, time: f32) {
    let center = rect.center();
    let radius = 8.0;
    let start = (time * 3.0) % std::f32::consts::TAU;
    let mut points = Vec::with_capacity(20);
    for i in 0..=18 {
        let t = i as f32 / 18.0;
        let angle = start + t * std::f32::consts::TAU * 0.72;
        points.push(center + Vec2::new(angle.cos() * radius, angle.sin() * radius));
    }
    p.add(Shape::line(points, Stroke::new(2.0, color)));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_time_cases() {
        assert_eq!(format_time(0.0), "0:00");
        assert_eq!(format_time(-5.0), "0:00");
        assert_eq!(format_time(f64::NAN), "0:00");
        assert_eq!(format_time(9.99), "0:09");
        assert_eq!(format_time(59.9), "0:59");
        assert_eq!(format_time(60.0), "1:00");
        assert_eq!(format_time(605.0), "10:05");
        assert_eq!(format_time(3599.0), "59:59");
        assert_eq!(format_time(3600.0), "1:00:00");
        assert_eq!(format_time(3661.5), "1:01:01");
        assert_eq!(format_time(7384.0), "2:03:04");
    }

    #[test]
    fn interpolated_position_clamps_and_freezes_when_paused() {
        // Playing: base + elapsed.
        assert!((interpolated_position(10.0, 2.5, true, 100.0) - 12.5).abs() < 1e-9);
        // Paused: elapsed is ignored.
        assert_eq!(interpolated_position(10.0, 2.5, false, 100.0), 10.0);
        // Clamped to [0, duration].
        assert_eq!(interpolated_position(99.0, 5.0, true, 100.0), 100.0);
        assert_eq!(interpolated_position(-3.0, 0.0, false, 100.0), 0.0);
        assert_eq!(interpolated_position(-3.0, 1.0, true, 100.0), 0.0);
        // Unknown/zero duration collapses to zero.
        assert_eq!(interpolated_position(10.0, 2.0, true, 0.0), 0.0);
        // Non-finite inputs never leak NaN/inf into the UI.
        assert_eq!(interpolated_position(f64::NAN, 1.0, true, 100.0), 0.0);
        assert_eq!(interpolated_position(10.0, f64::NAN, true, 100.0), 10.0);
        assert_eq!(
            interpolated_position(10.0, f64::INFINITY, true, 100.0),
            100.0
        );
    }

    #[test]
    fn quality_badge_formats_flac_and_aac() {
        use crate::api::{DeliveredQuality, StreamTier};
        use crate::i18n::Language;

        let es = i18n::strings(Language::Es);
        let en = i18n::strings(Language::En);
        let flac = StreamInfo {
            urls: vec![],
            codec: StreamCodec::Flac,
            tier: StreamTier::Lossless,
            delivered: DeliveredQuality {
                bit_depth: Some(24),
                sample_rate: Some(96000),
            },
        };
        assert_eq!(quality_badge_text(&flac, es), "FLAC 24-bit · 96 kHz");
        assert_eq!(quality_badge_text(&flac, en), "FLAC 24-bit · 96 kHz");

        let cd = StreamInfo {
            delivered: DeliveredQuality {
                bit_depth: Some(16),
                sample_rate: Some(44100),
            },
            ..flac.clone()
        };
        assert_eq!(quality_badge_text(&cd, en), "FLAC 16-bit · 44.1 kHz");

        let unknown = StreamInfo {
            delivered: DeliveredQuality::default(),
            ..flac
        };
        assert_eq!(quality_badge_text(&unknown, en), "FLAC ?-bit · ? kHz");

        let aac = StreamInfo {
            urls: vec![],
            codec: StreamCodec::Aac,
            tier: StreamTier::High,
            delivered: DeliveredQuality::default(),
        };
        assert_eq!(quality_badge_text(&aac, es), "AAC 320");
        assert_eq!(quality_badge_text(&aac, en), "AAC 320");
    }

    #[test]
    fn bar_renders_restored_track_at_min_and_default_window_sizes() {
        use crate::app::{App, LoginUiState};
        use crate::config::{APP_DIR, Config, ConfigWriter, Paths};
        use crate::i18n::Language;
        use crate::queue::{Queue, QueueTrack};
        use crate::session::{self, SessionFile};

        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(
            dir.path().join("roaming").join(APP_DIR),
            dir.path().join("local").join(APP_DIR),
        );
        let mut queue = Queue::new(false, RepeatMode::Off);
        let track = QueueTrack {
            id: 5,
            title: "Blue Monday".into(),
            artists: "New Order".into(),
            album: "Power, Corruption & Lies".into(),
            album_id: Some(3),
            duration: 450,
            ..QueueTrack::default()
        };
        queue.play_now(&[track], 0);
        let config = Config {
            access_token: Some("access".into()),
            refresh_token: Some("refresh".into()),
            expires_at: Some("2030-01-01T00:00:00Z".into()),
            user_id: Some(1),
            ..Config::default()
        };
        crate::config::save_config(&paths, &config).unwrap();
        session::save_session(
            &paths,
            &SessionFile {
                queue: queue.snapshot(),
                position_secs: 30.0,
                owner_user_id: Some(1),
            },
        )
        .unwrap();
        let (cmds, _cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (_event_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let writer = ConfigWriter::spawn(paths.clone());
        let mut app = App::new_for_tests(
            paths,
            config,
            Language::En,
            crate::api::ApiHandle { cmds },
            api_rx,
            writer,
            LoginUiState::Idle,
        );
        assert_eq!(app.playback.status, PlaybackStatus::Paused);
        assert_eq!(app.playback.track.as_ref().map(|t| t.id), Some(5));

        let ctx = egui::Context::default();
        for (width, height) in [(1024.0_f32, 680.0_f32), (1280.0, 800.0)] {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(width, height))),
                ..Default::default()
            };
            let output = ctx.run_ui(input, |ui| crate::ui::shell::show(ui, &mut app));
            output.drop_without_applying_deltas();
            assert_eq!(app.playback.status, PlaybackStatus::Paused);
        }
    }

    #[test]
    fn bar_renders_cached_cover_for_restored_track() {
        use crate::app::{App, LoginUiState};
        use crate::config::{APP_DIR, Config, ConfigWriter, Paths};
        use crate::i18n::Language;
        use crate::queue::{Queue, QueueTrack};
        use crate::session::{self, SessionFile};

        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::at(
            dir.path().join("roaming").join(APP_DIR),
            dir.path().join("local").join(APP_DIR),
        );
        // Loopback URL (served from the pre-populated cache below) so even a
        // regression that requeues could not reach a real network host.
        let cover = "http://127.0.0.1:9/now-playing-cover.jpg";
        let mut queue = Queue::new(false, RepeatMode::Off);
        queue.play_now(
            &[QueueTrack {
                id: 7,
                title: "Blue Monday".into(),
                artists: "New Order".into(),
                album: "Power, Corruption & Lies".into(),
                album_id: Some(3),
                cover: Some(cover.into()),
                duration: 450,
                ..QueueTrack::default()
            }],
            0,
        );
        let config = Config {
            access_token: Some("access".into()),
            refresh_token: Some("refresh".into()),
            expires_at: Some("2030-01-01T00:00:00Z".into()),
            user_id: Some(1),
            ..Config::default()
        };
        crate::config::save_config(&paths, &config).unwrap();
        session::save_session(
            &paths,
            &SessionFile {
                queue: queue.snapshot(),
                position_secs: 12.0,
                owner_user_id: Some(1),
            },
        )
        .unwrap();
        let (cmds, _cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (_event_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let writer = ConfigWriter::spawn(paths.clone());
        let mut app = App::new_for_tests(
            paths,
            config,
            Language::En,
            crate::api::ApiHandle { cmds },
            api_rx,
            writer,
            LoginUiState::Idle,
        );
        assert_eq!(
            app.playback.track.as_ref().and_then(|t| t.cover.as_deref()),
            Some(cover)
        );
        assert_eq!(app.playback.status, PlaybackStatus::Paused);

        // Pre-populate the disk cache with a real tiny JPEG so the bar renders
        // the cached image instead of the placeholder (no network involved).
        let mut jpeg = Vec::new();
        image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            8,
            8,
            image::Rgba([0x3D, 0xD6, 0xF5, 0xFF]),
        ))
        .write_to(
            &mut std::io::Cursor::new(&mut jpeg),
            image::ImageFormat::Jpeg,
        )
        .unwrap();
        let cover_path = app.covers.cover_path(cover, CoverSize::Thumb);
        std::fs::write(&cover_path, jpeg).unwrap();

        let ctx = egui::Context::default();
        egui_extras::install_image_loaders(&ctx);
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        let mut decoded = false;
        loop {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(1280.0, 800.0))),
                ..Default::default()
            };
            let output = ctx.run_ui(input, |ui| crate::ui::shell::show(ui, &mut app));
            if output
                .textures_delta
                .set
                .values()
                .flatten()
                .any(|delta| delta.image.resolution() == [8, 8])
            {
                decoded = true;
            }
            output.drop_without_applying_deltas();
            if decoded {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "cached cover was never decoded into a texture"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(decoded);
        assert_eq!(app.playback.status, PlaybackStatus::Paused);
    }
}
