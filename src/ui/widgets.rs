//! Shared UI widgets reused across views (cover art, rows, badges, buttons).

use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, Layout, Margin, Pos2, Rect, RichText, Sense,
    Stroke, Vec2,
};

use crate::api::{Album, Artist, Playlist, Track};
use crate::app::{App, LibraryTab, PlaybackStatus};
use crate::covers::{
    ArtworkPalette, CoverSize, cache_file_name, cover_bytes_uri_for_name, cover_header_valid,
    read_cached_cover,
};
use crate::i18n::{self, Language};
use crate::ui::menus;
use crate::ui::theme;

/// egui temp-data key holding the active [`Language`] for widgets that do not
/// receive `&App` (e.g. [`quality_badge`] tooltips). Published by the shell
/// each frame; widgets fall back to English when absent.
pub(crate) const LANGUAGE_TEMP_KEY: &str = "tidal_desktop_ui_language";

fn current_language(ui: &egui::Ui) -> Language {
    ui.ctx().data(|data| {
        data.get_temp::<Language>(egui::Id::unique(LANGUAGE_TEMP_KEY))
            .unwrap_or(Language::En)
    })
}

/// Row height and cover thumb size for track rows.
const TRACK_ROW_HEIGHT: f32 = 56.0;
const TRACK_COVER_PX: f32 = 40.0;
/// Row height and cover size for album/artist/playlist rows.
const MEDIA_ROW_HEIGHT: f32 = 64.0;
const MEDIA_COVER_PX: f32 = 48.0;

/// Compact rounded pill with fixed content-sized bounds.
pub fn badge_pill(
    ui: &mut egui::Ui,
    text: &str,
    fill: Color32,
    stroke: Stroke,
    text_color: Color32,
    font: egui::FontId,
) -> egui::Response {
    let galley = ui
        .painter()
        .layout_no_wrap(text.to_owned(), font, text_color);
    let size = galley.size();
    let (rect, response) =
        ui.allocate_exact_size(Vec2::new(size.x + 14.0, size.y + 4.0), Sense::hover());
    let radius = CornerRadius::same(6);
    let painter = ui.painter();
    painter.rect_filled(rect, radius, fill);
    if stroke.width > 0.0 {
        painter.rect_stroke(rect, radius, stroke, egui::StrokeKind::Inside);
    }
    painter.galley(
        Pos2::new(
            rect.center().x - size.x / 2.0,
            rect.center().y - size.y / 2.0,
        ),
        galley,
        text_color,
    );
    response
}

/// Localized `"MAX"` / `"HI-FI"` pill with a quality tooltip. `None` or blank
/// badges render nothing.
pub fn quality_badge(ui: &mut egui::Ui, badge: Option<&str>) {
    let Some(badge) = badge.map(str::trim).filter(|badge| !badge.is_empty()) else {
        return;
    };
    let strings = i18n::strings(current_language(ui));
    let (fill, fg, stroke, tooltip) = if badge.eq_ignore_ascii_case("MAX") {
        (
            theme::ACCENT,
            theme::BG,
            Stroke::NONE,
            strings.quality_max_tooltip,
        )
    } else {
        (
            theme::SURFACE_ELEVATED,
            theme::ACCENT,
            Stroke::new(1.0, theme::BORDER_STRONG),
            strings.quality_hifi_tooltip,
        )
    };
    let response = badge_pill(ui, badge, fill, stroke, fg, theme::semibold(9.5));
    response.on_hover_text(tooltip);
}

/// Paints a heart toggle button (`active` = filled accent heart). `on_click`
/// runs once per click; the returned response carries the click state,
/// pointing-hand cursor and localized tooltip.
#[allow(dead_code)]
pub fn heart_button(ui: &mut egui::Ui, active: bool, on_click: impl FnOnce()) -> egui::Response {
    heart_button_enabled(ui, active, true, on_click)
}

/// Heart toggle that can be unavailable (`enabled == false`): renders dimmed,
/// has no hover cursor/tooltip and ignores clicks, so rows never mutate from
/// an unverified membership baseline.
pub fn heart_button_enabled(
    ui: &mut egui::Ui,
    active: bool,
    enabled: bool,
    on_click: impl FnOnce(),
) -> egui::Response {
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(Vec2::splat(28.0), sense);
    let hovered = enabled && response.hovered();
    let pressed = enabled && response.is_pointer_button_down_on();
    let bg_radius = CornerRadius::same(theme::RADIUS_SM);
    if active && enabled {
        ui.painter()
            .rect_filled(rect, bg_radius, theme::ACCENT_SOFT);
        ui.painter().rect_stroke(
            rect,
            bg_radius,
            Stroke::new(1.0, theme::accent_outline()),
            egui::StrokeKind::Inside,
        );
    } else if pressed {
        ui.painter()
            .rect_filled(rect, bg_radius, theme::ACTIVE_FILL);
    } else if hovered {
        ui.painter()
            .rect_filled(rect, bg_radius, theme::SURFACE_HOVER);
        ui.painter().rect_stroke(
            rect,
            bg_radius,
            Stroke::new(1.0, theme::BORDER),
            egui::StrokeKind::Inside,
        );
    }
    let color = if !enabled {
        theme::TEXT_MUTED
    } else if active {
        if hovered {
            theme::ACCENT_HOVER
        } else {
            theme::ACCENT
        }
    } else if hovered {
        theme::TEXT
    } else {
        theme::TEXT_SECONDARY
    };
    paint_heart(ui.painter(), rect.center(), 17.0, color, active);
    if enabled {
        crate::ui::controls::focus_ring(ui, &response, rect, theme::RADIUS_SM);
    }
    if !enabled {
        return response;
    }
    crate::ui::controls::pointer_on_hover(ui, &response);
    let strings = i18n::strings(current_language(ui));
    let tooltip = if active {
        strings.favorite_remove
    } else {
        strings.favorite_add
    };
    let response = response.on_hover_text(tooltip);
    if response.clicked() {
        on_click();
    }
    response
}

/// Row favorite/follow toggles require the corresponding membership set to be
/// loaded successfully; until then they stay unavailable.
fn membership_known(app: &App, tab: LibraryTab) -> bool {
    app.library.loaded[tab.index()]
}

fn paint_heart(painter: &egui::Painter, center: Pos2, size: f32, color: Color32, filled: bool) {
    if filled {
        let lobe = size * 0.27;
        painter.circle_filled(center + Vec2::new(-size * 0.22, -size * 0.13), lobe, color);
        painter.circle_filled(center + Vec2::new(size * 0.22, -size * 0.13), lobe, color);
        let points = vec![
            center + Vec2::new(0.0, -size * 0.24),
            center + Vec2::new(size * 0.475, size * 0.03),
            center + Vec2::new(0.0, size * 0.48),
            center + Vec2::new(-size * 0.475, size * 0.03),
        ];
        painter.add(egui::Shape::convex_polygon(points, color, Stroke::NONE));
    } else {
        let steps = 32;
        let points = (0..steps)
            .map(|step| {
                let t = step as f32 / steps as f32 * std::f32::consts::TAU;
                let x = 16.0 * t.sin().powi(3);
                let y_up = 13.0 * t.cos()
                    - 5.0 * (2.0 * t).cos()
                    - 2.0 * (3.0 * t).cos()
                    - (4.0 * t).cos();
                center + Vec2::new(x * size * 0.03, -(y_up + 2.75) * size * 0.033)
            })
            .collect();
        painter.add(egui::Shape::Path(egui::epaint::PathShape::closed_line(
            points,
            Stroke::new(1.5, color),
        )));
    }
}

/// Page heading (30 px SemiBold) with the accent rule underneath.
pub fn page_title(ui: &mut egui::Ui, title: &str) -> egui::Response {
    ui.vertical(|ui| {
        let response = ui.label(
            RichText::new(title)
                .font(theme::semibold(30.0))
                .color(theme::TEXT),
        );
        ui.add_space(2.0);
        let (underline, _) = ui.allocate_exact_size(Vec2::new(40.0, 3.0), Sense::hover());
        ui.painter()
            .rect_filled(underline, CornerRadius::same(2), theme::ACCENT);
        response
    })
    .inner
}

/// Standard card frame: surface, hairline border, 12 px radius.
pub fn card_frame() -> egui::Frame {
    egui::Frame::new()
        .fill(theme::SURFACE)
        .stroke(Stroke::new(1.0, theme::BORDER))
        .corner_radius(CornerRadius::same(theme::RADIUS_LG))
        .inner_margin(Margin::same(16))
}

/// Hero frame used by album/artist/playlist/song headers. The surface is
/// tinted subtly with the current artwork palette; `None` yields the static
/// Midnight Deck surface.
pub fn hero_frame_with_palette(palette: Option<&ArtworkPalette>) -> egui::Frame {
    egui::Frame::new()
        .fill(theme::hero_fill(palette))
        .stroke(Stroke::new(1.0, theme::hero_stroke(palette)))
        .corner_radius(CornerRadius::same(theme::RADIUS_XL))
        .inner_margin(Margin::same(20))
        .shadow(theme::card_shadow())
}

/// Dialog frame for `egui::Modal`: elevated surface, strong border, shadow.
pub fn modal_frame() -> egui::Frame {
    egui::Frame::new()
        .fill(theme::SURFACE_ELEVATED)
        .stroke(Stroke::new(1.0, theme::BORDER_STRONG))
        .corner_radius(CornerRadius::same(theme::RADIUS_XL))
        .inner_margin(Margin::same(20))
        .shadow(theme::card_shadow())
}

/// Framed input surface (search, filters, dialog fields).
pub fn input_frame(focused: bool) -> egui::Frame {
    egui::Frame::new()
        .fill(theme::SURFACE)
        .stroke(if focused {
            Stroke::new(1.5, theme::ACCENT)
        } else {
            Stroke::new(1.0, theme::BORDER)
        })
        .corner_radius(CornerRadius::same(theme::RADIUS_MD))
        .inner_margin(Margin::symmetric(12, 7))
}

/// Icon used by [`empty_state`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EmptyIcon {
    Search,
    Music,
    Download,
    Playlist,
    Error,
}

/// Centered empty/placeholder state with a vector icon badge.
pub fn empty_state(ui: &mut egui::Ui, icon: EmptyIcon, message: &str) {
    ui.vertical_centered(|ui| {
        ui.add_space(28.0);
        let (rect, _) = ui.allocate_exact_size(Vec2::splat(56.0), Sense::hover());
        let painter = ui.painter();
        painter.circle_filled(rect.center(), 28.0, theme::SURFACE_ELEVATED);
        painter.circle_stroke(rect.center(), 28.0, Stroke::new(1.0, theme::BORDER));
        paint_empty_icon(painter, rect, icon, theme::TEXT_SECONDARY);
        ui.add_space(10.0);
        ui.add(
            egui::Label::new(
                RichText::new(message)
                    .font(theme::regular(13.5))
                    .color(theme::TEXT_SECONDARY),
            )
            .wrap(),
        );
        ui.add_space(16.0);
    });
}

fn paint_empty_icon(p: &egui::Painter, rect: Rect, icon: EmptyIcon, color: Color32) {
    let c = rect.center();
    let stroke = Stroke::new(1.7, color);
    let accent = theme::ACCENT;
    match icon {
        EmptyIcon::Search => {
            p.circle_stroke(c + Vec2::new(-2.0, -2.0), 8.0, stroke);
            p.line_segment(
                [c + Vec2::new(4.0, 4.0), c + Vec2::new(10.0, 10.0)],
                Stroke::new(2.0, accent),
            );
        }
        EmptyIcon::Music => {
            p.line_segment(
                [c + Vec2::new(-6.0, 6.0), c + Vec2::new(-6.0, -8.0)],
                stroke,
            );
            p.line_segment([c + Vec2::new(6.0, 3.0), c + Vec2::new(6.0, -11.0)], stroke);
            p.line_segment(
                [c + Vec2::new(-6.0, -8.0), c + Vec2::new(6.0, -11.0)],
                Stroke::new(2.0, accent),
            );
            p.circle_filled(c + Vec2::new(-9.0, 7.0), 3.2, accent);
            p.circle_filled(c + Vec2::new(3.0, 4.0), 3.2, accent);
        }
        EmptyIcon::Download => {
            p.line_segment([c + Vec2::new(0.0, -11.0), c + Vec2::new(0.0, 4.0)], stroke);
            p.line_segment([c + Vec2::new(-5.0, -1.0), c + Vec2::new(0.0, 4.0)], stroke);
            p.line_segment([c + Vec2::new(5.0, -1.0), c + Vec2::new(0.0, 4.0)], stroke);
            p.line_segment(
                [c + Vec2::new(-10.0, 9.0), c + Vec2::new(10.0, 9.0)],
                Stroke::new(2.0, accent),
            );
        }
        EmptyIcon::Playlist => {
            for offset in [-8.0_f32, -2.0, 4.0] {
                p.line_segment(
                    [c + Vec2::new(-11.0, offset), c + Vec2::new(4.0, offset)],
                    stroke,
                );
            }
            p.circle_stroke(c + Vec2::new(8.0, 7.0), 4.5, Stroke::new(1.7, accent));
            p.circle_filled(c + Vec2::new(8.0, 7.0), 1.5, accent);
        }
        EmptyIcon::Error => {
            p.circle_stroke(c, 11.0, Stroke::new(1.8, theme::ERROR));
            p.line_segment(
                [c + Vec2::new(0.0, -5.0), c + Vec2::new(0.0, 2.0)],
                Stroke::new(2.0, theme::ERROR),
            );
            p.circle_filled(c + Vec2::new(0.0, 6.0), 1.4, theme::ERROR);
        }
    }
}

/// Centered error state with icon, wrapped message and a Retry button.
pub fn error_state(ui: &mut egui::Ui, message: &str, retry_label: &str, on_retry: impl FnOnce()) {
    let mut retry = false;
    ui.vertical_centered(|ui| {
        ui.add_space(36.0);
        let (rect, _) = ui.allocate_exact_size(Vec2::splat(56.0), Sense::hover());
        let painter = ui.painter();
        painter.circle_filled(rect.center(), 28.0, theme::ERROR_SOFT);
        painter.circle_stroke(
            rect.center(),
            28.0,
            Stroke::new(1.0, theme::ERROR.gamma_multiply(0.55)),
        );
        paint_empty_icon(painter, rect, EmptyIcon::Error, theme::ERROR);
        ui.add_space(12.0);
        ui.add(
            egui::Label::new(
                RichText::new(message)
                    .font(theme::regular(13.5))
                    .color(theme::ERROR),
            )
            .wrap(),
        );
        ui.add_space(12.0);
        if crate::ui::controls::button(
            ui,
            retry_label,
            crate::ui::controls::ButtonVariant::Secondary,
            true,
        )
        .clicked()
        {
            retry = true;
        }
        ui.add_space(12.0);
    });
    if retry {
        on_retry();
    }
}

/// Inline error banner with a retry action (replaces ad-hoc error frames).
pub fn error_banner(ui: &mut egui::Ui, message: &str, retry_label: &str, on_retry: impl FnOnce()) {
    egui::Frame::new()
        .fill(theme::SURFACE_ELEVATED)
        .stroke(Stroke::new(1.0, theme::ERROR.gamma_multiply(0.55)))
        .corner_radius(CornerRadius::same(theme::RADIUS_MD))
        .inner_margin(Margin::symmetric(12, 8))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 10.0;
                let (icon_rect, _) = ui.allocate_exact_size(Vec2::splat(22.0), Sense::hover());
                let painter = ui.painter();
                painter.circle_filled(icon_rect.center(), 11.0, theme::ERROR_SOFT);
                painter.circle_stroke(
                    icon_rect.center(),
                    11.0,
                    Stroke::new(1.0, theme::ERROR.gamma_multiply(0.6)),
                );
                painter.text(
                    icon_rect.center(),
                    Align2::CENTER_CENTER,
                    "!",
                    theme::semibold(12.0),
                    theme::ERROR,
                );
                ui.add(
                    egui::Label::new(
                        RichText::new(message)
                            .font(theme::regular(13.0))
                            .color(theme::ERROR),
                    )
                    .wrap(),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if crate::ui::controls::small_button(
                        ui,
                        retry_label,
                        crate::ui::controls::ButtonVariant::Secondary,
                        true,
                    )
                    .clicked()
                    {
                        on_retry();
                    }
                });
            });
        });
}

/// Consistent loading row used by simple loading states.
pub fn loading_state(ui: &mut egui::Ui, label: &str) {
    ui.vertical_centered(|ui| {
        ui.add_space(24.0);
        ui.add(egui::Spinner::new().size(20.0).color(theme::ACCENT));
        ui.add_space(8.0);
        ui.label(
            RichText::new(label)
                .font(theme::regular(13.5))
                .color(theme::TEXT_SECONDARY),
        );
        ui.add_space(12.0);
    });
}

/// Section heading used by grouped lists (Playlists, detail views).
pub fn section_header(ui: &mut egui::Ui, title: &str) {
    ui.label(
        RichText::new(title)
            .font(theme::semibold(16.0))
            .color(theme::TEXT),
    );
}

/// Options for [`show_track_row`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TrackRowActions {
    /// When true the row itself starts single-track playback on double-click
    /// or Enter. When false the returned bool reports the activation so the
    /// caller can call `play_now` with its own ordering (Library tab).
    pub play_on_double_click: bool,
    /// Zero-based occurrence ordinal among rows sharing this track id (see
    /// [`track_duplicate_ordinal`]). Keeps popup/anchor state distinct for
    /// repeated track ids without tying identity to the positional row index.
    pub duplicate_ordinal: u32,
}

/// Occurrence ordinal of `tracks[index]` among rows with the same track id.
/// Unique ids always yield `0` (so removing/reordering other rows preserves
/// entity binding); only repeated ids get `1`, `2`, ... for their later copies.
pub fn track_duplicate_ordinal(tracks: &[Track], index: usize) -> u32 {
    let Some(track) = tracks.get(index) else {
        return 0;
    };
    tracks[..index]
        .iter()
        .filter(|other| other.id == track.id)
        .count() as u32
}

fn allocate_row(ui: &mut egui::Ui, height: f32) -> (Rect, egui::Response) {
    let width = ui.available_width();
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, height), Sense::click());
    let pill = rect.shrink2(Vec2::new(0.0, 3.0));
    let radius = CornerRadius::same(theme::RADIUS_LG);
    if response.is_pointer_button_down_on() {
        ui.painter().rect_filled(pill, radius, theme::ACTIVE_FILL);
    } else if response.hovered() {
        ui.painter()
            .rect_filled(pill, radius, theme::SURFACE_ELEVATED);
        ui.painter().rect_stroke(
            pill,
            radius,
            Stroke::new(1.0, theme::BORDER),
            egui::StrokeKind::Inside,
        );
    }
    crate::ui::controls::focus_ring(ui, &response, pill, theme::RADIUS_LG);
    crate::ui::controls::pointer_on_hover(ui, &response);
    (rect, response)
}

fn row_contents(
    ui: &mut egui::Ui,
    rect: Rect,
    salt: impl std::hash::Hash + std::fmt::Debug,
) -> egui::Ui {
    let content_rect = Rect::from_min_max(
        Pos2::new(rect.left() + 10.0, rect.top() + 4.0),
        Pos2::new(rect.right() - 10.0, rect.bottom() - 4.0),
    );
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(content_rect)
            .layout(Layout::left_to_right(egui::Align::Center))
            .id_salt(("row_contents", salt)),
    );
    child.spacing_mut().item_spacing.x = 10.0;
    child
}

fn row_activated(ui: &egui::Ui, response: &egui::Response) -> bool {
    response.double_clicked()
        || (response.has_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter)))
}

/// Entity-specific popup id: an open row menu stays bound to the entity it was
/// opened for and never follows positional row allocation when items are
/// removed or reordered.
fn row_menu_id(
    kind: &'static str,
    id: impl std::hash::Hash + std::fmt::Debug,
    occurrence: u32,
) -> egui::Id {
    // `occurrence` distinguishes repeated ids (e.g. a track listed twice in an
    // album) while unique entities always use 0, independent of row position.
    egui::Id::unique(("row_menu", kind, id, occurrence))
}

/// How the row's `⋯` trigger was activated this frame.
#[derive(Clone, Copy, Debug)]
struct MoreTrigger {
    clicked: bool,
    /// Keyboard activation (Enter/Space on the focused button) has no pointer
    /// position, so the popup must anchor to the widget rect instead.
    keyboard: bool,
    rect: Rect,
}

fn more_trigger(response: &egui::Response) -> MoreTrigger {
    let clicked = response.clicked();
    MoreTrigger {
        clicked,
        // `clicked()` also covers Enter/Space (and accessibility) activation,
        // which sets FAKE_PRIMARY_CLICKED instead of a pointer primary click.
        keyboard: clicked && !response.clicked_by(egui::PointerButton::Primary),
        rect: response.interact_rect,
    }
}

/// Opens the shared row context menu. Both a secondary click anywhere over the
/// row and a primary click / keyboard activation (Enter/Space) on its `⋯`
/// trigger open the same entity-bound popup; a normal primary click on the row
/// closes it again. Pointer activations stay anchored at the pointer position;
/// keyboard activations anchor to the overflow button rect.
fn row_context_menu(
    ctx: &egui::Context,
    row: &egui::Response,
    menu_id: egui::Id,
    more: MoreTrigger,
    add_contents: impl FnOnce(&mut egui::Ui),
) {
    let secondary = row.secondary_clicked() || row.container_secondary_clicked();
    let open = more.clicked || secondary;
    let anchor_key = menu_id.with("anchor");
    let pointer_anchor = secondary || (more.clicked && !more.keyboard);
    if pointer_anchor {
        if let Some(pos) = ctx
            .pointer_interact_pos()
            .or_else(|| ctx.pointer_hover_pos())
        {
            ctx.data_mut(|data| data.insert_temp(anchor_key, pos));
        }
    } else if more.clicked && more.keyboard {
        // Keyboard activation must not inherit an old pointer anchor.
        ctx.data_mut(|data| data.remove::<egui::Pos2>(anchor_key));
    }
    let set = if open {
        Some(egui::SetOpenCommand::Bool(true))
    } else if row.clicked() || row.double_clicked() {
        Some(egui::SetOpenCommand::Bool(false))
    } else {
        None
    };
    // The popup keeps its anchor across frames: pointer openings remember the
    // click position; keyboard openings (or no pointer position) anchor to the
    // overflow button rect so the menu still paints for Enter/Space.
    let popup = egui::Popup::menu(row).id(menu_id);
    let popup = if more.clicked && more.keyboard && open {
        popup.anchor(egui::PopupAnchor::ParentRect(more.rect))
    } else if let Some(pos) = ctx.data(|data| data.get_temp::<egui::Pos2>(anchor_key)) {
        popup.anchor(egui::PopupAnchor::Position(pos))
    } else {
        popup.anchor(egui::PopupAnchor::ParentRect(more.rect))
    };
    popup.open_memory(set).show(add_contents);
}

fn two_line_text(
    ui: &mut egui::Ui,
    width: f32,
    title: &str,
    subtitle: &str,
    title_size: f32,
    subtitle_size: f32,
    title_color: Color32,
) {
    ui.allocate_ui_with_layout(Vec2::new(width, 42.0), Layout::top_down(Align::Min), |ui| {
        ui.spacing_mut().item_spacing.y = 2.0;
        ui.add(
            egui::Label::new(
                RichText::new(title)
                    .font(theme::semibold(title_size))
                    .color(title_color),
            )
            .truncate(),
        );
        if !subtitle.is_empty() {
            ui.add(
                egui::Label::new(
                    RichText::new(subtitle)
                        .font(theme::regular(subtitle_size))
                        .color(theme::TEXT_SECONDARY),
                )
                .truncate(),
            );
        }
    });
}

fn paint_play_glyph(painter: &egui::Painter, center: Pos2, size: f32, color: Color32) {
    let points = vec![
        center + Vec2::new(-size * 0.38, -size * 0.55),
        center + Vec2::new(size * 0.62, 0.0),
        center + Vec2::new(-size * 0.38, size * 0.55),
    ];
    painter.add(egui::Shape::convex_polygon(points, color, Stroke::NONE));
}

fn track_subtitle(track: &Track) -> String {
    let artist = track.artist_names();
    let album = track.album_title();
    match (artist.is_empty(), album.is_empty()) {
        (false, false) => format!("{artist} · {album}"),
        (false, true) => artist,
        (true, false) => album.to_owned(),
        (true, true) => String::new(),
    }
}

/// Track row: optional index, cover thumb, title, artist · album, duration,
/// quality badge, inline heart toggle and the `⋯` trigger/right-click hook
/// (wired to the shared context menu in Task 14). Returns true when the row
/// was double-clicked or Enter was pressed while focused.
pub fn show_track_row(
    ui: &mut egui::Ui,
    app: &mut App,
    track: &Track,
    index: Option<u32>,
    actions: TrackRowActions,
) -> bool {
    let strings = i18n::strings(app.lang);
    let is_current = app.playback.status != PlaybackStatus::Stopped
        && app
            .playback
            .track
            .as_ref()
            .is_some_and(|current| current.id == track.id);
    let (rect, row) = allocate_row(ui, TRACK_ROW_HEIGHT);
    if is_current {
        let bar = Rect::from_center_size(
            Pos2::new(rect.left() + 4.0, rect.center().y),
            Vec2::new(3.0, 20.0),
        );
        ui.painter()
            .rect_filled(bar, CornerRadius::same(2), theme::ACCENT);
    }
    let mut child = row_contents(ui, rect, ("track", track.id, index));
    let total = child.available_width();
    let index_w = if index.is_some() { 26.0 } else { 0.0 };
    // Layout budget: keep room for the title/subtitle first, then fit the
    // optional metadata/actions only when the row is wide enough. This keeps
    // rows readable inside a narrow content area (for example with the right
    // panel open) instead of letting columns overlap.
    let base_items = if index.is_some() { 4.0 } else { 3.0 };
    let mut fixed = index_w + TRACK_COVER_PX + 28.0 + (base_items - 1.0) * 10.0;
    let mut budget = total - fixed - 110.0;
    let show_heart = budget >= 38.0;
    if show_heart {
        budget -= 38.0;
        fixed += 38.0;
    }
    let show_duration = budget >= 54.0;
    if show_duration {
        budget -= 54.0;
        fixed += 54.0;
    }
    let show_badge = budget >= 60.0;
    if show_badge {
        fixed += 60.0;
    }
    let text_w = (total - fixed).max(80.0);
    if let Some(number) = index {
        let (idx_rect, _) = child.allocate_exact_size(Vec2::new(26.0, 22.0), Sense::hover());
        let show_play = row.hovered() || row.has_focus();
        let painter = child.painter();
        if is_current || show_play {
            let color = if is_current {
                theme::ACCENT
            } else {
                theme::TEXT
            };
            paint_play_glyph(painter, idx_rect.center(), 11.0, color);
        } else {
            painter.text(
                idx_rect.right_center() - Vec2::new(2.0, 0.0),
                Align2::RIGHT_CENTER,
                number.to_string(),
                theme::regular(12.5),
                theme::TEXT_MUTED,
            );
        }
    }
    show_cover(
        &mut child,
        app,
        track.cover(),
        CoverSize::Thumb,
        TRACK_COVER_PX,
        f32::from(theme::RADIUS_SM),
    );
    let subtitle = track_subtitle(track);
    two_line_text(
        &mut child,
        text_w,
        &track.title,
        &subtitle,
        14.0,
        12.0,
        if is_current {
            theme::ACCENT
        } else {
            theme::TEXT
        },
    );
    let mut more = MoreTrigger {
        clicked: false,
        keyboard: false,
        rect,
    };
    child.with_layout(Layout::right_to_left(Align::Center), |ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        let response = crate::ui::controls::icon_glyph_button(ui, "⋯", 28.0, true)
            .on_hover_text(strings.more_actions);
        more = more_trigger(&response);
        if show_heart {
            let toggle_enabled = membership_known(app, LibraryTab::Tracks);
            let active = app.is_track_favorite(track.id);
            let toggled = std::cell::Cell::new(false);
            let _ = heart_button_enabled(ui, active, toggle_enabled, || toggled.set(true));
            if toggled.get() {
                app.set_track_favorite(track.id, !active);
            }
        }
        if show_badge {
            quality_badge(ui, track.quality_badge());
        }
        if show_duration {
            ui.label(
                RichText::new(track.duration_display())
                    .font(theme::regular(12.5))
                    .color(theme::TEXT_MUTED),
            );
        }
    });
    let requested = row_activated(ui, &row);
    row_context_menu(
        ui.ctx(),
        &row,
        row_menu_id("track", track.id, actions.duplicate_ordinal),
        more,
        |ui| {
            menus::track_context_menu(ui, app, track);
        },
    );
    if requested && actions.play_on_double_click {
        app.play_now(std::slice::from_ref(track), 0, false);
    }
    requested
}

/// Album row: 48 px cover, title, artist, quality badge, inline heart
/// (`set_album_favorite`) and the `⋯` / right-click shared album menu. Returns
/// true when double-clicked or activated with Enter.
pub fn show_album_row(ui: &mut egui::Ui, app: &mut App, album: &Album) -> bool {
    let strings = i18n::strings(app.lang);
    let (rect, row) = allocate_row(ui, MEDIA_ROW_HEIGHT);
    let mut child = row_contents(ui, rect, ("album", album.id));
    let total = child.available_width();
    let fixed = MEDIA_COVER_PX + 50.0 + 28.0 + 28.0 + 4.0 * 10.0;
    let text_w = (total - fixed).max(80.0);
    show_cover(
        &mut child,
        app,
        album.cover.as_deref(),
        CoverSize::Thumb,
        MEDIA_COVER_PX,
        f32::from(theme::RADIUS_SM),
    );
    two_line_text(
        &mut child,
        text_w,
        &album.title,
        album.artist_name(),
        14.0,
        12.5,
        theme::TEXT,
    );
    let mut more = MoreTrigger {
        clicked: false,
        keyboard: false,
        rect,
    };
    child.with_layout(Layout::right_to_left(Align::Center), |ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        let response = crate::ui::controls::icon_glyph_button(ui, "⋯", 28.0, true)
            .on_hover_text(strings.more_actions);
        more = more_trigger(&response);
        let toggle_enabled = membership_known(app, LibraryTab::Albums);
        let active = app.is_album_favorite(album.id);
        let toggled = std::cell::Cell::new(false);
        let _ = heart_button_enabled(ui, active, toggle_enabled, || toggled.set(true));
        if toggled.get() {
            app.set_album_favorite(album.id, !active);
        }
        quality_badge(ui, album.quality_badge());
    });
    let requested = row_activated(ui, &row);
    row_context_menu(
        ui.ctx(),
        &row,
        row_menu_id("album", album.id, 0),
        more,
        |ui| {
            menus::album_context_menu(ui, app, album);
        },
    );
    requested
}

/// Artist row: circular picture (when present), name and inline follow heart
/// (`set_artist_follow`). Returns true when double-clicked or activated with
/// Enter.
pub fn show_artist_row(ui: &mut egui::Ui, app: &mut App, artist: &Artist) -> bool {
    let (rect, row) = allocate_row(ui, MEDIA_ROW_HEIGHT);
    let mut child = row_contents(ui, rect, ("artist", artist.id));
    let total = child.available_width();
    let fixed = MEDIA_COVER_PX + 28.0 + 3.0 * 10.0;
    let text_w = (total - fixed).max(80.0);
    show_cover(
        &mut child,
        app,
        artist.picture.as_deref(),
        CoverSize::Thumb,
        MEDIA_COVER_PX,
        MEDIA_COVER_PX / 2.0,
    );
    two_line_text(
        &mut child,
        text_w,
        &artist.name,
        "",
        14.0,
        12.5,
        theme::TEXT,
    );
    child.with_layout(Layout::right_to_left(egui::Align::Center), |ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        let toggle_enabled = membership_known(app, LibraryTab::Artists);
        let active = app.is_artist_followed(artist.id);
        let toggled = std::cell::Cell::new(false);
        let _ = heart_button_enabled(ui, active, toggle_enabled, || toggled.set(true));
        if toggled.get() {
            app.set_artist_follow(artist.id, !active);
        }
    });
    row_activated(ui, &row)
}

/// Playlist row: 48 px cover, title, optional track count and the `⋯` /
/// right-click shared playlist menu. Returns true when double-clicked or
/// activated with Enter.
pub fn show_playlist_row(ui: &mut egui::Ui, app: &mut App, playlist: &Playlist) -> bool {
    show_playlist_row_inner(ui, app, playlist, None)
}

/// Playlist row variant that appends a localized kind label to the subtitle
/// (used by the Playlists list view: Owned / Saved / From Tidal).
pub fn show_playlist_row_with_kind(
    ui: &mut egui::Ui,
    app: &mut App,
    playlist: &Playlist,
    kind_label: &str,
) -> bool {
    show_playlist_row_inner(ui, app, playlist, Some(kind_label))
}

fn show_playlist_row_inner(
    ui: &mut egui::Ui,
    app: &mut App,
    playlist: &Playlist,
    kind_label: Option<&str>,
) -> bool {
    let strings = i18n::strings(app.lang);
    let (rect, row) = allocate_row(ui, MEDIA_ROW_HEIGHT);
    let mut child = row_contents(ui, rect, ("playlist", playlist.uuid.as_str()));
    let total = child.available_width();
    let fixed = MEDIA_COVER_PX + 28.0 + 30.0 + 2.0 * 10.0;
    let text_w = (total - fixed).max(80.0);
    show_cover(
        &mut child,
        app,
        playlist.cover.as_deref(),
        CoverSize::Thumb,
        MEDIA_COVER_PX,
        f32::from(theme::RADIUS_SM),
    );
    let count = playlist
        .number_of_tracks
        .map(|count| {
            strings
                .library_track_count
                .replace("{count}", &count.to_string())
        })
        .unwrap_or_default();
    let subtitle = match (count.is_empty(), kind_label) {
        (false, Some(label)) => format!("{count} · {label}"),
        (true, Some(label)) => label.to_owned(),
        (false, None) => count,
        (true, None) => String::new(),
    };
    two_line_text(
        &mut child,
        text_w,
        &playlist.title,
        &subtitle,
        14.0,
        12.5,
        theme::TEXT,
    );
    let mut more = MoreTrigger {
        clicked: false,
        keyboard: false,
        rect,
    };
    child.with_layout(Layout::right_to_left(egui::Align::Center), |ui| {
        let response = crate::ui::controls::icon_glyph_button(ui, "⋯", 28.0, true)
            .on_hover_text(strings.more_actions);
        more = more_trigger(&response);
    });
    let requested = row_activated(ui, &row);
    let kind = playlist.kind(&app.library.owned_ids);
    row_context_menu(
        ui.ctx(),
        &row,
        row_menu_id("playlist", playlist.uuid.as_str(), 0),
        more,
        |ui| {
            menus::playlist_context_menu(ui, app, playlist, kind);
        },
    );
    requested
}

/// `bytes://` URI under which a cached cover is registered with egui, so
/// different covers and sizes never share an entry in the texture cache.
pub(crate) fn cover_bytes_uri(cover: &str, size: CoverSize) -> String {
    cover_bytes_uri_for_name(&cache_file_name(cover, size))
}

/// First alphanumeric character of `cover` uppercased for placeholders, or a
/// music note when there is no identifier to derive an initial from.
fn placeholder_initial(cover: Option<&str>) -> String {
    cover
        .and_then(|cover| cover.trim().chars().find(|c| c.is_alphanumeric()))
        .map(|c| c.to_uppercase().collect())
        .unwrap_or_else(|| "♪".to_owned())
}

/// Loader errors that mean this egui context cannot decode images at all
/// (loaders not installed or scheme unsupported) rather than the cached bytes
/// being bad. They must never invalidate a disk entry.
fn loader_unavailable(err: &egui::load::LoadError) -> bool {
    matches!(
        err,
        egui::load::LoadError::NoImageLoaders
            | egui::load::LoadError::NotSupported
            | egui::load::LoadError::NoMatchingBytesLoader
            | egui::load::LoadError::NoMatchingImageLoader { .. }
            | egui::load::LoadError::NoMatchingTextureLoader
    )
}

/// Drops an unusable cached cover and its egui decode state, then queues a
/// fresh download so a later frame can recover. While that fetch is in flight
/// `get` stays deduplicated and returns `None` (placeholder).
fn discard_bad_cache_entry(
    app: &mut App,
    cover: &str,
    size: CoverSize,
    uri: &str,
    ctx: &egui::Context,
    allow_fetch: bool,
) {
    app.covers.invalidate(cover, size);
    // Clears the included bytes, the image loader's cached decode error and
    // any texture state for this URI so the refetched file is decoded afresh.
    ctx.forget_image(uri);
    if allow_fetch {
        let _ = app.covers.get(cover, size);
    }
}

/// Paints a `px`×`px` cover with corner `rounding`:
///
/// - On a usable disk-cache hit the image bytes are read (bounded by
///   [`crate::covers::MAX_COVER_BYTES`]), validated cheaply, and rendered with
///   `egui::Image::from_bytes` under a stable `bytes://<cache file name>` URI.
///   Later frames reuse egui's cached decode state through the same URI
///   (`egui::Image::from_uri`) without touching the disk again.
/// - If the cached entry is unreadable, oversized, not an image, or fails
///   egui decoding, the entry and its egui image URI are invalidated, a fresh
///   download is queued, and the themed placeholder is painted for this frame.
/// - Without a cached file (no cover, pending download) the rounded placeholder
///   in the theme surface color with an initial letter is drawn; the worker
///   requests a repaint when the download lands.
///
/// Per frame the cached file is bounded-read and only its header is parsed
/// (no full pixel decode on the UI thread); egui decodes the bytes once per
/// URI and `try_load_texture` reports cached/pending/failed decode state.
pub fn show_cover(
    ui: &mut egui::Ui,
    app: &mut App,
    cover: Option<&str>,
    size: CoverSize,
    px: f32,
    rounding: f32,
) {
    show_cover_with(ui, app, cover, size, px, rounding, true);
}

/// Like [`show_cover`], but only renders a cover that is already cached on
/// disk (or already decoded in egui): never queues a background fetch, never
/// touches CoverCache pending/cooldown state and never repairs a bad cache
/// entry by downloading it again. Used by the signed-out/offline Downloads
/// view so saved rows cannot trigger artwork requests.
pub fn show_cover_cached_only(
    ui: &mut egui::Ui,
    app: &mut App,
    cover: Option<&str>,
    size: CoverSize,
    px: f32,
    rounding: f32,
) {
    show_cover_with(ui, app, cover, size, px, rounding, false);
}

fn show_cover_with(
    ui: &mut egui::Ui,
    app: &mut App,
    cover: Option<&str>,
    size: CoverSize,
    px: f32,
    rounding: f32,
    allow_fetch: bool,
) {
    let px = px.max(0.0);
    let radius = CornerRadius::same(rounding.round().clamp(0.0, 255.0) as u8);
    let cover = cover.map(str::trim).filter(|cover| !cover.is_empty());
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(px), Sense::hover());
    if let Some(cover) = cover {
        let ctx = ui.ctx().clone();
        let uri = cover_bytes_uri(cover, size);
        // Fast path: egui already holds this cover (decoded or decoding) from
        // an earlier frame. Render straight from its cached state — no disk
        // read, header parse or bytes clone. Prune/clear/invalidation call
        // `forget_image`, which drops this state so the read-and-validate path
        // below runs again on the next frame.
        if ctx
            .try_load_texture(
                &uri,
                egui::TextureOptions::LINEAR,
                egui::load::SizeHint::default(),
            )
            .is_ok()
        {
            let image = egui::Image::from_uri(uri)
                .fit_to_exact_size(Vec2::splat(px))
                .corner_radius(radius);
            ui.put(rect, image);
            paint_cover_border(ui, rect, radius);
            return;
        }
        let cached = if allow_fetch {
            app.covers.get(cover, size)
        } else {
            app.covers.get_cached(cover, size)
        };
        if let Some(path) = cached {
            let usable = match read_cached_cover(&path) {
                Ok(bytes) if cover_header_valid(&bytes) => Some(bytes),
                _ => None,
            };
            match usable {
                Some(bytes) => {
                    // Mirror `Image::from_bytes` (include bytes + load texture)
                    // so a decode failure is observed here instead of being
                    // hidden inside the widget; once decoded, later frames take
                    // the fast path above.
                    ctx.include_bytes(uri.clone(), bytes.clone());
                    match ctx.try_load_texture(
                        &uri,
                        egui::TextureOptions::LINEAR,
                        egui::load::SizeHint::default(),
                    ) {
                        Ok(_) => {
                            let image = egui::Image::from_bytes(uri, bytes)
                                .fit_to_exact_size(Vec2::splat(px))
                                .corner_radius(radius);
                            ui.put(rect, image);
                            paint_cover_border(ui, rect, radius);
                            return;
                        }
                        Err(err) if loader_unavailable(&err) => {
                            // Environment without image loaders: keep the disk
                            // entry and fall through to the placeholder.
                        }
                        Err(_) => {
                            discard_bad_cache_entry(app, cover, size, &uri, &ctx, allow_fetch);
                        }
                    }
                }
                None => discard_bad_cache_entry(app, cover, size, &uri, &ctx, allow_fetch),
            }
        }
    }
    let painter = ui.painter();
    painter.rect_filled(rect, radius, theme::SURFACE);
    paint_cover_border(ui, rect, radius);
    if px >= 12.0 {
        if px >= 24.0 {
            ui.painter()
                .circle_filled(rect.center(), px * 0.32, theme::SURFACE_ELEVATED);
        }
        // Matches the historical 64 px bar placeholder (24 pt semibold) and
        // scales down/up for smaller rows and larger detail headers.
        let font_px = (px * 0.375).clamp(10.0, 64.0);
        ui.painter().text(
            rect.center(),
            Align2::CENTER_CENTER,
            placeholder_initial(cover),
            theme::semibold(font_px),
            theme::ACCENT,
        );
    }
}

fn paint_cover_border(ui: &egui::Ui, rect: Rect, radius: CornerRadius) {
    ui.painter().rect_stroke(
        rect,
        radius,
        Stroke::new(1.0, theme::BORDER),
        egui::StrokeKind::Inside,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    use eframe::egui::{self, CornerRadius, Pos2, Rect, Shape, Vec2};

    use crate::app::{App, LoginUiState};
    use crate::config::{APP_DIR, Config, ConfigWriter, Paths};
    use crate::covers::MAX_COVER_BYTES;
    use crate::covers::cache_file_name;
    use crate::covers::test_support::{Reply, TestServer, encode_jpeg, encode_png};
    use crate::i18n::Language;
    use crate::ui::theme;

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

    fn raw_input() -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(320.0, 240.0))),
            ..Default::default()
        }
    }

    /// A tiny real JPEG so the egui image loader can decode it.
    fn tiny_jpeg() -> Vec<u8> {
        let image = image::RgbaImage::from_pixel(8, 8, image::Rgba([0x3D, 0xD6, 0xF5, 0xFF]));
        let mut bytes = Vec::new();
        image::DynamicImage::ImageRgba8(image)
            .write_to(
                &mut std::io::Cursor::new(&mut bytes),
                image::ImageFormat::Jpeg,
            )
            .unwrap();
        bytes
    }

    fn rect_shapes(output: &egui::FullOutput) -> Vec<&egui::epaint::RectShape> {
        output
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                Shape::Rect(rect) => Some(rect),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn cover_bytes_uri_is_stable_distinct_and_derived_from_cache_file_name() {
        let thumb = cover_bytes_uri("abc-def-123", CoverSize::Thumb);
        let large = cover_bytes_uri("abc-def-123", CoverSize::Large);
        let other = cover_bytes_uri("other-cover", CoverSize::Thumb);
        assert_eq!(thumb, cover_bytes_uri("abc-def-123", CoverSize::Thumb));
        assert_eq!(
            thumb,
            format!(
                "bytes://{}",
                cache_file_name("abc-def-123", CoverSize::Thumb)
            )
        );
        assert_eq!(
            cover_bytes_uri("  abc-def-123  ", CoverSize::Thumb),
            thumb,
            "surrounding whitespace must not create a second texture entry"
        );
        assert!(thumb.starts_with("bytes://") && thumb.ends_with(".jpg"));
        assert_ne!(thumb, large);
        assert_ne!(thumb, other);
        assert_ne!(large, other);
    }

    #[test]
    fn placeholder_initial_is_first_alphanumeric_or_note() {
        assert_eq!(placeholder_initial(None), "♪");
        assert_eq!(placeholder_initial(Some("   ")), "♪");
        assert_eq!(placeholder_initial(Some("  blue-monday")), "B");
        assert_eq!(placeholder_initial(Some("-123-abc")), "1");
        assert_eq!(placeholder_initial(Some("álbum")), "Á");
    }

    #[test]
    fn show_cover_placeholder_allocates_exact_size_with_surface_rounding() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = test_app(&dir);
        let ctx = egui::Context::default();

        // No cover at all: placeholder 64x64, surface fill, requested rounding.
        let mut used = Vec2::ZERO;
        let output = ctx.run_ui(raw_input(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                ui.vertical(|ui| {
                    show_cover(ui, &mut app, None, CoverSize::Thumb, 64.0, 10.0);
                    used = ui.min_rect().size();
                });
            });
        });
        assert_eq!(used, Vec2::splat(64.0));
        let rects = rect_shapes(&output);
        assert!(
            rects.iter().any(|r| {
                r.rect.size() == Vec2::splat(64.0)
                    && r.fill == theme::SURFACE
                    && r.corner_radius == CornerRadius::same(10)
            }),
            "expected a rounded 64x64 surface placeholder, got {:?}",
            rects
                .iter()
                .map(|r| (r.rect, r.fill, r.corner_radius))
                .collect::<Vec<_>>()
        );
        output.drop_without_applying_deltas();

        // Blank covers count as absent: placeholder again, nothing queued.
        let mut used = Vec2::ZERO;
        let output = ctx.run_ui(raw_input(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                ui.vertical(|ui| {
                    show_cover(ui, &mut app, Some("   "), CoverSize::Large, 36.0, 6.0);
                    used = ui.min_rect().size();
                });
            });
        });
        assert_eq!(used, Vec2::splat(36.0));
        let rects = rect_shapes(&output);
        assert!(
            rects.iter().any(|r| {
                r.rect.size() == Vec2::splat(36.0)
                    && r.fill == theme::SURFACE
                    && r.corner_radius == CornerRadius::same(6)
            }),
            "expected a rounded 36x36 surface placeholder"
        );
        assert_eq!(app.covers.cache_size_bytes(), 0);
        output.drop_without_applying_deltas();
    }

    #[test]
    fn show_cover_cache_hit_renders_decoded_image_without_placeholder() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = test_app(&dir);
        // Loopback URL (never fetched: the file already exists) so even a
        // regression that requeues could not reach a real network host.
        let cover = "http://127.0.0.1:9/cache-hit.jpg";
        let path = app.covers.cover_path(cover, CoverSize::Thumb);
        std::fs::write(&path, tiny_jpeg()).unwrap();

        let ctx = egui::Context::default();
        egui_extras::install_image_loaders(&ctx);
        let mut first_size = None;
        let mut saw_placeholder = false;
        let mut decoded = false;
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let mut used = Vec2::ZERO;
            let output = ctx.run_ui(raw_input(), |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    ui.vertical(|ui| {
                        show_cover(ui, &mut app, Some(cover), CoverSize::Thumb, 64.0, 10.0);
                        used = ui.min_rect().size();
                    });
                });
            });
            first_size.get_or_insert(used);
            if rect_shapes(&output)
                .iter()
                .any(|r| r.rect.size() == Vec2::splat(64.0) && r.fill == theme::SURFACE)
            {
                saw_placeholder = true;
            }
            if output
                .textures_delta
                .set
                .values()
                .flatten()
                .any(|delta| delta.image.resolution() == [8, 8])
            {
                decoded = true;
            }
            let done = decoded;
            output.drop_without_applying_deltas();
            if done {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "cached cover was not decoded within 3 s (placeholder={saw_placeholder})"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(first_size, Some(Vec2::splat(64.0)));
        assert!(
            !saw_placeholder,
            "a cache hit must render the image instead of the placeholder"
        );
        assert!(decoded);
    }

    #[test]
    fn show_cover_cached_only_never_queues_and_renders_cached_cover() {
        let good = encode_jpeg(8, 8, 9);
        let server = TestServer::start({
            let good = good.clone();
            move |_| Reply::normal(200, good.clone())
        });
        let dir = tempfile::tempdir().unwrap();
        let mut app = test_app(&dir);
        let cover = server.url("/cached-only.jpg");
        let path = app.covers.cover_path(&cover, CoverSize::Thumb);
        let ctx = egui::Context::default();
        egui_extras::install_image_loaders(&ctx);

        // Uncached: placeholder only, nothing queued, no HTTP request.
        let output = ctx.run_ui(raw_input(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                ui.vertical(|ui| {
                    show_cover_cached_only(
                        ui,
                        &mut app,
                        Some(&cover),
                        CoverSize::Thumb,
                        64.0,
                        10.0,
                    );
                });
            });
        });
        let placeholder = rect_shapes(&output)
            .iter()
            .any(|r| r.rect.size() == Vec2::splat(64.0) && r.fill == theme::SURFACE);
        output.drop_without_applying_deltas();
        assert!(placeholder);
        assert!(!path.exists());
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(
            server.request_count(),
            0,
            "cached-only rendering must never queue a fetch"
        );

        // Cached: renders the decoded image without contacting the network.
        std::fs::write(&path, &good).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut decoded = false;
        loop {
            let output = ctx.run_ui(raw_input(), |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    ui.vertical(|ui| {
                        show_cover_cached_only(
                            ui,
                            &mut app,
                            Some(&cover),
                            CoverSize::Thumb,
                            64.0,
                            10.0,
                        );
                    });
                });
            });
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
            if decoded || Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(decoded, "cached cover must render in cached-only mode");
        assert_eq!(server.request_count(), 0);
    }

    /// Renders one 64×64 `show_cover` frame; returns (allocated size, whether
    /// the themed surface placeholder was painted, whether an 8×8 cover
    /// texture was uploaded in this frame).
    fn run_cover_frame(ctx: &egui::Context, app: &mut App, cover: &str) -> (Vec2, bool, bool) {
        let mut used = Vec2::ZERO;
        let output = ctx.run_ui(raw_input(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                ui.vertical(|ui| {
                    show_cover(ui, app, Some(cover), CoverSize::Thumb, 64.0, 10.0);
                    used = ui.min_rect().size();
                });
            });
        });
        let placeholder = rect_shapes(&output)
            .iter()
            .any(|r| r.rect.size() == Vec2::splat(64.0) && r.fill == theme::SURFACE);
        let decoded = output
            .textures_delta
            .set
            .values()
            .flatten()
            .any(|delta| delta.image.resolution() == [8, 8]);
        output.drop_without_applying_deltas();
        (used, placeholder, decoded)
    }

    fn wait_for_recovered_cover(ctx: &egui::Context, app: &mut App, cover: &str) -> (bool, bool) {
        let mut saw_placeholder = false;
        let mut decoded = false;
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let (used, placeholder, frame_decoded) = run_cover_frame(ctx, app, cover);
            assert_eq!(used, Vec2::splat(64.0));
            saw_placeholder |= placeholder;
            decoded |= frame_decoded;
            if saw_placeholder && decoded {
                return (saw_placeholder, decoded);
            }
            assert!(
                Instant::now() < deadline,
                "corrupt cached cover did not recover: placeholder={saw_placeholder} decoded={decoded}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn show_cover_corrupt_cache_file_shows_placeholder_and_refetches_valid_cover() {
        let good = encode_jpeg(8, 8, 5);
        let server = TestServer::start({
            let good = good.clone();
            move |_| Reply::normal(200, good.clone())
        });
        let dir = tempfile::tempdir().unwrap();
        let mut app = test_app(&dir);
        let cover = server.url("/corrupt.jpg");
        let path = app.covers.cover_path(&cover, CoverSize::Thumb);
        std::fs::write(&path, b"not an image at all").unwrap();
        let ctx = egui::Context::default();
        egui_extras::install_image_loaders(&ctx);

        let (saw_placeholder, decoded) = wait_for_recovered_cover(&ctx, &mut app, &cover);
        assert!(saw_placeholder && decoded);
        assert_eq!(
            std::fs::read(&path).unwrap(),
            good,
            "the bad entry must be replaced by the refetched valid cover"
        );
        assert_eq!(server.request_count(), 1);
    }

    #[test]
    fn show_cover_forgets_failed_egui_decode_and_recovers() {
        let good = encode_jpeg(8, 8, 6);
        let server = TestServer::start({
            let good = good.clone();
            move |_| Reply::normal(200, good.clone())
        });
        let dir = tempfile::tempdir().unwrap();
        let mut app = test_app(&dir);
        let cover = server.url("/truncated-png.jpg");
        let path = app.covers.cover_path(&cover, CoverSize::Thumb);
        // PNG signature + complete IHDR (so header validation passes) followed
        // by a truncated IDAT payload: only the real decoder rejects it.
        let mut corrupt = encode_png(8, 8, 3);
        assert!(corrupt.len() > 40);
        corrupt.truncate(40);
        std::fs::write(&path, &corrupt).unwrap();
        let ctx = egui::Context::default();
        egui_extras::install_image_loaders(&ctx);

        let (saw_placeholder, decoded) = wait_for_recovered_cover(&ctx, &mut app, &cover);
        assert!(saw_placeholder && decoded);
        assert_eq!(
            std::fs::read(&path).unwrap(),
            good,
            "the undecodable entry must be forgotten and replaced after refetch"
        );
        assert_eq!(server.request_count(), 1);
    }

    #[test]
    fn show_cover_invalidates_oversized_cache_file() {
        let good = encode_jpeg(8, 8, 7);
        let server = TestServer::start({
            let good = good.clone();
            move |_| Reply::normal(200, good.clone())
        });
        let dir = tempfile::tempdir().unwrap();
        let mut app = test_app(&dir);
        let cover = server.url("/oversized.jpg");
        let path = app.covers.cover_path(&cover, CoverSize::Thumb);
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(MAX_COVER_BYTES + 1).unwrap();
        drop(file);
        let ctx = egui::Context::default();
        egui_extras::install_image_loaders(&ctx);

        let (saw_placeholder, decoded) = wait_for_recovered_cover(&ctx, &mut app, &cover);
        assert!(saw_placeholder && decoded);
        assert_eq!(
            std::fs::read(&path).unwrap(),
            good,
            "an oversized cached entry must be discarded and refetched"
        );
        assert_eq!(server.request_count(), 1);
    }

    #[test]
    fn show_cover_reuses_egui_image_without_rereading_disk_on_later_frames() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = test_app(&dir);
        let cover = "http://127.0.0.1:9/reuse-in-memory.jpg";
        let path = app.covers.cover_path(cover, CoverSize::Thumb);
        std::fs::write(&path, encode_jpeg(8, 8, 9)).unwrap();
        let ctx = egui::Context::default();
        egui_extras::install_image_loaders(&ctx);

        // First frame: cache hit reads + validates + includes the bytes once.
        let (used, placeholder, decoded_first) = run_cover_frame(&ctx, &mut app, cover);
        assert_eq!(used, Vec2::splat(64.0));
        assert!(!placeholder);
        let mut decoded = decoded_first;

        // Remove the disk file: later frames must be served from egui's state
        // (no re-read, no refetch, no placeholder).
        std::fs::remove_file(&path).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while !decoded {
            let (used, placeholder, frame_decoded) = run_cover_frame(&ctx, &mut app, cover);
            assert_eq!(used, Vec2::splat(64.0));
            assert!(
                !placeholder,
                "later frames must render from egui state, not the placeholder"
            );
            decoded = frame_decoded;
            assert!(
                Instant::now() < deadline,
                "cached cover was not decoded from egui state"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !path.exists(),
            "no refetch should have recreated the deleted file"
        );
        assert_eq!(app.covers.cache_size_bytes(), 0);

        // If egui loses the image state while the file is back on disk, the
        // read-and-validate path runs again and re-decodes the cover.
        std::fs::write(&path, encode_jpeg(8, 8, 9)).unwrap();
        let uri = cover_bytes_uri(cover, CoverSize::Thumb);
        ctx.forget_image(&uri);
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let (_, placeholder, frame_decoded) = run_cover_frame(&ctx, &mut app, cover);
            assert!(
                !placeholder,
                "re-read path should decode the cached file without placeholder"
            );
            if frame_decoded {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "cover was not re-decoded after egui forgot it"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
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

    fn wide_input() -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(900.0, 400.0))),
            ..Default::default()
        }
    }

    #[test]
    fn quality_badge_renders_max_and_hifi_pills_and_skips_missing() {
        let ctx = egui::Context::default();
        let output = ctx.run_ui(raw_input(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                ui.horizontal(|ui| {
                    quality_badge(ui, Some("MAX"));
                    quality_badge(ui, Some("HI-FI"));
                    quality_badge(ui, None);
                    quality_badge(ui, Some("   "));
                });
            });
        });
        let texts = rendered_texts(&output);
        assert_eq!(
            texts.iter().filter(|text| text.as_str() == "MAX").count(),
            1,
            "{texts:?}"
        );
        assert_eq!(
            texts.iter().filter(|text| text.as_str() == "HI-FI").count(),
            1,
            "{texts:?}"
        );
        assert_eq!(texts.len(), 2, "blank/None badges must render nothing");
        output.drop_without_applying_deltas();
    }

    #[test]
    fn heart_button_click_invokes_callback_once() {
        let ctx = egui::Context::default();
        let mut rect = Rect::NOTHING;
        let output = ctx.run_ui(raw_input(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                rect = heart_button(ui, false, || {}).rect;
            });
        });
        output.drop_without_applying_deltas();
        assert!(rect.is_positive());

        // Frame 2: press on the heart. Frame 3: release -> click callback.
        let pos = rect.center();
        let press = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(320.0, 240.0))),
            events: vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::default(),
                },
            ],
            ..Default::default()
        };
        let output = ctx.run_ui(press, |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                heart_button(ui, false, || {});
            });
        });
        output.drop_without_applying_deltas();

        let mut calls = 0;
        let mut clicked = false;
        let release = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(320.0, 240.0))),
            events: vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::default(),
            }],
            ..Default::default()
        };
        let output = ctx.run_ui(release, |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                clicked = heart_button(ui, false, || calls += 1).clicked();
            });
        });
        output.drop_without_applying_deltas();
        assert!(clicked, "releasing over the heart must report a click");
        assert_eq!(calls, 1);
    }

    #[test]
    fn disabled_heart_button_ignores_clicks() {
        let ctx = egui::Context::default();
        let mut rect = Rect::NOTHING;
        let output = ctx.run_ui(raw_input(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                rect = heart_button_enabled(ui, false, false, || {}).rect;
            });
        });
        output.drop_without_applying_deltas();
        assert!(rect.is_positive());

        let pos = rect.center();
        let press = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(320.0, 240.0))),
            events: vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::default(),
                },
            ],
            ..Default::default()
        };
        let output = ctx.run_ui(press, |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                heart_button_enabled(ui, false, false, || {});
            });
        });
        output.drop_without_applying_deltas();

        let mut calls = 0;
        let mut clicked = true;
        let release = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(320.0, 240.0))),
            events: vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::default(),
            }],
            ..Default::default()
        };
        let output = ctx.run_ui(release, |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                clicked = heart_button_enabled(ui, false, false, || calls += 1).clicked();
            });
        });
        output.drop_without_applying_deltas();
        assert!(!clicked, "a disabled heart must not report a click");
        assert_eq!(calls, 0, "a disabled heart must not invoke its callback");
    }

    #[test]
    fn show_track_row_renders_metadata_badge_and_hooks() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = test_app(&dir);
        app.library.favorite_track_ids.insert(7);
        let track = crate::api::Track {
            id: 7,
            title: "Lanterns".to_owned(),
            duration: 238,
            artists: vec![crate::api::ArtistRef {
                id: None,
                name: "Band".to_owned(),
            }],
            album: Some(crate::api::Album {
                id: 9,
                title: "Record".to_owned(),
                ..Default::default()
            }),
            media_metadata: Some(crate::api::MediaMetadata {
                tags: vec!["HIRES_LOSSLESS".to_owned()],
            }),
            ..Default::default()
        };
        let ctx = egui::Context::default();
        let mut play_requested = true;
        let output = ctx.run_ui(wide_input(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                play_requested = show_track_row(
                    ui,
                    &mut app,
                    &track,
                    Some(3),
                    TrackRowActions {
                        play_on_double_click: false,
                        duplicate_ordinal: 0,
                    },
                );
            });
        });
        let texts = rendered_texts(&output);
        for expected in ["3", "Lanterns", "Band · Record", "3:58", "MAX", "⋯"] {
            assert!(
                texts.iter().any(|text| text == expected),
                "missing {expected:?} in {texts:?}"
            );
        }
        assert!(
            !play_requested,
            "a static frame must not report play activation"
        );
        output.drop_without_applying_deltas();
    }

    #[test]
    fn media_rows_render_album_artist_and_playlist_fields() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = test_app(&dir);
        let album = crate::api::Album {
            id: 1,
            title: "Discovery".to_owned(),
            artist: Some(crate::api::ArtistRef {
                id: None,
                name: "Daft Punk".to_owned(),
            }),
            media_metadata: Some(crate::api::MediaMetadata {
                tags: vec!["LOSSLESS".to_owned()],
            }),
            ..Default::default()
        };
        let artist = crate::api::Artist {
            id: 2,
            name: "Justice".to_owned(),
            ..Default::default()
        };
        let playlist = crate::api::Playlist {
            uuid: "p-1".to_owned(),
            title: "Roadtrip".to_owned(),
            number_of_tracks: Some(12),
            ..Default::default()
        };
        let ctx = egui::Context::default();
        let mut activations = (true, true, true);
        let output = ctx.run_ui(wide_input(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                activations.0 = show_album_row(ui, &mut app, &album);
                activations.1 = show_artist_row(ui, &mut app, &artist);
                activations.2 = show_playlist_row(ui, &mut app, &playlist);
            });
        });
        let texts = rendered_texts(&output);
        for expected in [
            "Discovery",
            "Daft Punk",
            "HI-FI",
            "Justice",
            "Roadtrip",
            "12 tracks",
        ] {
            assert!(
                texts.iter().any(|text| text == expected),
                "missing {expected:?} in {texts:?}"
            );
        }
        assert_eq!(activations, (false, false, false));
        output.drop_without_applying_deltas();
    }

    fn text_center(output: &egui::FullOutput, needle: &str) -> Option<Pos2> {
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

    fn menu_test_track() -> Track {
        Track {
            id: 7,
            title: "Lanterns".to_owned(),
            duration: 238,
            artists: vec![crate::api::ArtistRef {
                id: None,
                name: "Band".to_owned(),
            }],
            album: Some(Album {
                id: 9,
                title: "Record".to_owned(),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn plain_input() -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(900.0, 400.0))),
            ..Default::default()
        }
    }

    fn pointer_input(
        pos: Pos2,
        button: egui::PointerButton,
        pressed: bool,
        move_first: bool,
    ) -> egui::RawInput {
        let mut events = Vec::new();
        if move_first {
            events.push(egui::Event::PointerMoved(pos));
        }
        events.push(egui::Event::PointerButton {
            pos,
            button,
            pressed,
            modifiers: egui::Modifiers::default(),
        });
        egui::RawInput {
            events,
            ..plain_input()
        }
    }

    fn run_row_frame(
        ctx: &egui::Context,
        input: egui::RawInput,
        app: &mut App,
        draw: impl Fn(&mut egui::Ui, &mut App),
    ) -> egui::FullOutput {
        ctx.run_ui(input, |ui| {
            egui::CentralPanel::default().show(ui, |ui| draw(ui, app));
        })
    }

    #[test]
    fn track_row_overflow_and_right_click_open_shared_menu_and_act() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = test_app(&dir);
        let track = menu_test_track();
        let ctx = egui::Context::default();
        let draw = |ui: &mut egui::Ui, app: &mut App| {
            show_track_row(
                ui,
                app,
                &track,
                Some(1),
                TrackRowActions {
                    play_on_double_click: false,
                    duplicate_ordinal: 0,
                },
            );
        };

        // Static frame: the `⋯` trigger is present.
        let output = run_row_frame(&ctx, plain_input(), &mut app, draw);
        let more_pos = text_center(&output, "⋯").expect("overflow trigger rendered");
        output.drop_without_applying_deltas();

        // Press + release on `⋯` opens the popup (first frame is egui's
        // sizing pass; the next frame paints the shared menu items).
        let output = run_row_frame(
            &ctx,
            pointer_input(more_pos, egui::PointerButton::Primary, true, true),
            &mut app,
            draw,
        );
        output.drop_without_applying_deltas();
        let output = run_row_frame(
            &ctx,
            pointer_input(more_pos, egui::PointerButton::Primary, false, false),
            &mut app,
            draw,
        );
        output.drop_without_applying_deltas();
        let output = run_row_frame(&ctx, plain_input(), &mut app, draw);
        let texts = rendered_texts(&output);
        for expected in [
            "Play",
            "Play next",
            "Add to queue",
            "Add to playlist…",
            "Copy Tidal link",
        ] {
            assert!(
                texts.iter().any(|text| text == expected),
                "overflow menu missing {expected:?}: {texts:?}"
            );
        }

        // Clicking a menu item performs the action and closes the popup.
        let item_pos = text_center(&output, "Add to playlist…").expect("menu item position");
        output.drop_without_applying_deltas();
        let output = run_row_frame(
            &ctx,
            pointer_input(item_pos, egui::PointerButton::Primary, true, true),
            &mut app,
            draw,
        );
        output.drop_without_applying_deltas();
        let output = run_row_frame(
            &ctx,
            pointer_input(item_pos, egui::PointerButton::Primary, false, false),
            &mut app,
            draw,
        );
        output.drop_without_applying_deltas();
        assert_eq!(app.pending_add_to_playlist, Some(7));
        let output = run_row_frame(&ctx, plain_input(), &mut app, draw);
        assert!(
            !rendered_texts(&output)
                .iter()
                .any(|text| text == "Add to playlist…"),
            "the menu must close after clicking an item"
        );
        output.drop_without_applying_deltas();

        // Right-clicking the row opens the same shared menu.
        let ctx2 = egui::Context::default();
        let mut app2 = test_app(&dir);
        let output = run_row_frame(&ctx2, plain_input(), &mut app2, draw);
        let row_pos = text_center(&output, "Lanterns").expect("row title rendered");
        output.drop_without_applying_deltas();
        let output = run_row_frame(
            &ctx2,
            pointer_input(row_pos, egui::PointerButton::Secondary, true, true),
            &mut app2,
            draw,
        );
        output.drop_without_applying_deltas();
        let output = run_row_frame(
            &ctx2,
            pointer_input(row_pos, egui::PointerButton::Secondary, false, false),
            &mut app2,
            draw,
        );
        output.drop_without_applying_deltas();
        let output = run_row_frame(&ctx2, plain_input(), &mut app2, draw);
        let texts = rendered_texts(&output);
        assert!(
            texts.iter().any(|text| text == "Play next")
                && texts.iter().any(|text| text == "Copy Tidal link"),
            "right-click must open the shared track menu: {texts:?}"
        );
        output.drop_without_applying_deltas();
    }

    #[test]
    fn album_and_playlist_rows_expose_overflow_shared_menus() {
        let dir = tempfile::tempdir().unwrap();
        let album = Album {
            id: 9,
            title: "Discovery".to_owned(),
            artist: Some(crate::api::ArtistRef {
                id: None,
                name: "Daft Punk".to_owned(),
            }),
            ..Default::default()
        };
        let playlist = Playlist {
            uuid: "p-1".to_owned(),
            title: "Roadtrip".to_owned(),
            playlist_type: Some("TIDAL".to_owned()),
            number_of_tracks: Some(4),
            ..Default::default()
        };

        // Album row `⋯` opens the shared album menu.
        let mut app = test_app(&dir);
        let ctx = egui::Context::default();
        let album_draw = |ui: &mut egui::Ui, app: &mut App| {
            show_album_row(ui, app, &album);
        };
        let output = run_row_frame(&ctx, plain_input(), &mut app, album_draw);
        let pos = text_center(&output, "⋯").expect("album overflow trigger");
        output.drop_without_applying_deltas();
        let output = run_row_frame(
            &ctx,
            pointer_input(pos, egui::PointerButton::Primary, true, true),
            &mut app,
            album_draw,
        );
        output.drop_without_applying_deltas();
        let output = run_row_frame(
            &ctx,
            pointer_input(pos, egui::PointerButton::Primary, false, false),
            &mut app,
            album_draw,
        );
        output.drop_without_applying_deltas();
        let output = run_row_frame(&ctx, plain_input(), &mut app, album_draw);
        let texts = rendered_texts(&output);
        for expected in ["Play", "Add to queue", "Copy Tidal link"] {
            assert!(
                texts.iter().any(|text| text == expected),
                "album overflow menu missing {expected:?}: {texts:?}"
            );
        }
        output.drop_without_applying_deltas();

        // Playlist row `⋯` opens the shared playlist menu.
        let ctx2 = egui::Context::default();
        let mut app2 = test_app(&dir);
        let playlist_draw = |ui: &mut egui::Ui, app: &mut App| {
            show_playlist_row(ui, app, &playlist);
        };
        let output = run_row_frame(&ctx2, plain_input(), &mut app2, playlist_draw);
        let pos = text_center(&output, "⋯").expect("playlist overflow trigger");
        output.drop_without_applying_deltas();
        let output = run_row_frame(
            &ctx2,
            pointer_input(pos, egui::PointerButton::Primary, true, true),
            &mut app2,
            playlist_draw,
        );
        output.drop_without_applying_deltas();
        let output = run_row_frame(
            &ctx2,
            pointer_input(pos, egui::PointerButton::Primary, false, false),
            &mut app2,
            playlist_draw,
        );
        output.drop_without_applying_deltas();
        let output = run_row_frame(&ctx2, plain_input(), &mut app2, playlist_draw);
        let texts = rendered_texts(&output);
        for expected in ["Open", "Save", "Copy Tidal link"] {
            assert!(
                texts.iter().any(|text| text == expected),
                "playlist overflow menu missing {expected:?}: {texts:?}"
            );
        }
        output.drop_without_applying_deltas();
    }

    /// Clicks the first visible `⋯` trigger of a rendered row list and returns
    /// the first frame in which the popup paints its items.
    fn open_first_overflow(
        ctx: &egui::Context,
        app: &mut App,
        draw: impl Fn(&mut egui::Ui, &mut App),
    ) -> egui::FullOutput {
        let output = run_row_frame(ctx, plain_input(), app, &draw);
        let pos = text_center(&output, "⋯").expect("overflow trigger rendered");
        output.drop_without_applying_deltas();
        let output = run_row_frame(
            ctx,
            pointer_input(pos, egui::PointerButton::Primary, true, true),
            app,
            &draw,
        );
        output.drop_without_applying_deltas();
        let output = run_row_frame(
            ctx,
            pointer_input(pos, egui::PointerButton::Primary, false, false),
            app,
            &draw,
        );
        output.drop_without_applying_deltas();
        run_row_frame(ctx, plain_input(), app, &draw)
    }

    #[test]
    fn row_menus_stay_bound_to_their_entity_when_rows_shift() {
        // Track rows: removing the row whose menu is open must not rebind the
        // popup to the entity that inherits its slot.
        let dir = tempfile::tempdir().unwrap();
        let track_a = menu_test_track();
        let mut track_b = menu_test_track();
        track_b.id = 8;
        track_b.title = "Second Song".to_owned();
        let tracks = std::cell::RefCell::new(vec![track_a.clone(), track_b.clone()]);
        let ctx = egui::Context::default();
        let mut app = test_app(&dir);
        let draw_tracks = |ui: &mut egui::Ui, app: &mut App| {
            for track in tracks.borrow().iter() {
                show_track_row(
                    ui,
                    app,
                    track,
                    None,
                    TrackRowActions {
                        play_on_double_click: false,
                        duplicate_ordinal: 0,
                    },
                );
            }
        };
        let output = open_first_overflow(&ctx, &mut app, draw_tracks);
        let texts = rendered_texts(&output);
        assert!(
            texts.iter().any(|text| text == "Add to playlist…"),
            "the first row's menu must open: {texts:?}"
        );
        output.drop_without_applying_deltas();

        // Remove row A: B shifts into A's former slot. The menu must not follow.
        tracks.borrow_mut().remove(0);
        let output = run_row_frame(&ctx, plain_input(), &mut app, draw_tracks);
        let texts = rendered_texts(&output);
        assert!(
            !texts.iter().any(|text| text == "Add to playlist…"),
            "a shifted row must never inherit the removed row's popup: {texts:?}"
        );
        assert!(
            has_text(&texts, "Second Song"),
            "sanity: B rendered: {texts:?}"
        );
        output.drop_without_applying_deltas();

        // Reordering keeps A's open menu bound to A: acting on it targets A's
        // id, even though A now sits in B's former position.
        let dir2 = tempfile::tempdir().unwrap();
        let tracks2 = std::cell::RefCell::new(vec![track_a.clone(), track_b.clone()]);
        let ctx2 = egui::Context::default();
        let mut app2 = test_app(&dir2);
        let draw_tracks2 = |ui: &mut egui::Ui, app: &mut App| {
            for track in tracks2.borrow().iter() {
                show_track_row(
                    ui,
                    app,
                    track,
                    None,
                    TrackRowActions {
                        play_on_double_click: false,
                        duplicate_ordinal: 0,
                    },
                );
            }
        };
        let output = open_first_overflow(&ctx2, &mut app2, draw_tracks2);
        output.drop_without_applying_deltas();
        tracks2.borrow_mut().swap(0, 1);
        let output = run_row_frame(&ctx2, plain_input(), &mut app2, draw_tracks2);
        let item_pos =
            text_center(&output, "Add to playlist…").expect("reordered A menu still open");
        output.drop_without_applying_deltas();
        let output = run_row_frame(
            &ctx2,
            pointer_input(item_pos, egui::PointerButton::Primary, true, true),
            &mut app2,
            draw_tracks2,
        );
        output.drop_without_applying_deltas();
        let output = run_row_frame(
            &ctx2,
            pointer_input(item_pos, egui::PointerButton::Primary, false, false),
            &mut app2,
            draw_tracks2,
        );
        output.drop_without_applying_deltas();
        assert_eq!(
            app2.pending_add_to_playlist,
            Some(7),
            "the reordered menu must act on the original entity A, not B"
        );

        // Album rows: same shift safety.
        let dir3 = tempfile::tempdir().unwrap();
        let album_a = Album {
            id: 9,
            title: "Discovery".to_owned(),
            ..Default::default()
        };
        let album_b = Album {
            id: 10,
            title: "Homework".to_owned(),
            ..Default::default()
        };
        let albums = std::cell::RefCell::new(vec![album_a, album_b]);
        let ctx3 = egui::Context::default();
        let mut app3 = test_app(&dir3);
        let draw_albums = |ui: &mut egui::Ui, app: &mut App| {
            for album in albums.borrow().iter() {
                show_album_row(ui, app, album);
            }
        };
        let output = open_first_overflow(&ctx3, &mut app3, draw_albums);
        let texts = rendered_texts(&output);
        assert!(
            texts.iter().any(|text| text == "Copy Tidal link"),
            "album menu must open: {texts:?}"
        );
        output.drop_without_applying_deltas();
        albums.borrow_mut().remove(0);
        let output = run_row_frame(&ctx3, plain_input(), &mut app3, draw_albums);
        let texts = rendered_texts(&output);
        assert!(
            !texts.iter().any(|text| text == "Copy Tidal link"),
            "shifted album row must not inherit the removed album's popup: {texts:?}"
        );
        assert!(has_text(&texts, "Homework"));
        output.drop_without_applying_deltas();

        // Playlist rows: same shift safety.
        let dir4 = tempfile::tempdir().unwrap();
        let playlist_a = Playlist {
            uuid: "p-a".to_owned(),
            title: "Roadtrip".to_owned(),
            playlist_type: Some("TIDAL".to_owned()),
            ..Default::default()
        };
        let playlist_b = Playlist {
            uuid: "p-b".to_owned(),
            title: "Focus".to_owned(),
            playlist_type: Some("TIDAL".to_owned()),
            ..Default::default()
        };
        let playlists = std::cell::RefCell::new(vec![playlist_a, playlist_b]);
        let ctx4 = egui::Context::default();
        let mut app4 = test_app(&dir4);
        let draw_playlists = |ui: &mut egui::Ui, app: &mut App| {
            for playlist in playlists.borrow().iter() {
                show_playlist_row(ui, app, playlist);
            }
        };
        let output = open_first_overflow(&ctx4, &mut app4, draw_playlists);
        let texts = rendered_texts(&output);
        assert!(
            texts.iter().any(|text| text == "Copy Tidal link"),
            "playlist menu must open: {texts:?}"
        );
        output.drop_without_applying_deltas();
        playlists.borrow_mut().remove(0);
        let output = run_row_frame(&ctx4, plain_input(), &mut app4, draw_playlists);
        let texts = rendered_texts(&output);
        assert!(
            !texts.iter().any(|text| text == "Copy Tidal link"),
            "shifted playlist row must not inherit the removed row's popup: {texts:?}"
        );
        assert!(has_text(&texts, "Focus"));
        output.drop_without_applying_deltas();
    }

    fn has_text(texts: &[String], needle: &str) -> bool {
        texts.iter().any(|text| text == needle)
    }

    fn key_input(key: egui::Key) -> egui::RawInput {
        egui::RawInput {
            events: vec![egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::default(),
            }],
            ..plain_input()
        }
    }

    #[test]
    fn keyboard_activation_renders_overflow_menu_without_pointer() {
        // Tab through the row's focusable widgets (row, overflow button, ...)
        // with no pointer in the viewport; whenever the focused widget is the
        // `⋯` trigger, Enter must open and paint the entity menu.
        let mut opened_at = None;
        for tab_count in 1..=6 {
            let dir = tempfile::tempdir().unwrap();
            let mut app = test_app(&dir);
            let track = menu_test_track();
            let ctx = egui::Context::default();
            let draw = |ui: &mut egui::Ui, app: &mut App| {
                show_track_row(
                    ui,
                    app,
                    &track,
                    Some(1),
                    TrackRowActions {
                        play_on_double_click: false,
                        duplicate_ordinal: 0,
                    },
                );
            };
            // Initial frame registers the focusable widgets; no pointer event
            // exists, so the pointer is outside the viewport.
            let output = run_row_frame(&ctx, plain_input(), &mut app, draw);
            output.drop_without_applying_deltas();
            for _ in 0..tab_count {
                let output = run_row_frame(&ctx, key_input(egui::Key::Tab), &mut app, draw);
                output.drop_without_applying_deltas();
            }
            let output = run_row_frame(&ctx, key_input(egui::Key::Enter), &mut app, draw);
            output.drop_without_applying_deltas();
            // Popup sizing frame + visible frame.
            let output = run_row_frame(&ctx, plain_input(), &mut app, draw);
            output.drop_without_applying_deltas();
            let output = run_row_frame(&ctx, plain_input(), &mut app, draw);
            let texts = rendered_texts(&output);
            let opened = texts.iter().any(|text| text == "Play next")
                && texts.iter().any(|text| text == "Add to playlist…");
            output.drop_without_applying_deltas();
            if opened {
                opened_at = Some(tab_count);
                break;
            }
        }
        assert!(
            opened_at.is_some(),
            "Enter on the keyboard-focused `⋯` trigger must render the menu without a pointer position"
        );
    }

    #[test]
    fn duplicate_track_rows_get_distinct_occurrence_scoped_popup_ids() {
        let first = menu_test_track(); // id 7
        let mut second = menu_test_track(); // duplicate id 7
        second.title = "Reprise".to_owned();
        let mut other = menu_test_track();
        other.id = 9;
        other.title = "Other".to_owned();
        let tracks = vec![first, second, other];

        assert_eq!(track_duplicate_ordinal(&tracks, 0), 0);
        assert_eq!(track_duplicate_ordinal(&tracks, 1), 1);
        assert_eq!(track_duplicate_ordinal(&tracks, 2), 0);

        let first_menu = row_menu_id("track", 7, track_duplicate_ordinal(&tracks, 0));
        let second_menu = row_menu_id("track", 7, track_duplicate_ordinal(&tracks, 1));
        let other_menu = row_menu_id("track", 9, track_duplicate_ordinal(&tracks, 2));
        assert_ne!(
            first_menu, second_menu,
            "duplicate track ids need distinct popup/anchor identities per occurrence"
        );
        assert_ne!(first_menu, other_menu);
        assert_ne!(second_menu, other_menu);

        // Reordering/removing unrelated rows keeps each occurrence's entity id:
        // moving another entity to the front does not change the duplicates'
        // ordinals; unique entities always stay at ordinal 0.
        let reordered = vec![tracks[2].clone(), tracks[0].clone(), tracks[1].clone()];
        assert_eq!(
            row_menu_id("track", 7, track_duplicate_ordinal(&reordered, 1)),
            row_menu_id("track", 7, 0)
        );
        assert_eq!(
            row_menu_id("track", 7, track_duplicate_ordinal(&reordered, 2)),
            row_menu_id("track", 7, 1)
        );
        assert_eq!(
            row_menu_id("track", 9, track_duplicate_ordinal(&reordered, 0)),
            other_menu
        );
        let shrunk = vec![tracks[2].clone(), tracks[1].clone()];
        assert_eq!(
            row_menu_id("track", 7, track_duplicate_ordinal(&shrunk, 1)),
            first_menu,
            "the remaining occurrence keeps a stable entity popup id"
        );
        // Unique-id rows always use ordinal 0 regardless of position, so the
        // existing remove/reorder entity-binding behavior is preserved.
        assert_eq!(track_duplicate_ordinal(&reordered, 0), 0);
        assert_eq!(
            row_menu_id("album", 7, 0),
            row_menu_id("album", 7, 0),
            "album rows share the helper with a fixed zero ordinal"
        );
        assert_ne!(row_menu_id("album", 7, 0), row_menu_id("track", 7, 0));
    }
}
