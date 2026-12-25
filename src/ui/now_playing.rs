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
use crate::app::{App, PlaybackStatus};
use crate::config::{RepeatMode, RightPanelTab};
use crate::covers::CoverSize;
use crate::i18n::{self, Strings};
use crate::ui::theme;

/// Height of the bottom panel in points (includes the floating dock margin).
pub const NOW_PLAYING_HEIGHT: f32 = 108.0;
const DOCK_MARGIN_X: i8 = 14;
const NOW_PLAYING_MARGIN_Y: i8 = 8;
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

/// Paints the full-width bottom panel with the floating now-playing dock.
pub fn show(ui: &mut egui::Ui, app: &mut App) {
    let s = i18n::strings(app.lang);
    app.ensure_playback_details();
    let palette = app
        .playback
        .track
        .as_ref()
        .and_then(|track| app.palette_for_cover(track.cover.as_deref(), CoverSize::Thumb));
    egui::Panel::bottom("now_playing")
        .exact_size(NOW_PLAYING_HEIGHT)
        .resizable(false)
        .show_separator_line(false)
        .frame(
            egui::Frame::new()
                .fill(theme::BG)
                .inner_margin(Margin::symmetric(DOCK_MARGIN_X, NOW_PLAYING_MARGIN_Y)),
        )
        .show(ui, |ui| {
            egui::Frame::new()
                .fill(theme::dock_fill(palette.as_ref()))
                .stroke(Stroke::new(1.0, theme::dock_stroke(palette.as_ref())))
                .corner_radius(CornerRadius::same(theme::RADIUS_XL))
                .shadow(theme::card_shadow())
                .inner_margin(Margin::symmetric(16, 10))
                .show(ui, |ui| {
                    let width = ui.available_width();
                    ui.set_min_width(width);
                    bar(ui, app, s);
                });
        });
    if app.playback.status == PlaybackStatus::Playing {
        ui.ctx().request_repaint_after(REPAINT_INTERVAL);
    }
}

fn bar(ui: &mut egui::Ui, app: &mut App, s: &'static Strings) {
    let total_w = ui.available_width();
    let total_h = ui.available_height().max(64.0);
    let gap = 16.0;
    let left_w = (total_w * 0.24).clamp(190.0, 296.0);
    let right_w = (total_w * 0.34).clamp(270.0, 360.0);
    let center_w = (total_w - left_w - right_w - gap * 2.0).max(180.0);
    let (rect, _) = ui.allocate_exact_size(Vec2::new(total_w, total_h), Sense::hover());
    let left_rect = Rect::from_min_size(rect.min, Vec2::new(left_w, total_h));
    let center_rect = Rect::from_min_size(
        Pos2::new(left_rect.right() + gap, rect.top()),
        Vec2::new(center_w, total_h),
    );
    let right_rect = Rect::from_min_size(
        Pos2::new(rect.right() - right_w, rect.top()),
        Vec2::new(right_w, total_h),
    );

    let mut left_ui = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(left_rect)
            .layout(Layout::left_to_right(Align::Center))
            .id_salt("now_playing_left"),
    );
    left_section(&mut left_ui, app, s);

    let mut center_ui = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(center_rect)
            .layout(Layout::top_down(Align::Center))
            .id_salt("now_playing_center"),
    );
    center_section(&mut center_ui, app, s, center_w);

    let mut right_ui = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(right_rect)
            .layout(Layout::left_to_right(Align::Center))
            .id_salt("now_playing_right"),
    );
    right_section(&mut right_ui, app, s);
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

/// Same fixed slot as [`text_slot`] but renders a clickable text link
/// (pointer cursor, focus ring, Enter/Space activation and tooltip).
fn link_slot(
    ui: &mut egui::Ui,
    width: f32,
    height: f32,
    text: &str,
    font: egui::FontId,
    color: Color32,
    hover_color: Color32,
) -> egui::Response {
    ui.allocate_ui_with_layout(
        Vec2::new(width, height),
        Layout::left_to_right(Align::Center),
        |ui| {
            ui.set_max_width(width);
            crate::ui::controls::text_link(ui, text, font, color, hover_color)
        },
    )
    .inner
}

fn left_section(ui: &mut egui::Ui, app: &mut App, s: &'static Strings) {
    let track = app.playback.track.clone();
    let cover = track.as_ref().and_then(|t| t.cover.as_deref());
    crate::ui::widgets::show_cover(
        ui,
        app,
        cover,
        CoverSize::Thumb,
        62.0,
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
        let mut open_info = false;
        let mut open_artist: Option<(u64, String)> = None;
        let mut open_album = false;

        // Title: opens the song info view.
        let title = link_slot(
            ui,
            text_w,
            19.0,
            &t.title,
            theme::semibold(14.0),
            theme::TEXT,
            theme::ACCENT_HOVER,
        )
        .on_hover_text(s.track_info_tooltip);
        if title.clicked() {
            open_info = true;
        }

        // Artists: clickable when the primary artist id is known.
        if !t.artists.is_empty() {
            if let Some(artist_id) = t.artist_id {
                let artist = link_slot(
                    ui,
                    text_w,
                    16.0,
                    &t.artists,
                    theme::regular(12.5),
                    theme::TEXT_SECONDARY,
                    theme::ACCENT_HOVER,
                )
                .on_hover_text(s.go_to_artist);
                if artist.clicked() {
                    let name = if t.artist.trim().is_empty() {
                        t.artists.clone()
                    } else {
                        t.artist.clone()
                    };
                    open_artist = Some((artist_id, name));
                }
            } else {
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
        }

        if !t.album.is_empty() {
            let album = if album_id.is_some() {
                link_slot(
                    ui,
                    text_w,
                    16.0,
                    &t.album,
                    theme::regular(12.0),
                    theme::TEXT_MUTED,
                    theme::ACCENT,
                )
                .on_hover_text(s.go_to_album)
            } else {
                text_slot(
                    ui,
                    text_w,
                    16.0,
                    egui::Label::new(
                        RichText::new(&t.album)
                            .font(theme::regular(12.0))
                            .color(theme::TEXT_MUTED),
                    )
                    .truncate(),
                )
            };
            if album_id.is_some() && album.clicked() {
                open_album = true;
            }
        }

        if open_info {
            app.open_track(t.id);
        } else if let Some((id, name)) = open_artist {
            app.open_artist(id, name);
        } else if open_album && let Some(id) = album_id {
            app.open_album(id);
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
    let controls_w = 30.0 * 4.0 + 42.0 + 4.0 * 6.0;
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
                    .color(theme::TEXT_MUTED),
            ),
        );
        ui.spacing_mut().slider_width = slider_w;
        let enabled = has_track && duration > 0.0;
        let mut value = if enabled {
            pos.clamp(0.0, duration)
        } else {
            0.0
        };
        let response =
            crate::ui::controls::slider(ui, &mut value, 0.0..=duration.max(0.001), enabled);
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
                    .color(theme::TEXT_MUTED),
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
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(42.0), sense);
    let hovered = enabled && response.hovered();
    let pressed = enabled && response.is_pointer_button_down_on();
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let time = ui.input(|i| i.time) as f32;
    let painter = ui.painter();
    let fill = if !enabled {
        theme::GROOVE
    } else if pressed {
        theme::ACCENT_PRESSED
    } else if hovered {
        theme::ACCENT_HOVER
    } else {
        theme::ACCENT
    };
    let center = rect.center();
    if enabled {
        painter.circle_stroke(center, 20.0, Stroke::new(1.0, theme::accent_outline()));
    }
    painter.circle_filled(center, 19.0, fill);
    let icon_color = if enabled {
        theme::BG
    } else {
        theme::TEXT_MUTED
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
    if enabled {
        crate::ui::controls::focus_ring(ui, &response, rect.shrink(3.0), 20);
    }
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
        let mut vol = volume.min(100) as f64;
        let response = crate::ui::controls::slider(ui, &mut vol, 0.0..=100.0, true);
        if response.changed() {
            app.set_volume(vol.round().clamp(0.0, 100.0) as u8);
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
            crate::ui::widgets::badge_pill(
                ui,
                &text,
                theme::SURFACE,
                Stroke::new(1.0, theme::BORDER_STRONG),
                theme::ACCENT,
                theme::semibold(10.5),
            );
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
    let pressed = enabled && response.is_pointer_button_down_on();
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let painter = ui.painter();
    let pill = rect.shrink(1.0);
    if active && enabled {
        painter.rect_filled(
            pill,
            CornerRadius::same(theme::RADIUS_SM),
            theme::ACCENT_SOFT,
        );
        painter.rect_stroke(
            pill,
            CornerRadius::same(theme::RADIUS_SM),
            Stroke::new(1.0, theme::accent_outline()),
            egui::StrokeKind::Inside,
        );
    } else if pressed {
        painter.rect_filled(
            pill,
            CornerRadius::same(theme::RADIUS_SM),
            theme::ACTIVE_FILL,
        );
    } else if hovered {
        painter.rect_filled(
            pill,
            CornerRadius::same(theme::RADIUS_SM),
            theme::SURFACE_HOVER,
        );
        painter.rect_stroke(
            pill,
            CornerRadius::same(theme::RADIUS_SM),
            Stroke::new(1.0, theme::BORDER),
            egui::StrokeKind::Inside,
        );
    }
    let color = if !enabled {
        theme::TEXT_MUTED.gamma_multiply(0.65)
    } else if active {
        theme::ACCENT
    } else if hovered {
        theme::TEXT
    } else {
        theme::TEXT_SECONDARY
    };
    paint(painter, rect, color);
    if enabled {
        crate::ui::controls::focus_ring(ui, &response, rect, theme::RADIUS_SM);
    }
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
    use crate::queue::QueueTrack;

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

    fn dock_test_app(
        dir: &tempfile::TempDir,
        track: Option<QueueTrack>,
    ) -> (
        App,
        tokio::sync::mpsc::UnboundedReceiver<crate::api::worker::WorkerCmd>,
    ) {
        use crate::app::{App, LoginUiState};
        use crate::config::{APP_DIR, Config, ConfigWriter, Paths};
        use crate::i18n::Language;

        let paths = Paths::at(
            dir.path().join("roaming").join(APP_DIR),
            dir.path().join("local").join(APP_DIR),
        );
        let config = Config {
            access_token: Some("access".into()),
            refresh_token: Some("refresh".into()),
            expires_at: Some("2030-01-01T00:00:00Z".into()),
            user_id: Some(1),
            ..Config::default()
        };
        let (cmds, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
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
        if let Some(track) = track {
            app.queue.play_now(std::slice::from_ref(&track), 0);
            app.playback.track = Some(track);
            app.playback.status = PlaybackStatus::Paused;
        }
        (app, cmd_rx)
    }

    fn dock_input() -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(1280.0, 800.0))),
            ..Default::default()
        }
    }

    fn dock_output(ctx: &egui::Context, app: &mut App) -> egui::FullOutput {
        ctx.run_ui(dock_input(), |ui| show(ui, app))
            .drop_without_applying_deltas();
        ctx.run_ui(dock_input(), |ui| show(ui, app))
    }

    fn shape_texts(output: &egui::FullOutput) -> Vec<String> {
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

    fn shape_text_center(output: &egui::FullOutput, needle: &str) -> Option<Pos2> {
        fn walk(shape: &Shape, needle: &str, out: &mut Option<Pos2>) {
            match shape {
                Shape::Text(text) => {
                    if out.is_none() && text.galley.text() == needle {
                        *out = Some(text.pos + text.galley.size() / 2.0);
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
        let mut found = None;
        for clipped in &output.shapes {
            walk(&clipped.shape, needle, &mut found);
        }
        found
    }

    fn click_dock_text(ctx: &egui::Context, app: &mut App, needle: &str) {
        let output = dock_output(ctx, app);
        let pos = shape_text_center(&output, needle).unwrap_or_else(|| {
            panic!(
                "dock text {needle:?} not rendered; texts: {:?}",
                shape_texts(&output)
            )
        });
        output.drop_without_applying_deltas();
        for pressed in [true, false] {
            let input = egui::RawInput {
                events: vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::default(),
                    },
                ],
                ..dock_input()
            };
            ctx.run_ui(input, |ui| show(ui, app))
                .drop_without_applying_deltas();
        }
    }

    fn drain_api_requests(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<crate::api::worker::WorkerCmd>,
    ) -> Vec<(u64, crate::api::ApiRequest)> {
        let mut out = Vec::new();
        while let Ok(crate::api::worker::WorkerCmd::Request { id, req }) = rx.try_recv() {
            out.push((id, req));
        }
        out
    }

    #[test]
    fn dock_title_opens_song_info_and_artist_opens_artist_view() {
        use crate::app::View;
        use crate::queue::QueueTrack;

        let cover = "http://127.0.0.1:9/dock-cover.jpg";
        let track = QueueTrack {
            id: 42,
            title: "Blue Monday".into(),
            artists: "New Order".into(),
            artist: "New Order".into(),
            artist_id: Some(88),
            album: "Power, Corruption & Lies".into(),
            album_id: Some(3),
            cover: Some(cover.into()),
            duration: 450,
            ..QueueTrack::default()
        };

        let dir = tempfile::tempdir().unwrap();
        let (mut app, _cmd_rx) = dock_test_app(&dir, Some(track.clone()));
        let ctx = egui::Context::default();
        let output = dock_output(&ctx, &mut app);
        let texts = shape_texts(&output);
        output.drop_without_applying_deltas();
        for expected in ["Blue Monday", "New Order", "Power, Corruption & Lies"] {
            assert!(texts.iter().any(|text| text == expected), "{texts:?}");
        }
        click_dock_text(&ctx, &mut app, "Blue Monday");
        assert_eq!(app.view, View::Track(42));

        let dir_artist = tempfile::tempdir().unwrap();
        let (mut app_artist, _rx_artist) = dock_test_app(&dir_artist, Some(track.clone()));
        let ctx_artist = egui::Context::default();
        click_dock_text(&ctx_artist, &mut app_artist, "New Order");
        assert_eq!(
            app_artist.view,
            View::Artist {
                id: 88,
                name: "New Order".into()
            }
        );

        let dir_album = tempfile::tempdir().unwrap();
        let (mut app_album, _rx_album) = dock_test_app(&dir_album, Some(track));
        let ctx_album = egui::Context::default();
        click_dock_text(&ctx_album, &mut app_album, "Power, Corruption & Lies");
        assert_eq!(app_album.view, View::Album(3));
    }

    #[test]
    fn dock_enriches_missing_cover_and_artist_from_track_details() {
        use crate::api::{Album, ApiEvent, ApiPayload, ApiRequest, ArtistRef, Track};
        use crate::queue::QueueTrack;

        let track = QueueTrack {
            id: 77,
            title: "Song".into(),
            artists: "Unknown".into(),
            artist: String::new(),
            artist_id: None,
            album: "Album".into(),
            album_id: Some(5),
            cover: None,
            duration: 180,
            ..QueueTrack::default()
        };
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = dock_test_app(&dir, Some(track));
        let ctx = egui::Context::default();

        // The rendered dock asks once for the missing metadata.
        let output = dock_output(&ctx, &mut app);
        output.drop_without_applying_deltas();
        let reqs = drain_api_requests(&mut cmd_rx);
        let req_id = reqs
            .iter()
            .find_map(|(id, req)| match req {
                ApiRequest::TrackDetails { id: track_id } if *track_id == 77 => Some(*id),
                _ => None,
            })
            .unwrap_or_else(|| panic!("dock must request missing TrackDetails: {reqs:?}"));

        // Rendering again while the request is in flight neither duplicates it
        // nor retries after a failure.
        let output = dock_output(&ctx, &mut app);
        output.drop_without_applying_deltas();
        assert!(drain_api_requests(&mut cmd_rx).is_empty());

        let cover = "https://resources.tidal.com/images/abc/640x640.jpg";
        // The first credit has no id; the navigable name and id must both come
        // from the second credit instead of mixing "Ghost Writer" with id 88.
        let resolved = Track {
            id: 77,
            title: "Song".into(),
            duration: 180,
            artist: Some(ArtistRef {
                id: None,
                name: "Ghost Writer".into(),
            }),
            artists: vec![
                ArtistRef {
                    id: None,
                    name: "Ghost Writer".into(),
                },
                ArtistRef {
                    id: Some(88),
                    name: "New Order".into(),
                },
            ],
            album: Some(Album {
                id: 5,
                title: "Album".into(),
                cover: Some(cover.into()),
                ..Album::default()
            }),
            ..Track::default()
        };
        app.handle_api_event(ApiEvent::Response {
            id: req_id,
            session_generation: 1,
            result: Ok(ApiPayload::TrackDetail {
                track: resolved,
                cover: Some(cover.into()),
            }),
        });
        let current = app.playback.track.as_ref().expect("current track");
        assert_eq!(current.cover.as_deref(), Some(cover));
        assert_eq!(current.artist_id, Some(88));
        assert_eq!(current.artist, "New Order");
        assert_eq!(current.album_id, Some(5));
        assert_eq!(app.view, crate::app::View::Home);

        // A failed optional enrichment leaves the dock usable and never
        // flips the shell offline or retries every frame.
        let dir_fail = tempfile::tempdir().unwrap();
        let (mut app_fail, mut rx_fail) = dock_test_app(
            &dir_fail,
            Some(QueueTrack {
                id: 78,
                title: "Other".into(),
                ..QueueTrack::default()
            }),
        );
        let ctx_fail = egui::Context::default();
        let output = dock_output(&ctx_fail, &mut app_fail);
        output.drop_without_applying_deltas();
        let req_id = drain_api_requests(&mut rx_fail)
            .into_iter()
            .find_map(|(id, req)| match req {
                ApiRequest::TrackDetails { id: 78 } => Some(id),
                _ => None,
            })
            .expect("failed track details request");
        app_fail.handle_api_event(ApiEvent::Response {
            id: req_id,
            session_generation: 1,
            result: Err(crate::api::ApiError::Transport("offline".into())),
        });
        assert!(
            !app_fail.offline,
            "optional dock enrichment must not mark offline"
        );
        assert_eq!(
            app_fail.playback.track.as_ref().map(|t| t.cover.clone()),
            Some(None)
        );
        let output = dock_output(&ctx_fail, &mut app_fail);
        output.drop_without_applying_deltas();
        assert!(
            drain_api_requests(&mut rx_fail).is_empty(),
            "a failed enrichment must not be retried every frame"
        );
    }
}
