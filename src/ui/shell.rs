//! Application shell: sidebar navigation, top bar, content routing, right
//! placeholder panel and the bottom now-playing bar (full window width).
//!
//! Every visible label comes from [`crate::i18n::strings`]; this module never
//! hardcodes user-facing copy.

use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, Layout, Margin, Pos2, Rect, RichText, Sense,
    Stroke, StrokeKind, Vec2,
};

use crate::app::{App, LibraryTab, StorageErrorKind, View};
use crate::covers::{ArtworkPalette, CoverSize};
use crate::i18n::{self, Strings};
use crate::ui::theme;

pub const SIDEBAR_WIDTH: f32 = 232.0;
pub const RIGHT_PANEL_WIDTH: f32 = 340.0;
pub const TOP_BAR_HEIGHT: f32 = 44.0;

const SIDEBAR_MARGIN: i8 = 16;
pub(crate) const CONTENT_MARGIN: i8 = 28;
const NAV_ROW_HEIGHT: f32 = 38.0;

pub(crate) const COVER_GRID_GAP: f32 = 18.0;
const COVER_GRID_MIN_TILE: f32 = 96.0;
const COVER_GRID_MAX_TILE: f32 = 190.0;
const COVER_GRID_MAX_COLS: usize = 6;

/// Returns `(columns, tile_size)` for the cover grid so every tile stays inside
/// `available_width`: up to 6 columns of 96-190 pt with 18 pt gaps, using fewer
/// columns when the row cannot fit.
pub(crate) fn cover_grid_layout(available_width: f32) -> (usize, f32) {
    let available = available_width.max(0.0);
    let mut columns = COVER_GRID_MAX_COLS;
    while columns > 1 {
        let needed = columns as f32 * COVER_GRID_MIN_TILE + (columns as f32 - 1.0) * COVER_GRID_GAP;
        if needed <= available {
            break;
        }
        columns -= 1;
    }
    let tile = (available - COVER_GRID_GAP * (columns as f32 - 1.0)) / columns as f32;
    (columns, tile.clamp(0.0, COVER_GRID_MAX_TILE))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NavItem {
    Home,
    Search,
    Library,
    Playlists,
    Downloads,
    Settings,
}

impl NavItem {
    const TOP: [NavItem; 5] = [
        NavItem::Home,
        NavItem::Search,
        NavItem::Library,
        NavItem::Playlists,
        NavItem::Downloads,
    ];

    fn target(self) -> View {
        match self {
            NavItem::Home => View::Home,
            NavItem::Search => View::Search,
            NavItem::Library => View::Library(LibraryTab::Tracks),
            NavItem::Playlists => View::Playlists,
            NavItem::Downloads => View::Downloads,
            NavItem::Settings => View::Settings,
        }
    }

    fn selected(self, view: &View) -> bool {
        match self {
            NavItem::Home => matches!(view, View::Home),
            NavItem::Search => matches!(view, View::Search),
            NavItem::Library => matches!(view, View::Library(_)),
            NavItem::Playlists => matches!(view, View::Playlists),
            NavItem::Downloads => matches!(view, View::Downloads),
            NavItem::Settings => matches!(view, View::Settings),
        }
    }

    /// Signed-out users can still reach Descargas and Ajustes.
    fn enabled(self, signed_in: bool) -> bool {
        signed_in || matches!(self, NavItem::Downloads | NavItem::Settings)
    }

    fn label(self, s: &'static Strings) -> &'static str {
        match self {
            NavItem::Home => s.nav_home,
            NavItem::Search => s.nav_search,
            NavItem::Library => s.nav_library,
            NavItem::Playlists => s.nav_playlists,
            NavItem::Downloads => s.nav_downloads,
            NavItem::Settings => s.nav_settings,
        }
    }
}

/// True when the content area must render the Login view instead of the
/// current view: signed out and not on Descargas/Ajustes.
pub(crate) fn shows_login(view: &View, signed_in: bool) -> bool {
    !signed_in && !matches!(view, View::Downloads | View::Settings)
}

/// Localized title of a view for the top bar and placeholder headings.
pub(crate) fn view_title(view: &View, s: &'static Strings) -> String {
    match view {
        View::Home => s.nav_home.to_owned(),
        View::Search => s.nav_search.to_owned(),
        View::Library(_) => s.nav_library.to_owned(),
        View::Playlists => s.nav_playlists.to_owned(),
        View::Downloads => s.nav_downloads.to_owned(),
        View::Settings => s.settings_title.to_owned(),
        View::Album(_) => s.view_album.to_owned(),
        View::Track(_) => s.view_track.to_owned(),
        View::Artist { name, .. } => name.clone(),
        View::Playlist { title, .. } => {
            if title.trim().is_empty() {
                s.nav_playlists.to_owned()
            } else {
                title.clone()
            }
        }
    }
}

/// Paints the whole application shell into the root `ui` provided by eframe.
pub fn show(ui: &mut egui::Ui, app: &mut App) {
    app.drain_player_events();
    app.drain_api_events();
    app.poll_playback_watchdog();
    app.poll_session_restore();
    if let Some(remaining) = app.poll_session_expiry() {
        ui.ctx()
            .request_repaint_after(remaining.max(std::time::Duration::from_millis(1)));
    }
    let s = i18n::strings(app.lang);
    // Widgets without `&App` (quality badge/heart tooltips) read the active
    // language from egui temp data.
    ui.ctx().data_mut(|data| {
        data.insert_temp(
            egui::Id::unique(crate::ui::widgets::LANGUAGE_TEMP_KEY),
            app.lang,
        );
    });

    // Full-width now-playing bar first so it spans the whole window bottom
    // (side panels sit above it).
    crate::ui::now_playing::show(ui, app);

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

    if app.config.prefs.queue_panel_open {
        egui::Panel::right("right_panel")
            .exact_size(RIGHT_PANEL_WIDTH)
            .resizable(false)
            .show_separator_line(false)
            .frame(
                egui::Frame::new()
                    .fill(theme::SURFACE)
                    .inner_margin(Margin::symmetric(16, 14)),
            )
            .show(ui, |ui| crate::ui::right_panel(ui, app, s));
    }

    // Context bar: appears only when it carries information (history back
    // button or offline status), so top-level views keep their own editorial
    // header without a duplicated title strip.
    if !app.nav_stack.is_empty() || app.offline {
        egui::Panel::top("top_bar")
            .exact_size(TOP_BAR_HEIGHT)
            .resizable(false)
            .show_separator_line(false)
            .frame(
                egui::Frame::new()
                    .fill(theme::BG)
                    .inner_margin(Margin::symmetric(24, 5)),
            )
            .show(ui, |ui| top_bar(ui, app, s));
    }

    let backdrop = active_backdrop_palette(app);
    egui::CentralPanel::default()
        .frame(
            egui::Frame::new()
                .fill(theme::BG)
                .inner_margin(Margin::same(CONTENT_MARGIN)),
        )
        .show(ui, |ui| {
            if let Some(palette) = backdrop.as_ref() {
                let rect = ui.max_rect().expand(f32::from(CONTENT_MARGIN));
                theme::paint_adaptive_backdrop(ui.painter(), rect, palette);
            }
            persistence_banner(ui, app, s);
            content(ui, app, s);
        });
}

/// Palette that tints the central canvas: the active detail artwork when the
/// current view has one, otherwise the currently playing track's cover.
fn active_backdrop_palette(app: &App) -> Option<ArtworkPalette> {
    if !app.config.prefs.adaptive_art_background {
        return None;
    }
    let detail = match &app.view {
        View::Album(_) => app
            .album_detail
            .cover
            .as_deref()
            .or_else(|| {
                app.album_detail
                    .album
                    .as_ref()
                    .and_then(|album| album.cover.as_deref())
            })
            .and_then(|cover| app.palette_for_cover(Some(cover), CoverSize::Large)),
        View::Track(id) => (app.track_detail.id == *id)
            .then_some(app.track_detail.cover.as_deref())
            .flatten()
            .and_then(|cover| app.palette_for_cover(Some(cover), CoverSize::Large)),
        View::Artist { .. } => app
            .artist_detail
            .picture
            .as_deref()
            .and_then(|cover| app.palette_for_cover(Some(cover), CoverSize::Large)),
        View::Playlist { .. } => app
            .playlist_detail
            .cover
            .as_deref()
            .and_then(|cover| app.palette_for_cover(Some(cover), CoverSize::Large)),
        _ => None,
    };
    detail.or_else(|| {
        app.playback
            .track
            .as_ref()
            .and_then(|track| track.cover.as_deref())
            .and_then(|cover| app.palette_for_cover(Some(cover), CoverSize::Thumb))
    })
}

/// Surfaces failed background persistence (save/clear) with a Retry action;
/// shown on every view, including Login.
fn persistence_banner(ui: &mut egui::Ui, app: &mut App, s: &'static Strings) {
    let Some(kind) = app.persistence_error.as_ref().map(|error| error.kind) else {
        return;
    };
    let message = match kind {
        StorageErrorKind::Save => s.storage_save_failed,
        StorageErrorKind::Clear => s.storage_clear_failed,
    };
    egui::Frame::new()
        .fill(theme::SURFACE_ELEVATED)
        .stroke(Stroke::new(1.0, theme::ERROR.gamma_multiply(0.55)))
        .corner_radius(CornerRadius::same(theme::RADIUS_MD))
        .inner_margin(Margin::symmetric(14, 10))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 10.0;
                ui.label(
                    RichText::new(message)
                        .font(theme::regular(13.0))
                        .color(theme::ERROR),
                );
                // The error banner stays visible while a session write is
                // pending, but Retry is disabled until its outcome resolves so
                // a click cannot race the acknowledgement.
                let retry_enabled = !app.session_write_pending();
                if crate::ui::controls::small_button(
                    ui,
                    s.common_retry,
                    crate::ui::controls::ButtonVariant::Secondary,
                    retry_enabled,
                )
                .clicked()
                {
                    app.retry_persistence();
                }
            });
        });
    ui.add_space(12.0);
}

// ---------------------------------------------------------------------------
// Top bar
// ---------------------------------------------------------------------------

fn top_bar(ui: &mut egui::Ui, app: &mut App, s: &'static Strings) {
    ui.horizontal_centered(|ui| {
        if !app.nav_stack.is_empty() {
            let back_label = format!("← {}", s.back);
            if crate::ui::controls::button(
                ui,
                &back_label,
                crate::ui::controls::ButtonVariant::Ghost,
                true,
            )
            .clicked()
            {
                app.back();
            }
        }
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if app.offline {
                let galley = ui.painter().layout_no_wrap(
                    s.offline_banner.to_owned(),
                    theme::semibold(12.0),
                    theme::ERROR,
                );
                let size = Vec2::new(galley.size().x + 36.0, galley.size().y + 8.0);
                let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
                let radius = CornerRadius::same(10);
                let painter = ui.painter();
                painter.rect_filled(rect, radius, theme::ERROR_SOFT);
                painter.rect_stroke(
                    rect,
                    radius,
                    Stroke::new(1.0, theme::ERROR.gamma_multiply(0.55)),
                    egui::StrokeKind::Inside,
                );
                painter.circle_filled(
                    Pos2::new(rect.left() + 12.0, rect.center().y),
                    3.5,
                    theme::ERROR,
                );
                painter.galley(
                    Pos2::new(rect.left() + 22.0, rect.center().y - galley.size().y / 2.0),
                    galley,
                    theme::ERROR,
                );
            }
        });
    });
}

// ---------------------------------------------------------------------------
// Sidebar
// ---------------------------------------------------------------------------

fn sidebar(ui: &mut egui::Ui, app: &mut App, s: &'static Strings) {
    ui.spacing_mut().item_spacing.y = 4.0;
    ui.with_layout(Layout::top_down(Align::Min), |ui| {
        logo(ui, s);
        ui.add_space(24.0);

        for item in NavItem::TOP {
            nav_item(ui, app, item, item.label(s));
        }

        // Settings stays pinned to the bottom of the sidebar.
        ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
            nav_item(ui, app, NavItem::Settings, s.nav_settings);
            ui.add_space(6.0);
            ui.separator();
        });
    });
}

fn logo(ui: &mut egui::Ui, s: &'static Strings) {
    ui.horizontal(|ui| {
        let (rect, _) = ui.allocate_exact_size(Vec2::splat(36.0), Sense::hover());
        ui.put(
            rect,
            egui::Image::from_bytes(
                "bytes://rustidal-logo.png",
                include_bytes!("../../assets/icon.png"),
            )
            .fit_to_exact_size(Vec2::splat(36.0))
            .corner_radius(CornerRadius::same(10)),
        );
        ui.painter().rect_stroke(
            rect,
            CornerRadius::same(10),
            Stroke::new(1.0, theme::BORDER_STRONG),
            egui::StrokeKind::Inside,
        );
        ui.add_space(4.0);
        ui.label(
            RichText::new(s.app_name)
                .font(theme::semibold(18.0))
                .color(theme::TEXT),
        );
    });
}

fn nav_item(ui: &mut egui::Ui, app: &mut App, item: NavItem, label: &'static str) {
    let enabled = item.enabled(app.session_usable());
    let selected = item.selected(&app.view) && enabled;
    let width = ui.available_width();
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, NAV_ROW_HEIGHT), sense);
    let keyboard_activate = enabled
        && response.has_focus()
        && ui.input(|input| {
            input.key_pressed(egui::Key::Enter) || input.key_pressed(egui::Key::Space)
        });
    if enabled && (response.clicked() || keyboard_activate) {
        if item == NavItem::Library {
            app.open_library_tab(LibraryTab::Tracks);
        } else {
            let target = item.target();
            if app.view != target {
                app.open_view(target);
            }
        }
    }
    let hovered = enabled && response.hovered();
    if hovered {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }

    let painter = ui.painter();
    let radius = CornerRadius::same(theme::RADIUS_MD);
    if selected {
        painter.rect_filled(rect, radius, theme::ACCENT_SOFT);
        painter.rect_stroke(
            rect,
            radius,
            Stroke::new(1.0, theme::accent_outline()),
            egui::StrokeKind::Inside,
        );
        let indicator = Rect::from_center_size(
            Pos2::new(rect.left() + 3.0, rect.center().y),
            Vec2::new(3.0, 20.0),
        );
        painter.rect_filled(indicator, CornerRadius::same(2), theme::ACCENT);
    } else if hovered {
        painter.rect_filled(rect, radius, theme::SURFACE_HOVER);
        painter.rect_stroke(
            rect,
            radius,
            Stroke::new(1.0, theme::BORDER),
            egui::StrokeKind::Inside,
        );
    }

    let fg = if !enabled {
        theme::TEXT_MUTED.gamma_multiply(0.6)
    } else if selected {
        theme::ACCENT
    } else if hovered {
        theme::TEXT
    } else {
        theme::TEXT_SECONDARY
    };

    let icon_rect = Rect::from_center_size(
        Pos2::new(rect.left() + 26.0, rect.center().y),
        Vec2::splat(18.0),
    );
    paint_nav_icon(painter, icon_rect, item, fg);

    let font = if selected {
        theme::semibold(14.5)
    } else {
        theme::regular(14.5)
    };
    painter.text(
        Pos2::new(rect.left() + 46.0, rect.center().y),
        Align2::LEFT_CENTER,
        label,
        font,
        fg,
    );
    if enabled {
        crate::ui::controls::focus_ring(ui, &response, rect, theme::RADIUS_MD);
    }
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
// Content area (Login view or placeholders until later tasks)
// ---------------------------------------------------------------------------

fn content(ui: &mut egui::Ui, app: &mut App, s: &'static Strings) {
    if shows_login(&app.view, app.session_usable()) {
        app.show_login(ui);
        return;
    }
    if matches!(app.view, View::Home) {
        crate::ui::home::show(ui, app);
        return;
    }
    if matches!(app.view, View::Library(_)) {
        crate::ui::library::show(ui, app);
        return;
    }
    if matches!(app.view, View::Search) {
        crate::ui::search::show(ui, app);
        return;
    }
    if let View::Album(id) = app.view {
        crate::ui::detail::show_album(ui, app, id);
        return;
    }
    if let View::Track(id) = app.view {
        crate::ui::track::show(ui, app, id);
        return;
    }
    if let View::Artist { id, name } = app.view.clone() {
        crate::ui::detail::show_artist(ui, app, id, &name);
        return;
    }
    if matches!(app.view, View::Playlists) {
        crate::ui::playlists::show(ui, app);
        return;
    }
    if let View::Playlist { uuid, kind, title } = app.view.clone() {
        crate::ui::playlists::show_detail(ui, app, uuid, kind, title);
        return;
    }
    if matches!(app.view, View::Downloads) {
        crate::ui::downloads::show(ui, app);
        return;
    }
    if matches!(app.view, View::Settings) {
        crate::ui::settings::show(ui, app);
        return;
    }
    let title = view_title(&app.view, s);
    placeholder_content(ui, &title);
}

fn placeholder_content(ui: &mut egui::Ui, title: &str) {
    crate::ui::widgets::page_title(ui, title);
    ui.add_space(16.0);

    // Cover grid placeholder (up to 6 tiles, fewer when the width is narrow).
    let avail_w = ui.available_width();
    let (columns, tile) = cover_grid_layout(avail_w);
    let row_h = tile + 34.0;
    let (grid_rect, _) = ui.allocate_exact_size(Vec2::new(avail_w, row_h), Sense::hover());
    let p = ui.painter();
    if tile > 0.0 {
        for i in 0..columns {
            let x = grid_rect.left() + i as f32 * (tile + COVER_GRID_GAP);
            let cover = Rect::from_min_size(Pos2::new(x, grid_rect.top()), Vec2::splat(tile));
            p.rect_filled(cover, CornerRadius::same(theme::RADIUS_LG), theme::SURFACE);
            // Disc motif so the placeholder reads as a cover.
            p.circle_filled(cover.center(), tile * 0.20, theme::SURFACE_ELEVATED);
            p.circle_filled(cover.center(), tile * 0.055, theme::skeleton());
            skeleton(p, x, cover.bottom() + 12.0, tile * 0.72, 10.0, 5);
            skeleton(p, x, cover.bottom() + 28.0, tile * 0.45, 8.0, 4);
        }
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
// Painting helpers
// ---------------------------------------------------------------------------

fn skeleton(p: &egui::Painter, x: f32, y: f32, w: f32, h: f32, radius: u8) {
    p.rect_filled(
        Rect::from_min_size(Pos2::new(x, y), Vec2::new(w, h)),
        CornerRadius::same(radius),
        theme::skeleton(),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::PlaylistKind;
    use crate::app::LoginUiState;
    use crate::i18n::{Language, strings};

    #[test]
    fn signed_out_content_shows_login_except_downloads_and_settings() {
        let gated = [
            View::Home,
            View::Search,
            View::Library(LibraryTab::Tracks),
            View::Library(LibraryTab::Playlists),
            View::Playlists,
            View::Album(1),
            View::Track(1),
            View::Artist {
                id: 2,
                name: "Daft Punk".into(),
            },
            View::Playlist {
                uuid: "p".into(),
                kind: PlaylistKind::Mix,
                title: "Mix".into(),
            },
        ];
        for view in gated {
            assert!(
                shows_login(&view, false),
                "{view:?} must show Login signed out"
            );
            assert!(
                !shows_login(&view, true),
                "{view:?} must not show Login signed in"
            );
        }
        for view in [View::Downloads, View::Settings] {
            assert!(
                !shows_login(&view, false),
                "{view:?} stays reachable signed out"
            );
            assert!(!shows_login(&view, true));
        }
    }

    #[test]
    fn nav_items_are_enabled_only_when_signed_in_or_downloads_settings() {
        for item in [
            NavItem::Home,
            NavItem::Search,
            NavItem::Library,
            NavItem::Playlists,
        ] {
            assert!(!item.enabled(false), "{item:?} must be disabled signed out");
            assert!(item.enabled(true), "{item:?} must be enabled signed in");
        }
        assert!(NavItem::Downloads.enabled(false));
        assert!(NavItem::Settings.enabled(false));
        assert_eq!(NavItem::Library.target(), View::Library(LibraryTab::Tracks));
        assert!(NavItem::Library.selected(&View::Library(LibraryTab::Albums)));
        assert!(!NavItem::Home.selected(&View::Downloads));
    }

    #[test]
    fn view_titles_use_localized_copy_and_entity_names() {
        let es = strings(Language::Es);
        let en = strings(Language::En);
        assert_eq!(view_title(&View::Home, es), "Inicio");
        assert_eq!(view_title(&View::Home, en), "Home");
        assert_eq!(view_title(&View::Settings, es), "Ajustes");
        assert_eq!(
            view_title(&View::Library(LibraryTab::Albums), en),
            "Library"
        );
        assert_eq!(view_title(&View::Album(7), es), "Álbum");
        assert_eq!(view_title(&View::Album(7), en), "Album");
        assert_eq!(view_title(&View::Track(7), es), "Canción");
        assert_eq!(view_title(&View::Track(7), en), "Song");
        assert_eq!(
            view_title(
                &View::Artist {
                    id: 1,
                    name: "Daft Punk".into()
                },
                en
            ),
            "Daft Punk"
        );
        assert_eq!(
            view_title(
                &View::Playlist {
                    uuid: "u".into(),
                    kind: PlaylistKind::Yours,
                    title: "Roadtrip".into()
                },
                en
            ),
            "Roadtrip"
        );
        assert_eq!(
            view_title(
                &View::Playlist {
                    uuid: "u".into(),
                    kind: PlaylistKind::Mix,
                    title: String::new()
                },
                es
            ),
            "Playlists"
        );
    }

    fn test_app(
        dir: &tempfile::TempDir,
        login: LoginUiState,
    ) -> (
        App,
        tokio::sync::mpsc::UnboundedReceiver<crate::api::worker::WorkerCmd>,
    ) {
        let paths = crate::config::Paths::at(
            dir.path().join("roaming").join(crate::config::APP_DIR),
            dir.path().join("local").join(crate::config::APP_DIR),
        );
        let (cmds, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (_event_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let config_writer = crate::config::ConfigWriter::spawn(paths.clone());
        let app = App::new_for_tests(
            paths,
            crate::config::Config::default(),
            Language::En,
            crate::api::ApiHandle { cmds },
            api_rx,
            config_writer,
            login,
        );
        (app, cmd_rx)
    }

    #[test]
    fn signed_out_shell_renders_login_and_auto_starts_device_flow() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app(&dir, LoginUiState::Idle);

        let ctx = egui::Context::default();
        let output = ctx.run_ui(egui::RawInput::default(), |ui| show(ui, &mut app));
        output.drop_without_applying_deltas();

        assert_eq!(app.login, LoginUiState::Requesting);
        assert_eq!(app.login_attempt, Some(1));
        assert!(matches!(
            cmd_rx.try_recv(),
            Ok(crate::api::worker::WorkerCmd::StartLogin { attempt_id: 1 })
        ));
    }

    #[test]
    fn cover_grid_fits_narrow_and_wide_widths() {
        // 1024 px window leaves 456 pt for the content area.
        let narrow = 456.0_f32;
        let (cols, tile) = cover_grid_layout(narrow);
        assert!(cols < 6, "six columns cannot fit in {narrow} pt");
        assert!(cols >= 1);
        let used = cols as f32 * tile + (cols as f32 - 1.0) * COVER_GRID_GAP;
        assert!(used <= narrow + 0.001, "grid overflows: used {used}");
        assert!(tile >= 96.0, "tiles keep the 96 pt minimum");

        // 1280 px window leaves 712 pt: six columns fit.
        let (cols, tile) = cover_grid_layout(712.0);
        assert_eq!(cols, 6);
        let used = cols as f32 * tile + (cols as f32 - 1.0) * COVER_GRID_GAP;
        assert!(used <= 712.0 + 0.001);

        for available in [120.0_f32, 240.0, 300.0, 456.0, 712.0, 1400.0] {
            let (cols, tile) = cover_grid_layout(available);
            assert!((1..=6).contains(&cols));
            let used = cols as f32 * tile + (cols as f32 - 1.0) * COVER_GRID_GAP;
            assert!(
                used <= available + 0.001,
                "grid of {cols} x {tile} overflows {available}"
            );
            assert!(tile <= 190.0);
            if available >= 96.0 {
                assert!(
                    tile >= 96.0 - 0.001,
                    "tile {tile} below minimum at {available}"
                );
            }
        }
    }

    #[test]
    fn login_waiting_state_renders_at_minimum_window_size() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app(
            &dir,
            LoginUiState::Waiting {
                user_code: "ABCD-1234".into(),
                url: "https://link.tidal.com/ABCD-1234".into(),
            },
        );
        app.login_attempt = Some(1);

        let ctx = egui::Context::default();
        for (width, height) in [(1024.0_f32, 680.0_f32), (1280.0, 800.0)] {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(width, height),
                )),
                ..Default::default()
            };
            let output = ctx.run_ui(input, |ui| show(ui, &mut app));
            output.drop_without_applying_deltas();

            assert_eq!(
                app.login,
                LoginUiState::Waiting {
                    user_code: "ABCD-1234".into(),
                    url: "https://link.tidal.com/ABCD-1234".into(),
                }
            );
            assert!(
                cmd_rx.try_recv().is_err(),
                "waiting state must not start a new flow"
            );
        }
    }

    fn rendered_texts(output: &egui::FullOutput) -> Vec<String> {
        fn walk(shape: &egui::Shape, out: &mut Vec<String>) {
            match shape {
                egui::Shape::Text(text) => out.push(text.galley.text().to_owned()),
                egui::Shape::Vec(shapes) => {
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

    #[test]
    fn signed_in_library_view_routes_to_library_and_triggers_load() {
        let dir = tempfile::tempdir().unwrap();
        let paths = crate::config::Paths::at(
            dir.path().join("roaming").join(crate::config::APP_DIR),
            dir.path().join("local").join(crate::config::APP_DIR),
        );
        let (cmds, mut cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (_event_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let writer = crate::config::ConfigWriter::spawn(paths.clone());
        let config = crate::config::Config {
            access_token: Some("access".into()),
            refresh_token: Some("refresh".into()),
            expires_at: Some("2030-01-01T00:00:00Z".into()),
            user_id: Some(1),
            ..Default::default()
        };
        let mut app = App::new_for_tests(
            paths,
            config,
            Language::En,
            crate::api::ApiHandle { cmds },
            api_rx,
            writer,
            LoginUiState::Idle,
        );

        app.open_library_tab(LibraryTab::Tracks);
        assert_eq!(app.view, View::Library(LibraryTab::Tracks));
        assert!(matches!(
            cmd_rx.try_recv(),
            Ok(crate::api::worker::WorkerCmd::Request {
                req: crate::api::ApiRequest::FavoriteTracks,
                ..
            })
        ));

        // Loaded empty library renders inside the shell (no login gate).
        app.library.loading[0] = false;
        app.library.loaded[0] = true;
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(1280.0, 800.0))),
            ..Default::default()
        };
        let output = ctx.run_ui(input, |ui| show(ui, &mut app));
        let texts = rendered_texts(&output);
        output.drop_without_applying_deltas();
        assert!(
            texts
                .iter()
                .any(|text| text == "Nothing in your library yet."),
            "shell must render the Library view content: {texts:?}"
        );
        assert!(
            !texts
                .iter()
                .any(|text| text == "Sign in with your Tidal account"),
            "signed-in Library must not show the login title"
        );
    }

    #[test]
    fn signed_in_search_view_routes_to_search_content() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _cmd_rx) = test_app(&dir, LoginUiState::Idle);
        app.config.access_token = Some("access".into());
        app.config.refresh_token = Some("refresh".into());
        app.config.expires_at = Some("2030-01-01T00:00:00Z".into());
        app.session_generation = Some(1);
        app.session_active = true;

        assert!(app.handle_search_shortcut(true));
        assert_eq!(app.view, View::Search);
        assert!(app.search.focused);

        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(1280.0, 800.0))),
            ..Default::default()
        };
        let output = ctx.run_ui(input, |ui| show(ui, &mut app));
        let texts = rendered_texts(&output);
        output.drop_without_applying_deltas();
        assert!(
            texts
                .iter()
                .any(|text| text == "Type at least 2 characters to search."),
            "shell must render the Search view content: {texts:?}"
        );
        assert!(
            !texts
                .iter()
                .any(|text| text == "Sign in with your Tidal account"),
            "signed-in Search must not show the login title"
        );
        assert!(
            !app.search.focused,
            "the Search view consumes the focus request"
        );
    }

    #[test]
    fn signed_in_home_view_routes_to_home_content() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _cmd_rx) = test_app(&dir, LoginUiState::Idle);
        app.config.access_token = Some("access".into());
        app.config.refresh_token = Some("refresh".into());
        app.config.expires_at = Some("2030-01-01T00:00:00Z".into());
        app.session_generation = Some(1);
        app.session_active = true;
        let loaded = || crate::app::LoadState {
            data: Some(vec![crate::api::Playlist {
                uuid: "mix-1".into(),
                title: "Daily Mix 1".into(),
                ..Default::default()
            }]),
            loading: false,
            error: None,
        };
        app.home = crate::app::HomeState {
            daily: loaded(),
            discovery: loaded(),
            new_releases: loaded(),
            ..crate::app::HomeState::default()
        };
        app.view = View::Home;

        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(1280.0, 1200.0))),
            ..Default::default()
        };
        let output = ctx.run_ui(input, |ui| show(ui, &mut app));
        let texts = rendered_texts(&output);
        output.drop_without_applying_deltas();
        for expected in [
            "Welcome back",
            "Daily Mixes",
            "Discovery Mixes",
            "New Releases",
            "Daily Mix 1",
        ] {
            assert!(
                texts.iter().any(|text| text == expected),
                "shell must render the Home view content ({expected:?}): {texts:?}"
            );
        }
        assert!(
            !texts
                .iter()
                .any(|text| text == "Sign in with your Tidal account"),
            "signed-in Home must not show the login title"
        );
    }

    #[test]
    fn signed_in_album_artist_routes_and_toast_overlay_render() {
        let dir = tempfile::tempdir().unwrap();
        let paths = crate::config::Paths::at(
            dir.path().join("roaming").join(crate::config::APP_DIR),
            dir.path().join("local").join(crate::config::APP_DIR),
        );
        let (cmds, _cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (_event_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let writer = crate::config::ConfigWriter::spawn(paths.clone());
        let config = crate::config::Config {
            access_token: Some("access".into()),
            refresh_token: Some("refresh".into()),
            expires_at: Some("2030-01-01T00:00:00Z".into()),
            user_id: Some(1),
            ..Default::default()
        };
        let mut app = App::new_for_tests(
            paths,
            config,
            Language::En,
            crate::api::ApiHandle { cmds },
            api_rx,
            writer,
            LoginUiState::Idle,
        );
        let ctx = egui::Context::default();
        let render = |app: &mut App| -> Vec<String> {
            let input = || egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(1280.0, 800.0))),
                ..Default::default()
            };
            // First frame is the new toast area's sizing pass; the second one
            // shows the overlay above the now-playing bar.
            let sizing = ctx.run_ui(input(), |ui| crate::ui::show(ui, app));
            sizing.drop_without_applying_deltas();
            let output = ctx.run_ui(input(), |ui| crate::ui::show(ui, app));
            let texts = rendered_texts(&output);
            output.drop_without_applying_deltas();
            texts
        };

        // Album detail route + toast overlay after content.
        app.open_album(5);
        app.toast(crate::ui::toast::ToastLevel::Info, "Link copied");
        let texts = render(&mut app);
        assert!(
            texts.iter().any(|text| text == "Loading…"),
            "album route must render the detail view: {texts:?}"
        );
        assert!(
            texts.iter().any(|text| text == "Link copied"),
            "toast overlay must render after the shell content: {texts:?}"
        );
        assert!(
            !texts
                .iter()
                .any(|text| text == "Sign in with your Tidal account")
        );

        // Artist detail route renders its header and loading tab content.
        app.open_artist(9, "Justice".to_owned());
        let texts = render(&mut app);
        for expected in ["Justice", "Artist radio", "Follow", "Loading…"] {
            assert!(
                texts.iter().any(|text| text == expected),
                "artist route missing {expected:?}: {texts:?}"
            );
        }
    }

    #[test]
    fn signed_in_playlists_and_playlist_detail_routes_render_content() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _cmd_rx) = test_app(&dir, LoginUiState::Idle);
        app.config.access_token = Some("access".into());
        app.config.refresh_token = Some("refresh".into());
        app.config.expires_at = Some("2030-01-01T00:00:00Z".into());
        app.session_generation = Some(1);
        app.session_active = true;
        app.library.loaded[LibraryTab::Playlists.index()] = true;
        app.library.owned_ids_loaded = true;
        app.library.owned_ids.insert("owned".into());
        app.library.playlists = vec![crate::api::Playlist {
            uuid: "owned".into(),
            title: "Owned List".into(),
            number_of_tracks: Some(1),
            playlist_type: Some("USER".into()),
            ..Default::default()
        }];
        app.view = View::Playlists;

        let ctx = egui::Context::default();
        let render = |app: &mut App| -> Vec<String> {
            let input = || egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(1280.0, 800.0))),
                ..Default::default()
            };
            // First frame registers any new Area; the second paints it.
            let sizing = ctx.run_ui(input(), |ui| crate::ui::show(ui, app));
            sizing.drop_without_applying_deltas();
            let output = ctx.run_ui(input(), |ui| crate::ui::show(ui, app));
            let texts = rendered_texts(&output);
            output.drop_without_applying_deltas();
            texts
        };

        let texts = render(&mut app);
        for expected in ["Playlists", "New playlist", "Owned List", "Owned"] {
            assert!(
                texts.iter().any(|text| text == expected),
                "Playlists route missing {expected:?}: {texts:?}"
            );
        }

        app.view = View::Playlist {
            uuid: "owned".into(),
            kind: PlaylistKind::Yours,
            title: "Owned List".into(),
        };
        app.playlist_detail = crate::app::PlaylistDetailState {
            uuid: "owned".into(),
            kind: Some(PlaylistKind::Yours),
            title: "Owned List".into(),
            total: 1,
            tracks: vec![crate::api::Track {
                id: 1,
                title: "Row Song".into(),
                duration: 125,
                playlist_item_id: Some("item-1".into()),
                ..Default::default()
            }],
            owned: true,
            saved: true,
            ..Default::default()
        };
        let texts = render(&mut app);
        for expected in ["Owned List", "Row Song", "Play", "Shuffle", "↑", "↓", "✕"] {
            assert!(
                texts.iter().any(|text| text == expected),
                "Playlist detail route missing {expected:?}: {texts:?}"
            );
        }
        assert!(!texts.iter().any(|text| text == "New playlist"));
    }

    #[test]
    fn signed_out_sidebar_navigates_to_downloads_and_settings_without_login() {
        use eframe::egui::{Event, Modifiers, PointerButton, Pos2, Shape};

        let dir = tempfile::tempdir().unwrap();
        let (mut app, _cmd_rx) = test_app(&dir, LoginUiState::Idle);
        assert!(!app.signed_in());
        let ctx = egui::Context::default();
        let input = || egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                Pos2::ZERO,
                egui::vec2(1280.0, 2400.0),
            )),
            ..Default::default()
        };
        let render = |app: &mut App| -> egui::FullOutput {
            ctx.run_ui(input(), |ui| show(ui, app))
                .drop_without_applying_deltas();
            ctx.run_ui(input(), |ui| show(ui, app))
        };
        let click_text = |app: &mut App, needle: &str| {
            let output = render(app);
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
            let mut pos = None;
            for clipped in &output.shapes {
                walk(&clipped.shape, needle, &mut pos);
            }
            let pos = pos.unwrap_or_else(|| panic!("sidebar text {needle:?} not rendered"));
            output.drop_without_applying_deltas();
            let press = egui::RawInput {
                events: vec![
                    Event::PointerMoved(pos),
                    Event::PointerButton {
                        pos,
                        button: PointerButton::Primary,
                        pressed: true,
                        modifiers: Modifiers::default(),
                    },
                ],
                ..input()
            };
            ctx.run_ui(press, |ui| show(ui, app))
                .drop_without_applying_deltas();
            let release = egui::RawInput {
                events: vec![Event::PointerButton {
                    pos,
                    button: PointerButton::Primary,
                    pressed: false,
                    modifiers: Modifiers::default(),
                }],
                ..input()
            };
            ctx.run_ui(release, |ui| show(ui, app))
                .drop_without_applying_deltas();
        };

        // Start on Home signed out: Login shows, sidebar is present.
        let texts = rendered_texts(&render(&mut app));
        assert!(
            texts
                .iter()
                .any(|text| text == "Sign in with your Tidal account")
        );
        assert!(texts.iter().any(|text| text == "Downloads"));
        assert!(texts.iter().any(|text| text == "Settings"));

        // Clicking Descargas works signed out and shows the real Downloads view.
        click_text(&mut app, "Downloads");
        assert_eq!(app.view, View::Downloads);
        let texts = rendered_texts(&render(&mut app));
        for expected in [
            "Choose folder",
            "Open folder",
            "Downloaded",
            "No downloads yet.",
        ] {
            assert!(
                texts.iter().any(|text| text == expected),
                "Downloads view missing {expected:?}: {texts:?}"
            );
        }
        assert!(
            !texts
                .iter()
                .any(|text| text == "Sign in with your Tidal account")
        );

        // Clicking Ajustes works signed out too and shows the real Settings view.
        click_text(&mut app, "Settings");
        assert_eq!(app.view, View::Settings);
        let texts = rendered_texts(&render(&mut app));
        for expected in ["Account", "Playback", "Storage", "About"] {
            assert!(
                texts.iter().any(|text| text == expected),
                "Settings view missing {expected:?}: {texts:?}"
            );
        }
        assert!(
            !texts
                .iter()
                .any(|text| text == "Sign in with your Tidal account")
        );
        assert!(texts.iter().any(|text| text == "Downloads"));
    }
}
