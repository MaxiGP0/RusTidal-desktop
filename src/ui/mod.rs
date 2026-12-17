//! Root layout for Tidal Desktop: sidebar, content area and now-playing bar.
//!
//! Every visible label comes from [`crate::i18n::strings`]; this module never
//! hardcodes user-facing copy.

pub mod theme;

use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, Layout, Margin, Pos2, Rect, RichText, Sense,
    Stroke, StrokeKind, Vec2,
};

use crate::app::{App, NavItem};
use crate::i18n::{self, Strings};

pub const SIDEBAR_WIDTH: f32 = 232.0;
pub const NOW_PLAYING_HEIGHT: f32 = 92.0;

const SIDEBAR_MARGIN: i8 = 16;
const CONTENT_MARGIN: i8 = 28;
const NAV_ROW_HEIGHT: f32 = 38.0;

/// Paints the whole application shell into the root `ui` provided by eframe.
pub fn show(ui: &mut egui::Ui, app: &mut App) {
    let s = i18n::strings(app.lang);

    egui::Panel::left("sidebar")
        .exact_size(SIDEBAR_WIDTH)
        .resizable(false)
        .show_separator_line(false)
        .frame(
            egui::Frame::new()
                .fill(theme::SURFACE)
                .inner_margin(Margin::same(SIDEBAR_MARGIN)),
        )
        .show(ui, |ui| sidebar(ui, app, s));

    egui::Panel::bottom("now_playing")
        .exact_size(NOW_PLAYING_HEIGHT)
        .resizable(false)
        .show_separator_line(false)
        .frame(
            egui::Frame::new()
                .fill(theme::SURFACE_ELEVATED)
                .inner_margin(Margin::symmetric(24, 16)),
        )
        .show(ui, |ui| now_playing(ui, s));

    egui::CentralPanel::default()
        .frame(
            egui::Frame::new()
                .fill(theme::BG)
                .inner_margin(Margin::same(CONTENT_MARGIN)),
        )
        .show(ui, |ui| content(ui, app, s));
}

// ---------------------------------------------------------------------------
// Sidebar
// ---------------------------------------------------------------------------

fn sidebar(ui: &mut egui::Ui, app: &mut App, s: &'static Strings) {
    ui.spacing_mut().item_spacing.y = 4.0;
    ui.with_layout(Layout::top_down(Align::Min), |ui| {
        logo(ui, s);
        ui.add_space(24.0);

        for item in [
            NavItem::Home,
            NavItem::Search,
            NavItem::Library,
            NavItem::Playlists,
            NavItem::Downloads,
        ] {
            nav_item(ui, app, item, nav_label(s, item));
        }

        // Settings stays pinned to the bottom of the sidebar.
        ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
            nav_item(ui, app, NavItem::Settings, s.nav_settings);
        });
    });
}

fn logo(ui: &mut egui::Ui, s: &'static Strings) {
    ui.horizontal(|ui| {
        let (rect, _) = ui.allocate_exact_size(Vec2::splat(30.0), Sense::hover());
        let p = ui.painter();
        p.rect_filled(rect, CornerRadius::same(theme::RADIUS_SM), theme::ACCENT);
        // Equalizer bars inside the brand badge.
        for (i, h) in [9.0_f32, 16.0, 12.0, 7.0].into_iter().enumerate() {
            let x = rect.left() + 7.5 + i as f32 * 4.0;
            let bar_rect =
                Rect::from_center_size(Pos2::new(x + 1.25, rect.center().y), Vec2::new(2.5, h));
            p.rect_filled(bar_rect, CornerRadius::same(2), theme::BG);
        }
        ui.add_space(2.0);
        ui.label(
            RichText::new(s.app_name)
                .font(theme::semibold(18.0))
                .color(theme::TEXT),
        );
    });
}

fn nav_label(s: &'static Strings, item: NavItem) -> &'static str {
    match item {
        NavItem::Home => s.nav_home,
        NavItem::Search => s.nav_search,
        NavItem::Library => s.nav_library,
        NavItem::Playlists => s.nav_playlists,
        NavItem::Downloads => s.nav_downloads,
        NavItem::Settings => s.nav_settings,
    }
}

fn nav_item(ui: &mut egui::Ui, app: &mut App, item: NavItem, label: &'static str) {
    let selected = app.nav == item;
    let width = ui.available_width();
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, NAV_ROW_HEIGHT), Sense::click());
    if response.clicked() {
        app.nav = item;
    }
    let hovered = response.hovered();
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }

    let p = ui.painter();
    if selected {
        p.rect_filled(
            rect,
            CornerRadius::same(theme::RADIUS_SM),
            theme::SURFACE_ELEVATED,
        );
        let indicator = Rect::from_center_size(
            Pos2::new(rect.left() + 2.0, rect.center().y),
            Vec2::new(3.0, 18.0),
        );
        p.rect_filled(indicator, CornerRadius::same(2), theme::ACCENT);
    } else if hovered {
        p.rect_filled(
            rect,
            CornerRadius::same(theme::RADIUS_SM),
            theme::SURFACE_ELEVATED,
        );
    }

    let fg = if selected {
        theme::ACCENT
    } else if hovered {
        theme::TEXT
    } else {
        theme::TEXT_SECONDARY
    };

    let icon_rect = Rect::from_center_size(
        Pos2::new(rect.left() + 24.0, rect.center().y),
        Vec2::splat(18.0),
    );
    paint_nav_icon(p, icon_rect, item, fg);

    let font = if selected {
        theme::semibold(14.5)
    } else {
        theme::regular(14.5)
    };
    p.text(
        Pos2::new(rect.left() + 44.0, rect.center().y),
        Align2::LEFT_CENTER,
        label,
        font,
        fg,
    );
}

fn paint_nav_icon(p: &egui::Painter, rect: Rect, item: NavItem, color: Color32) {
    let stroke = Stroke::new(1.6, color);
    let c = rect.center();
    let l = rect.left();
    let r = rect.right();
    let t = rect.top();
    let b = rect.bottom();

    match item {
        NavItem::Home => {
            p.line_segment(
                [Pos2::new(l + 1.5, t + 8.0), Pos2::new(c.x, t + 1.5)],
                stroke,
            );
            p.line_segment(
                [Pos2::new(c.x, t + 1.5), Pos2::new(r - 1.5, t + 8.0)],
                stroke,
            );
            let body = Rect::from_min_max(Pos2::new(l + 3.5, t + 7.5), Pos2::new(r - 3.5, b - 1.5));
            p.rect_stroke(body, CornerRadius::same(2), stroke, StrokeKind::Inside);
            p.line_segment([Pos2::new(c.x, b - 1.5), Pos2::new(c.x, b - 6.5)], stroke);
        }
        NavItem::Search => {
            p.circle_stroke(Pos2::new(c.x - 1.5, c.y - 1.5), 5.0, stroke);
            p.line_segment(
                [Pos2::new(c.x + 2.2, c.y + 2.2), Pos2::new(r - 1.5, b - 1.5)],
                stroke,
            );
        }
        NavItem::Library => {
            let bar = |x: f32, top: f32| {
                Rect::from_min_max(Pos2::new(x, top), Pos2::new(x + 2.6, b - 1.5))
            };
            p.rect_filled(bar(l + 2.4, t + 4.5), CornerRadius::same(1), color);
            p.rect_filled(bar(l + 6.8, t + 1.5), CornerRadius::same(1), color);
            p.rect_filled(bar(l + 11.2, t + 7.0), CornerRadius::same(1), color);
        }
        NavItem::Playlists => {
            for (i, y) in [t + 4.5, c.y, b - 4.5].into_iter().enumerate() {
                p.circle_filled(Pos2::new(l + 2.5, y), 1.4, color);
                let end = if i == 2 { r - 5.0 } else { r - 1.0 };
                p.line_segment([Pos2::new(l + 6.5, y), Pos2::new(end, y)], stroke);
            }
        }
        NavItem::Downloads => {
            p.line_segment([Pos2::new(c.x, t + 1.5), Pos2::new(c.x, b - 6.0)], stroke);
            p.line_segment(
                [Pos2::new(c.x - 4.2, b - 10.2), Pos2::new(c.x, b - 6.0)],
                stroke,
            );
            p.line_segment(
                [Pos2::new(c.x + 4.2, b - 10.2), Pos2::new(c.x, b - 6.0)],
                stroke,
            );
            p.line_segment(
                [Pos2::new(l + 2.5, b - 2.0), Pos2::new(r - 2.5, b - 2.0)],
                stroke,
            );
        }
        NavItem::Settings => {
            p.circle_stroke(c, 3.3, stroke);
            for i in 0..8 {
                let a = i as f32 * std::f32::consts::TAU / 8.0;
                let (sin, cos) = a.sin_cos();
                p.line_segment(
                    [
                        c + Vec2::new(cos * 5.6, sin * 5.6),
                        c + Vec2::new(cos * 8.2, sin * 8.2),
                    ],
                    stroke,
                );
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Content area (placeholder until views are implemented in later tasks)
// ---------------------------------------------------------------------------

fn section_title(item: NavItem, s: &'static Strings) -> &'static str {
    match item {
        NavItem::Home => s.nav_home,
        NavItem::Search => s.nav_search,
        NavItem::Library => s.nav_library,
        NavItem::Playlists => s.nav_playlists,
        NavItem::Downloads => s.nav_downloads,
        NavItem::Settings => s.settings_title,
    }
}

fn content(ui: &mut egui::Ui, app: &App, s: &'static Strings) {
    ui.label(
        RichText::new(section_title(app.nav, s))
            .font(theme::semibold(26.0))
            .color(theme::TEXT),
    );
    ui.add_space(2.0);
    let (underline, _) = ui.allocate_exact_size(Vec2::new(44.0, 3.0), Sense::hover());
    ui.painter()
        .rect_filled(underline, CornerRadius::same(2), theme::ACCENT);
    ui.add_space(16.0);

    // Cover grid placeholder (6 tiles).
    let gap = 18.0_f32;
    let cols = 6.0_f32;
    let avail_w = ui.available_width();
    let tile = ((avail_w - gap * (cols - 1.0)) / cols).clamp(96.0, 190.0);
    let row_h = tile + 34.0;
    let (grid_rect, _) = ui.allocate_exact_size(Vec2::new(avail_w, row_h), Sense::hover());
    let p = ui.painter();
    for i in 0..6 {
        let x = grid_rect.left() + i as f32 * (tile + gap);
        let cover = Rect::from_min_size(Pos2::new(x, grid_rect.top()), Vec2::splat(tile));
        p.rect_filled(cover, CornerRadius::same(theme::RADIUS_LG), theme::SURFACE);
        // Disc motif so the placeholder reads as a cover.
        p.circle_filled(cover.center(), tile * 0.20, theme::SURFACE_ELEVATED);
        p.circle_filled(cover.center(), tile * 0.055, theme::skeleton());
        skeleton(p, x, cover.bottom() + 12.0, tile * 0.72, 10.0, 5);
        skeleton(p, x, cover.bottom() + 28.0, tile * 0.45, 8.0, 4);
    }
    ui.add_space(22.0);

    // Track list placeholder in the remaining space.
    let remaining = ui.available_size();
    if remaining.y >= 80.0 {
        let (rect, _) = ui.allocate_exact_size(remaining, Sense::hover());
        let p = ui.painter();
        p.rect_filled(rect, CornerRadius::same(theme::RADIUS_LG), theme::SURFACE);
        let row_h = 56.0;
        let rows = (((rect.height() - 16.0) / row_h).floor() as usize).min(6);
        for i in 0..rows {
            let cy = rect.top() + 8.0 + i as f32 * row_h + row_h * 0.5;
            let art = Rect::from_center_size(Pos2::new(rect.left() + 40.0, cy), Vec2::splat(36.0));
            p.rect_filled(
                art,
                CornerRadius::same(theme::RADIUS_SM),
                theme::SURFACE_ELEVATED,
            );
            let bar_x = rect.left() + 72.0;
            let title_w = (rect.width() * 0.24).clamp(90.0, 240.0);
            let sub_w = (rect.width() * 0.15).clamp(60.0, 160.0);
            skeleton(p, bar_x, cy - 11.0, title_w, 10.0, 5);
            skeleton(p, bar_x, cy + 4.0, sub_w, 8.0, 4);
            skeleton(p, rect.right() - 64.0, cy - 3.0, 28.0, 7.0, 4);
        }
    }
}

// ---------------------------------------------------------------------------
// Now-playing bar (placeholder until the player worker lands)
// ---------------------------------------------------------------------------

fn now_playing(ui: &mut egui::Ui, _s: &'static Strings) {
    let rect = ui.max_rect();
    let p = ui.painter();
    let cy = rect.center().y;

    // Left: cover, title and artist placeholders.
    let cover = Rect::from_center_size(Pos2::new(rect.left() + 28.0, cy), Vec2::splat(56.0));
    p.rect_filled(cover, CornerRadius::same(theme::RADIUS_MD), theme::SURFACE);
    p.circle_filled(cover.center(), 11.0, theme::skeleton());
    p.circle_filled(cover.center(), 3.0, theme::BG);
    let tx = cover.right() + 14.0;
    skeleton(p, tx, cy - 13.0, 132.0, 11.0, 5);
    skeleton(p, tx, cy + 5.0, 88.0, 8.0, 4);

    // Center: transport controls + seek bar.
    let cx = rect.center().x;
    let transport_y = cy - 9.0;
    paint_icon_prev(p, Pos2::new(cx - 54.0, transport_y), theme::TEXT_SECONDARY);
    paint_icon_next(p, Pos2::new(cx + 54.0, transport_y), theme::TEXT_SECONDARY);
    p.circle_filled(Pos2::new(cx, transport_y), 18.0, theme::ACCENT);
    paint_icon_play(p, Pos2::new(cx + 1.5, transport_y), theme::BG);

    let seek_half = (rect.width() * 0.17).clamp(96.0, 150.0);
    let seek_y = cy + 20.0;
    let track = Rect::from_center_size(Pos2::new(cx, seek_y), Vec2::new(seek_half * 2.0, 4.0));
    p.rect_filled(track, CornerRadius::same(2), theme::groove());
    let progress = 0.32_f32;
    let fill_w = track.width() * progress;
    let fill = Rect::from_min_size(track.min, Vec2::new(fill_w, track.height()));
    p.rect_filled(fill, CornerRadius::same(2), theme::ACCENT);
    p.circle_filled(
        Pos2::new(track.left() + fill_w, track.center().y),
        5.5,
        theme::TEXT,
    );
    skeleton(p, track.left() - 34.0, seek_y - 3.0, 24.0, 6.0, 3);
    skeleton(p, track.right() + 10.0, seek_y - 3.0, 24.0, 6.0, 3);

    // Right: volume.
    let vol_track = Rect::from_min_size(
        Pos2::new(rect.right() - 88.0, cy - 2.0),
        Vec2::new(84.0, 4.0),
    );
    paint_icon_volume(
        p,
        Pos2::new(vol_track.left() - 18.0, cy),
        theme::TEXT_SECONDARY,
    );
    p.rect_filled(vol_track, CornerRadius::same(2), theme::groove());
    let vol = 0.7_f32;
    let vol_fill = Rect::from_min_size(
        vol_track.min,
        Vec2::new(vol_track.width() * vol, vol_track.height()),
    );
    p.rect_filled(vol_fill, CornerRadius::same(2), theme::ACCENT);
    p.circle_filled(
        Pos2::new(vol_track.left() + vol_track.width() * vol, cy),
        4.5,
        theme::TEXT,
    );
}

// ---------------------------------------------------------------------------
// Painting helpers
// ---------------------------------------------------------------------------

fn skeleton(p: &egui::Painter, x: f32, y: f32, w: f32, h: f32, radius: u8) {
    p.rect_filled(
        Rect::from_min_size(Pos2::new(x, y), Vec2::new(w, h)),
        CornerRadius::same(radius),
        theme::skeleton(),
    );
}

fn fill_triangle(p: &egui::Painter, points: [Pos2; 3], color: Color32) {
    p.add(egui::Shape::convex_polygon(
        points.to_vec(),
        color,
        Stroke::NONE,
    ));
}

fn paint_icon_play(p: &egui::Painter, center: Pos2, color: Color32) {
    let s = 11.0;
    fill_triangle(
        p,
        [
            Pos2::new(center.x - s * 0.42, center.y - s * 0.60),
            Pos2::new(center.x + s * 0.62, center.y),
            Pos2::new(center.x - s * 0.42, center.y + s * 0.60),
        ],
        color,
    );
}

fn paint_icon_prev(p: &egui::Painter, center: Pos2, color: Color32) {
    let s = 9.0;
    fill_triangle(
        p,
        [
            Pos2::new(center.x + s * 0.55, center.y - s * 0.60),
            Pos2::new(center.x - s * 0.45, center.y),
            Pos2::new(center.x + s * 0.55, center.y + s * 0.60),
        ],
        color,
    );
    p.rect_filled(
        Rect::from_center_size(
            Pos2::new(center.x - s * 0.65, center.y),
            Vec2::new(2.0, s * 1.2),
        ),
        CornerRadius::same(1),
        color,
    );
}

fn paint_icon_next(p: &egui::Painter, center: Pos2, color: Color32) {
    let s = 9.0;
    fill_triangle(
        p,
        [
            Pos2::new(center.x - s * 0.55, center.y - s * 0.60),
            Pos2::new(center.x + s * 0.45, center.y),
            Pos2::new(center.x - s * 0.55, center.y + s * 0.60),
        ],
        color,
    );
    p.rect_filled(
        Rect::from_center_size(
            Pos2::new(center.x + s * 0.65, center.y),
            Vec2::new(2.0, s * 1.2),
        ),
        CornerRadius::same(1),
        color,
    );
}

fn paint_icon_volume(p: &egui::Painter, center: Pos2, color: Color32) {
    p.rect_filled(
        Rect::from_center_size(Pos2::new(center.x - 4.5, center.y), Vec2::new(4.0, 5.0)),
        CornerRadius::same(1),
        color,
    );
    fill_triangle(
        p,
        [
            Pos2::new(center.x + 2.0, center.y - 6.0),
            Pos2::new(center.x + 2.0, center.y + 6.0),
            Pos2::new(center.x - 2.5, center.y + 2.5),
        ],
        color,
    );
    fill_triangle(
        p,
        [
            Pos2::new(center.x - 2.5, center.y - 2.5),
            Pos2::new(center.x + 2.0, center.y - 6.0),
            Pos2::new(center.x - 2.5, center.y + 2.5),
        ],
        color,
    );
    let stroke = Stroke::new(1.5, color);
    p.line_segment(
        [
            Pos2::new(center.x + 5.0, center.y - 3.5),
            Pos2::new(center.x + 7.5, center.y),
        ],
        stroke,
    );
    p.line_segment(
        [
            Pos2::new(center.x + 7.5, center.y),
            Pos2::new(center.x + 5.0, center.y + 3.5),
        ],
        stroke,
    );
}
