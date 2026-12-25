//! Album and artist detail views (`View::Album` / `View::Artist`).
//!
//! Every visible label comes from [`crate::i18n::strings`]; this module never
//! hardcodes user-facing copy.

use eframe::egui::{self, Align, CornerRadius, Layout, RichText, Sense, Stroke, Vec2};

use crate::api::{Album, AlbumKind, Track};
use crate::app::{AlbumDetailState, App, ArtistDetailState, ArtistTab, LibraryTab};
use crate::covers::CoverSize;
use crate::i18n::{self, Strings};
use crate::ui::controls;
use crate::ui::menus;
use crate::ui::shell::{COVER_GRID_GAP, cover_grid_layout};
use crate::ui::theme;
use crate::ui::widgets::{self, TrackRowActions};

const ALBUM_COVER_PX: f32 = 200.0;
const ARTIST_PICTURE_PX: f32 = 160.0;
const CARD_INFO_HEIGHT: f32 = 76.0;
const BIO_TRUNCATE_CHARS: usize = 320;

// ---------------------------------------------------------------------------
// Shared detail helpers
// ---------------------------------------------------------------------------

fn primary_button(ui: &mut egui::Ui, label: &str, enabled: bool) -> bool {
    crate::ui::controls::button(
        ui,
        label,
        crate::ui::controls::ButtonVariant::Primary,
        enabled,
    )
    .clicked()
}

fn secondary_button(ui: &mut egui::Ui, label: &str, enabled: bool) -> bool {
    crate::ui::controls::button(
        ui,
        label,
        crate::ui::controls::ButtonVariant::Secondary,
        enabled,
    )
    .clicked()
}

fn loading_state(ui: &mut egui::Ui, s: &'static Strings) {
    widgets::loading_state(ui, s.common_loading);
}

fn empty_message(ui: &mut egui::Ui, message: &str) {
    widgets::empty_state(ui, widgets::EmptyIcon::Music, message);
}

fn error_state(ui: &mut egui::Ui, message: &str, retry_label: &str, on_retry: impl FnOnce()) {
    widgets::error_state(ui, message, retry_label, on_retry);
}

fn inline_error(ui: &mut egui::Ui, message: &str, retry_label: &str, on_retry: impl FnOnce()) {
    widgets::error_banner(ui, message, retry_label, on_retry);
}

/// Inline Retry banner for a favorite/follow membership lookup that failed:
/// hearts stay disabled until Retry (or a Library reload) succeeds, matching
/// Library/Search behavior.
fn membership_banner(ui: &mut egui::Ui, app: &mut App, tab: LibraryTab, s: &'static Strings) {
    let index = tab.index();
    // Only an in-flight load hides the error: an uncertain favorite/follow
    // change whose reconciliation load failed keeps `loaded == true`, and the
    // detail view must still expose that error and its Retry so the user can
    // recover without navigating back to Library.
    if app.library.loading[index] {
        return;
    }
    let Some(message) = app.library.errors[index].clone() else {
        return;
    };
    inline_error(ui, &message, s.common_retry, || {
        app.retry_library_tab(tab);
    });
    ui.add_space(8.0);
}

fn release_year(album: &Album) -> Option<&str> {
    let date = album.release_date.as_deref().map(str::trim)?;
    let year = date.get(..4)?;
    year.chars().all(|c| c.is_ascii_digit()).then_some(year)
}

// ---------------------------------------------------------------------------
// Album detail
// ---------------------------------------------------------------------------

/// Paints the album detail view for `id`, loading it when the detail state
/// does not belong to that album yet.
pub fn show_album(ui: &mut egui::Ui, app: &mut App, id: u64) {
    if !app.album_detail_matches(id) {
        app.open_album(id);
    }
    let s = i18n::strings(app.lang);
    let state = app.album_detail.clone();
    let Some(album) = state.album.clone() else {
        // A failed album header is terminal for this view even while the
        // tracks request is still settling: show Retry immediately.
        if let Some(message) = state.error.clone() {
            error_state(ui, &message, s.common_retry, || app.open_album(id));
            return;
        }
        if state.loading {
            loading_state(ui, s);
            return;
        }
        error_state(ui, s.album_load_failed, s.common_retry, || {
            app.open_album(id);
        });
        return;
    };
    let cover = state.cover.clone().or_else(|| album.cover.clone());
    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            album_header(ui, app, &album, cover.as_deref(), &state, s);
            ui.add_space(14.0);
            membership_banner(ui, app, LibraryTab::Albums, s);
            membership_banner(ui, app, LibraryTab::Tracks, s);
            album_tracks_section(ui, app, id, &state, s);
        });
}

fn album_header(
    ui: &mut egui::Ui,
    app: &mut App,
    album: &Album,
    cover: Option<&str>,
    state: &AlbumDetailState,
    s: &'static Strings,
) {
    let palette = app.palette_for_cover(cover, CoverSize::Large);
    widgets::hero_frame_with_palette(palette.as_ref()).show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        let compact = ui.available_width() < 560.0;
        let cover_px = if compact { 132.0 } else { ALBUM_COVER_PX };
        let title_size = if compact { 24.0 } else { 30.0 };
        let info = |ui: &mut egui::Ui, app: &mut App| {
            egui::Frame::new()
                .fill(theme::ACCENT_SOFT)
                .corner_radius(CornerRadius::same(6))
                .inner_margin(egui::Margin::symmetric(7, 2))
                .show(ui, |ui| {
                    ui.label(
                        RichText::new(s.view_album)
                            .font(theme::semibold(10.5))
                            .color(theme::ACCENT),
                    );
                });
            ui.add_space(6.0);
            ui.add(
                egui::Label::new(
                    RichText::new(&album.title)
                        .font(theme::semibold(title_size))
                        .color(theme::TEXT),
                )
                .wrap(),
            );
            let artist = album.artist_name().trim();
            if !artist.is_empty() {
                ui.add(
                    egui::Label::new(
                        RichText::new(artist)
                            .font(theme::regular(15.0))
                            .color(theme::TEXT_SECONDARY),
                    )
                    .wrap(),
                );
            }
            ui.add_space(8.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                if let Some(year) = release_year(album) {
                    ui.label(
                        RichText::new(year)
                            .font(theme::regular(12.5))
                            .color(theme::TEXT_SECONDARY),
                    );
                    ui.label(
                        RichText::new("·")
                            .font(theme::regular(12.5))
                            .color(theme::TEXT_SECONDARY),
                    );
                }
                let count = if !state.tracks.is_empty() {
                    Some(state.tracks.len())
                } else {
                    album.number_of_tracks.map(|count| count as usize)
                };
                if let Some(count) = count {
                    ui.label(
                        RichText::new(s.library_track_count.replace("{count}", &count.to_string()))
                            .font(theme::regular(12.5))
                            .color(theme::TEXT_SECONDARY),
                    );
                }
                widgets::quality_badge(ui, album.quality_badge());
            });
            ui.add_space(14.0);
            let has_tracks = !state.tracks.is_empty();
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                ui.spacing_mut().item_spacing.y = 8.0;
                if primary_button(ui, s.play, has_tracks) {
                    let tracks = state.tracks.clone();
                    app.play_now(&tracks, 0, false);
                }
                if secondary_button(ui, s.shuffle, has_tracks) {
                    let tracks = state.tracks.clone();
                    app.play_now(&tracks, 0, true);
                }
                if secondary_button(ui, s.download, has_tracks) {
                    let tracks = state.tracks.clone();
                    app.download_tracks(&tracks, Some(album.id));
                }
                let favorite_known = app.library.loaded[LibraryTab::Albums.index()];
                let is_favorite = app.is_album_favorite(album.id);
                let toggled = std::cell::Cell::new(false);
                let _ = widgets::heart_button_enabled(ui, is_favorite, favorite_known, || {
                    toggled.set(true)
                });
                if toggled.get() {
                    app.set_album_favorite(album.id, !is_favorite);
                }
                menus::album_overflow_button(ui, app, album);
            });
        };
        if compact {
            widgets::show_cover(
                ui,
                app,
                cover,
                CoverSize::Large,
                cover_px,
                f32::from(theme::RADIUS_LG),
            );
            ui.add_space(12.0);
            ui.vertical(|ui| {
                ui.set_max_width(ui.available_width());
                info(ui, app);
            });
        } else {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 20.0;
                widgets::show_cover(
                    ui,
                    app,
                    cover,
                    CoverSize::Large,
                    cover_px,
                    f32::from(theme::RADIUS_LG),
                );
                ui.vertical(|ui| {
                    ui.set_max_width(ui.available_width());
                    info(ui, app);
                });
            });
        }
    });
}

fn album_tracks_section(
    ui: &mut egui::Ui,
    app: &mut App,
    album_id: u64,
    state: &AlbumDetailState,
    s: &'static Strings,
) {
    if let Some(message) = state.tracks_error.clone() {
        if state.tracks.is_empty() {
            error_state(ui, &message, s.common_retry, || {
                app.retry_album_tracks(album_id);
            });
            return;
        }
        inline_error(ui, &message, s.common_retry, || {
            app.retry_album_tracks(album_id);
        });
        ui.add_space(8.0);
    }
    if state.tracks.is_empty() {
        if state.loading {
            loading_state(ui, s);
        } else if state.tracks_error.is_none() {
            empty_message(ui, s.album_empty_tracks);
        }
        return;
    }
    let tracks: Vec<Track> = state.tracks.clone();
    for (index, track) in tracks.iter().enumerate() {
        let number = track.track_number.unwrap_or(index as u32 + 1);
        let activated = widgets::show_track_row(
            ui,
            app,
            track,
            Some(number),
            TrackRowActions {
                play_on_double_click: false,
                duplicate_ordinal: widgets::track_duplicate_ordinal(&tracks, index),
            },
        );
        if activated {
            app.play_now(&tracks, index, false);
        }
    }
}

// ---------------------------------------------------------------------------
// Artist detail
// ---------------------------------------------------------------------------

/// Paints the artist detail view for `id`, loading it when the detail state
/// does not belong to that artist yet.
pub fn show_artist(ui: &mut egui::Ui, app: &mut App, id: u64, name: &str) {
    if !app.artist_detail_matches(id) {
        app.open_artist(id, name.to_owned());
    }
    let s = i18n::strings(app.lang);
    let state = app.artist_detail.clone();
    let display_name = if state.name.trim().is_empty() {
        name.to_owned()
    } else {
        state.name.clone()
    };
    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            artist_header(ui, app, id, &display_name, &state, s);
            ui.add_space(12.0);
            if let Some(message) = state.error.clone() {
                inline_error(ui, &message, s.common_retry, || app.retry_artist());
                ui.add_space(8.0);
            }
            membership_banner(ui, app, LibraryTab::Artists, s);
            membership_banner(ui, app, LibraryTab::Tracks, s);
            artist_tabs(ui, app, s);
            ui.add_space(12.0);
            match app.artist_detail.tab {
                ArtistTab::Popular => artist_popular_tab(ui, app, &state, s),
                ArtistTab::Albums => {
                    artist_album_grid(ui, app, state.albums_for_kind(AlbumKind::Albums), &state, s)
                }
                ArtistTab::Eps => {
                    artist_album_grid(ui, app, state.albums_for_kind(AlbumKind::Eps), &state, s)
                }
                ArtistTab::Singles => artist_album_grid(
                    ui,
                    app,
                    state.albums_for_kind(AlbumKind::Singles),
                    &state,
                    s,
                ),
            }
        });
}

fn artist_header(
    ui: &mut egui::Ui,
    app: &mut App,
    artist_id: u64,
    name: &str,
    state: &ArtistDetailState,
    s: &'static Strings,
) {
    let palette = app.palette_for_cover(state.picture.as_deref(), CoverSize::Large);
    widgets::hero_frame_with_palette(palette.as_ref()).show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        let compact = ui.available_width() < 560.0;
        let picture_px = if compact { 112.0 } else { ARTIST_PICTURE_PX };
        let title_size = if compact { 24.0 } else { 30.0 };
        let info = |ui: &mut egui::Ui, app: &mut App| {
            ui.add(
                egui::Label::new(
                    RichText::new(name)
                        .font(theme::semibold(title_size))
                        .color(theme::TEXT),
                )
                .wrap(),
            );
            ui.add_space(10.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                ui.spacing_mut().item_spacing.y = 8.0;
                let known = app.library.loaded[LibraryTab::Artists.index()];
                let following = app.is_artist_followed(artist_id);
                let label = if following { s.following } else { s.follow };
                let variant = if following {
                    crate::ui::controls::ButtonVariant::Secondary
                } else {
                    crate::ui::controls::ButtonVariant::Primary
                };
                if crate::ui::controls::button(ui, label, variant, known).clicked() {
                    app.set_artist_follow(artist_id, !following);
                }
                if secondary_button(ui, s.artist_radio, true) {
                    app.start_radio_artist(artist_id);
                }
            });
            if let Some(bio) = state
                .bio
                .as_deref()
                .map(str::trim)
                .filter(|bio| !bio.is_empty())
            {
                ui.add_space(12.0);
                artist_bio(ui, artist_id, bio, s);
            }
        };
        if compact {
            widgets::show_cover(
                ui,
                app,
                state.picture.as_deref(),
                CoverSize::Large,
                picture_px,
                picture_px / 2.0,
            );
            ui.add_space(12.0);
            ui.vertical(|ui| {
                ui.set_max_width(ui.available_width());
                info(ui, app);
            });
        } else {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 20.0;
                widgets::show_cover(
                    ui,
                    app,
                    state.picture.as_deref(),
                    CoverSize::Large,
                    picture_px,
                    picture_px / 2.0,
                );
                ui.vertical(|ui| {
                    ui.set_max_width(ui.available_width());
                    info(ui, app);
                });
            });
        }
    });
}

/// Truncates a biography at a word boundary (not in the middle of a word) and
/// appends an ellipsis. Text within the limit is returned unchanged.
fn truncate_bio_text(bio: &str, max_chars: usize) -> String {
    if bio.chars().count() <= max_chars {
        return bio.to_owned();
    }
    let prefix: String = bio.chars().take(max_chars).collect();
    let boundary = prefix
        .rfind(|ch: char| ch.is_whitespace())
        .unwrap_or(prefix.len());
    let mut cut = prefix[..boundary]
        .trim_end_matches(|ch: char| ch.is_whitespace() || matches!(ch, ',' | ';' | ':' | '-'))
        .to_owned();
    if cut.is_empty() {
        cut = prefix.trim_end().to_owned();
    }
    cut.push('…');
    cut
}

fn artist_bio(ui: &mut egui::Ui, artist_id: u64, bio: &str, s: &'static Strings) {
    let key = egui::Id::unique(("artist_bio_expanded", artist_id));
    let mut expanded = ui
        .ctx()
        .data(|data| data.get_temp::<bool>(key).unwrap_or(false));
    let truncatable = bio.chars().count() > BIO_TRUNCATE_CHARS;
    let shown = if truncatable && !expanded {
        truncate_bio_text(bio, BIO_TRUNCATE_CHARS)
    } else {
        bio.to_owned()
    };
    ui.add(
        egui::Label::new(
            RichText::new(shown)
                .font(theme::regular(13.0))
                .color(theme::TEXT_SECONDARY),
        )
        .wrap(),
    );
    if truncatable {
        let label = if expanded { s.show_less } else { s.show_more };
        if crate::ui::controls::link(ui, label).clicked() {
            expanded = !expanded;
            ui.ctx().data_mut(|data| data.insert_temp(key, expanded));
        }
    }
}

fn artist_tabs(ui: &mut egui::Ui, app: &mut App, s: &'static Strings) {
    let current = app.artist_detail.tab;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        for tab in ArtistTab::ALL {
            let label = match tab {
                ArtistTab::Popular => s.artist_popular,
                ArtistTab::Albums => s.artist_albums,
                ArtistTab::Eps => s.artist_eps,
                ArtistTab::Singles => s.artist_singles,
            };
            if crate::ui::controls::tab_button(ui, label, tab == current).clicked()
                && tab != current
            {
                app.artist_detail.tab = tab;
            }
        }
    });
}

fn section_placeholder(
    ui: &mut egui::Ui,
    state: &ArtistDetailState,
    empty_message_key: &str,
    s: &'static Strings,
) {
    if state.loading {
        loading_state(ui, s);
    } else if state.error.is_none() {
        empty_message(ui, empty_message_key);
    }
    // When an error banner is shown above and the section is empty there is
    // nothing else to render here; Retry lives in that banner.
}

fn artist_popular_tab(
    ui: &mut egui::Ui,
    app: &mut App,
    state: &ArtistDetailState,
    s: &'static Strings,
) {
    if state.top_tracks.is_empty() {
        section_placeholder(ui, state, s.detail_empty_tracks, s);
        return;
    }
    let tracks: Vec<Track> = state.top_tracks.clone();
    for (index, track) in tracks.iter().enumerate() {
        let activated = widgets::show_track_row(
            ui,
            app,
            track,
            Some(index as u32 + 1),
            TrackRowActions {
                play_on_double_click: false,
                duplicate_ordinal: widgets::track_duplicate_ordinal(&tracks, index),
            },
        );
        if activated {
            app.play_now(&tracks, index, false);
        }
    }
}

fn artist_album_grid(
    ui: &mut egui::Ui,
    app: &mut App,
    albums: &[Album],
    state: &ArtistDetailState,
    s: &'static Strings,
) {
    if albums.is_empty() {
        section_placeholder(ui, state, s.detail_empty_albums, s);
        return;
    }
    let (columns, tile) = cover_grid_layout(ui.available_width());
    for row in albums.chunks(columns.max(1)) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = COVER_GRID_GAP;
            for album in row {
                album_card(ui, app, album, tile);
            }
        });
        ui.add_space(12.0);
    }
}

fn album_card(ui: &mut egui::Ui, app: &mut App, album: &Album, tile: f32) {
    let size = Vec2::new(tile, tile + CARD_INFO_HEIGHT);
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    let response = ui.interact(
        rect,
        egui::Id::unique(("album_card", album.id)),
        Sense::click(),
    );
    let hovered = response.hovered();
    let focused = response.has_focus();
    let pressed = response.is_pointer_button_down_on();
    let radius = CornerRadius::same(theme::RADIUS_XL);
    let fill = if pressed {
        theme::ACTIVE_FILL
    } else if hovered || focused {
        theme::SURFACE_ELEVATED
    } else {
        theme::SURFACE
    };
    let border = if focused {
        Stroke::new(1.5, theme::ACCENT)
    } else if hovered {
        Stroke::new(1.0, theme::accent_outline())
    } else {
        Stroke::new(1.0, theme::BORDER)
    };
    ui.painter().rect_filled(rect, radius, fill);
    ui.painter()
        .rect_stroke(rect, radius, border, egui::StrokeKind::Inside);
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(rect)
            .layout(Layout::top_down(Align::Min))
            .id_salt(("album_card_content", album.id)),
    );
    child.spacing_mut().item_spacing.y = 4.0;
    widgets::show_cover(
        &mut child,
        app,
        album.cover.as_deref(),
        CoverSize::Thumb,
        tile,
        f32::from(theme::RADIUS_LG),
    );
    child.add(
        egui::Label::new(
            RichText::new(&album.title)
                .font(theme::semibold(14.0))
                .color(theme::TEXT),
        )
        .truncate(),
    );
    let mut parts: Vec<String> = Vec::new();
    let artist = album.artist_name().trim();
    if !artist.is_empty() {
        parts.push(artist.to_owned());
    }
    if let Some(year) = release_year(album) {
        parts.push(year.to_owned());
    }
    if parts.is_empty() {
        child.add_space(15.0);
    } else {
        child.add(
            egui::Label::new(
                RichText::new(parts.join(" · "))
                    .font(theme::regular(12.0))
                    .color(theme::TEXT_SECONDARY),
            )
            .truncate(),
        );
    }
    widgets::quality_badge(&mut child, album.quality_badge());
    controls::pointer_on_hover(ui, &response);
    let keyboard_activate = response.has_focus()
        && ui.input(|input| {
            input.key_pressed(egui::Key::Enter) || input.key_pressed(egui::Key::Space)
        });
    if response.clicked() || keyboard_activate {
        app.open_album(album.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::{self, Pos2, Rect, Shape};

    use crate::api::worker::WorkerCmd;
    use crate::api::{
        ApiEvent, ApiPayload, ApiRequest, ArtistProfile, FavoriteAlbums, FavoriteArtists,
        FavoriteTracks, MediaMetadata, Track,
    };
    use crate::app::LoginUiState;
    use crate::config::{APP_DIR, Config, ConfigWriter, Paths};
    use crate::i18n::Language;

    fn signed_in_config() -> Config {
        Config {
            access_token: Some("access".to_owned()),
            refresh_token: Some("refresh".to_owned()),
            expires_at: Some("2030-01-01T00:00:00Z".to_owned()),
            user_id: Some(1),
            ..Config::default()
        }
    }

    struct DetailEnv {
        app: App,
        cmds: tokio::sync::mpsc::UnboundedReceiver<WorkerCmd>,
    }

    fn test_app(dir: &tempfile::TempDir) -> DetailEnv {
        let paths = Paths::at(
            dir.path().join("roaming").join(APP_DIR),
            dir.path().join("local").join(APP_DIR),
        );
        let (cmds_tx, cmds) = tokio::sync::mpsc::unbounded_channel();
        let (_events_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let writer = ConfigWriter::spawn(paths.clone());
        let app = App::new_for_tests(
            paths,
            signed_in_config(),
            Language::En,
            crate::api::ApiHandle { cmds: cmds_tx },
            api_rx,
            writer,
            LoginUiState::Idle,
        );
        DetailEnv { app, cmds }
    }

    fn drain_requests(
        cmds: &mut tokio::sync::mpsc::UnboundedReceiver<WorkerCmd>,
    ) -> Vec<(u64, ApiRequest)> {
        let mut out = Vec::new();
        while let Ok(WorkerCmd::Request { id, req }) = cmds.try_recv() {
            out.push((id, req));
        }
        out
    }

    fn respond(app: &mut App, id: u64, result: Result<ApiPayload, crate::api::ApiError>) {
        app.handle_api_event(ApiEvent::Response {
            id,
            session_generation: 1,
            result,
        });
    }

    fn find_request(requests: &[(u64, ApiRequest)], pred: impl Fn(&ApiRequest) -> bool) -> u64 {
        requests
            .iter()
            .find(|(_, req)| pred(req))
            .map(|(id, _)| *id)
            .expect("expected request was not dispatched")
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

    fn has(texts: &[String], needle: &str) -> bool {
        texts.iter().any(|text| text.contains(needle))
    }

    fn screen_input() -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(1100.0, 800.0))),
            ..Default::default()
        }
    }

    fn render_with_input(
        ctx: &egui::Context,
        app: &mut App,
        input: egui::RawInput,
    ) -> egui::FullOutput {
        ctx.run_ui(input, |ui| {
            egui::CentralPanel::default().show(ui, |ui| match app.view.clone() {
                crate::app::View::Album(id) => show_album(ui, app, id),
                crate::app::View::Artist { id, name } => show_artist(ui, app, id, &name),
                _ => {}
            });
        })
    }

    fn render_with(ctx: &egui::Context, app: &mut App) -> egui::FullOutput {
        render_with_input(ctx, app, screen_input())
    }

    fn render(app: &mut App) -> Vec<String> {
        let ctx = egui::Context::default();
        let output = render_with(&ctx, app);
        let texts = rendered_texts(&output);
        output.drop_without_applying_deltas();
        texts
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

    /// Presses and releases the primary pointer on the first text matching
    /// `label` in the current frame.
    fn click_label(ctx: &egui::Context, app: &mut App, label: &str) {
        let output = render_with(ctx, app);
        let pos =
            text_center(&output, label).unwrap_or_else(|| panic!("label {label:?} not rendered"));
        output.drop_without_applying_deltas();
        let press = egui::RawInput {
            events: vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::default(),
                },
            ],
            ..screen_input()
        };
        let output = render_with_input(ctx, app, press);
        output.drop_without_applying_deltas();
        let release = egui::RawInput {
            events: vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::default(),
            }],
            ..screen_input()
        };
        let output = render_with_input(ctx, app, release);
        output.drop_without_applying_deltas();
    }

    fn track(id: u64, title: &str, duration: u32, number: u32, tag: &str) -> Track {
        Track {
            id,
            title: title.to_owned(),
            duration,
            track_number: Some(number),
            artists: vec![crate::api::ArtistRef {
                id: None,
                name: "Daft Punk".to_owned(),
            }],
            album: Some(Album {
                id: 42,
                title: "Discovery".to_owned(),
                ..Album::default()
            }),
            media_metadata: Some(MediaMetadata {
                tags: vec![tag.to_owned()],
            }),
            ..Track::default()
        }
    }

    fn discovery_album() -> Album {
        Album {
            id: 42,
            title: "Discovery".to_owned(),
            number_of_tracks: Some(2),
            release_date: Some("2001-03-12".to_owned()),
            artist: Some(crate::api::ArtistRef {
                id: None,
                name: "Daft Punk".to_owned(),
            }),
            media_metadata: Some(MediaMetadata {
                tags: vec!["LOSSLESS".to_owned()],
            }),
            ..Album::default()
        }
    }

    #[test]
    fn album_view_renders_header_tracks_and_loading_error_empty_states() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_app(&dir);
        env.app.open_album(42);
        assert_eq!(env.app.view, crate::app::View::Album(42));
        let texts = render(&mut env.app);
        assert!(has(&texts, "Loading…"), "{texts:?}");

        let requests = drain_requests(&mut env.cmds);
        assert!(find_request(&requests, |r| matches!(r, ApiRequest::FavoriteAlbums)) > 0);
        assert!(find_request(&requests, |r| matches!(r, ApiRequest::FavoriteTracks)) > 0);
        let album_req = find_request(&requests, |r| matches!(r, ApiRequest::Album { id: 42 }));
        let tracks_req = find_request(&requests, |r| {
            matches!(r, ApiRequest::AlbumTracks { id: 42 })
        });
        let fav_albums_req = find_request(&requests, |r| matches!(r, ApiRequest::FavoriteAlbums));
        let fav_tracks_req = find_request(&requests, |r| matches!(r, ApiRequest::FavoriteTracks));

        // Album header arrives first: header shows while tracks still load.
        respond(
            &mut env.app,
            album_req,
            Ok(ApiPayload::AlbumDetail {
                album: discovery_album(),
                cover: None,
            }),
        );
        assert!(env.app.album_detail.loading, "tracks are still loading");
        let texts = render(&mut env.app);
        assert!(has(&texts, "Discovery") && has(&texts, "Daft Punk"));
        assert!(env.app.album_detail.tracks.is_empty());

        respond(
            &mut env.app,
            tracks_req,
            Ok(ApiPayload::Tracks(vec![
                track(1, "One More Time", 320, 1, "HIRES_LOSSLESS"),
                track(2, "Aerodynamic", 185, 2, "LOSSLESS"),
            ])),
        );
        respond(
            &mut env.app,
            fav_albums_req,
            Ok(ApiPayload::FavoriteAlbums(FavoriteAlbums::default())),
        );
        respond(
            &mut env.app,
            fav_tracks_req,
            Ok(ApiPayload::FavoriteTracks(FavoriteTracks::default())),
        );
        assert!(!env.app.album_detail.loading);
        let texts = render(&mut env.app);
        for expected in [
            "Discovery",
            "Daft Punk",
            "2001",
            "2 tracks",
            "HI-FI",
            "Play",
            "Shuffle",
            "One More Time",
            "Aerodynamic",
            "5:20",
            "3:05",
            "MAX",
            "⋯",
        ] {
            assert!(has(&texts, expected), "missing {expected:?} in {texts:?}");
        }

        // Album detail error state with Retry.
        let dir2 = tempfile::tempdir().unwrap();
        let mut env2 = test_app(&dir2);
        env2.app.open_album(7);
        let requests = drain_requests(&mut env2.cmds);
        let album_req = find_request(&requests, |r| matches!(r, ApiRequest::Album { id: 7 }));
        respond(
            &mut env2.app,
            album_req,
            Err(crate::api::ApiError::Api {
                status: 500,
                message: "boom".to_owned(),
            }),
        );
        let texts = render(&mut env2.app);
        assert!(has(&texts, "Could not load the album."), "{texts:?}");
        assert!(has(&texts, "Retry"), "{texts:?}");

        // Tracks error keeps the loaded header and offers a tracks-only Retry.
        let dir3 = tempfile::tempdir().unwrap();
        let mut env3 = test_app(&dir3);
        env3.app.open_album(8);
        let requests = drain_requests(&mut env3.cmds);
        let album_req = find_request(&requests, |r| matches!(r, ApiRequest::Album { id: 8 }));
        let tracks_req = find_request(&requests, |r| {
            matches!(r, ApiRequest::AlbumTracks { id: 8 })
        });
        respond(
            &mut env3.app,
            album_req,
            Ok(ApiPayload::AlbumDetail {
                album: Album {
                    id: 8,
                    title: "Broken Tracks".to_owned(),
                    ..Album::default()
                },
                cover: None,
            }),
        );
        respond(
            &mut env3.app,
            tracks_req,
            Err(crate::api::ApiError::Api {
                status: 500,
                message: "boom".to_owned(),
            }),
        );
        let texts = render(&mut env3.app);
        assert!(has(&texts, "Broken Tracks"), "{texts:?}");
        assert!(has(&texts, "Could not load the album tracks."), "{texts:?}");
        assert!(has(&texts, "Retry"), "{texts:?}");

        // Empty album tracks state.
        let dir4 = tempfile::tempdir().unwrap();
        let mut env4 = test_app(&dir4);
        env4.app.open_album(9);
        let requests = drain_requests(&mut env4.cmds);
        let album_req = find_request(&requests, |r| matches!(r, ApiRequest::Album { id: 9 }));
        let tracks_req = find_request(&requests, |r| {
            matches!(r, ApiRequest::AlbumTracks { id: 9 })
        });
        respond(
            &mut env4.app,
            album_req,
            Ok(ApiPayload::AlbumDetail {
                album: Album {
                    id: 9,
                    title: "Empty".to_owned(),
                    number_of_tracks: Some(0),
                    ..Album::default()
                },
                cover: None,
            }),
        );
        respond(&mut env4.app, tracks_req, Ok(ApiPayload::Tracks(vec![])));
        let texts = render(&mut env4.app);
        assert!(has(&texts, "Empty"), "{texts:?}");
        assert!(has(&texts, "This album has no tracks."), "{texts:?}");
    }

    #[test]
    fn artist_view_renders_header_bio_tabs_and_album_grids() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_app(&dir);
        env.app.open_artist(77, "Daft Punk".to_owned());
        assert_eq!(
            env.app.view,
            crate::app::View::Artist {
                id: 77,
                name: "Daft Punk".to_owned()
            }
        );
        let texts = render(&mut env.app);
        assert!(has(&texts, "Loading…"), "{texts:?}");

        let requests = drain_requests(&mut env.cmds);
        let profile_req = find_request(&requests, |r| matches!(r, ApiRequest::Artist { id: 77 }));
        let top_req = find_request(&requests, |r| {
            matches!(r, ApiRequest::ArtistTopTracks { id: 77 })
        });
        let albums_req = find_request(&requests, |r| {
            matches!(
                r,
                ApiRequest::ArtistAlbums {
                    id: 77,
                    kind: crate::api::AlbumKind::Albums
                }
            )
        });
        let eps_req = find_request(&requests, |r| {
            matches!(
                r,
                ApiRequest::ArtistAlbums {
                    id: 77,
                    kind: crate::api::AlbumKind::Eps
                }
            )
        });
        let singles_req = find_request(&requests, |r| {
            matches!(
                r,
                ApiRequest::ArtistAlbums {
                    id: 77,
                    kind: crate::api::AlbumKind::Singles
                }
            )
        });
        let bio_req = find_request(&requests, |r| matches!(r, ApiRequest::ArtistBio { id: 77 }));
        let fav_artists_req = find_request(&requests, |r| matches!(r, ApiRequest::FavoriteArtists));
        let fav_tracks_req = find_request(&requests, |r| matches!(r, ApiRequest::FavoriteTracks));

        let long_bio = "Daft Punk are a French electronic music duo. ".repeat(12);
        respond(
            &mut env.app,
            profile_req,
            Ok(ApiPayload::ArtistProfile(ArtistProfile {
                id: 77,
                name: "Daft Punk".to_owned(),
                picture: Some("artist-pic".to_owned()),
            })),
        );
        respond(
            &mut env.app,
            top_req,
            Ok(ApiPayload::Tracks(vec![track(
                1,
                "One More Time",
                320,
                1,
                "LOSSLESS",
            )])),
        );
        let album = |id: u64, title: &str, kind: &str| Album {
            id,
            title: title.to_owned(),
            release_date: Some("2001-03-12".to_owned()),
            album_type: Some(kind.to_owned()),
            artist: Some(crate::api::ArtistRef {
                id: None,
                name: "Daft Punk".to_owned(),
            }),
            media_metadata: Some(MediaMetadata {
                tags: vec!["LOSSLESS".to_owned()],
            }),
            ..Album::default()
        };
        respond(
            &mut env.app,
            albums_req,
            Ok(ApiPayload::Albums(vec![album(5, "Discovery", "ALBUM")])),
        );
        respond(
            &mut env.app,
            eps_req,
            Ok(ApiPayload::Albums(vec![album(6, "EP One", "EP")])),
        );
        respond(
            &mut env.app,
            singles_req,
            Ok(ApiPayload::Albums(vec![album(7, "Single One", "SINGLE")])),
        );
        respond(&mut env.app, bio_req, Ok(ApiPayload::Bio(long_bio.clone())));
        respond(
            &mut env.app,
            fav_artists_req,
            Ok(ApiPayload::FavoriteArtists(FavoriteArtists::default())),
        );
        respond(
            &mut env.app,
            fav_tracks_req,
            Ok(ApiPayload::FavoriteTracks(FavoriteTracks::default())),
        );
        assert!(!env.app.artist_detail.loading);
        assert_eq!(env.app.artist_detail.picture.as_deref(), Some("artist-pic"));
        assert_eq!(
            env.app.artist_detail.bio.as_deref(),
            Some(long_bio.as_str())
        );

        let texts = render(&mut env.app);
        for expected in [
            "Daft Punk",
            "Follow",
            "Artist radio",
            "Popular",
            "Albums",
            "EPs",
            "Singles",
            "One More Time",
            "Show more",
        ] {
            assert!(has(&texts, expected), "missing {expected:?} in {texts:?}");
        }
        assert!(
            texts
                .iter()
                .any(|text| text.starts_with("Daft Punk are") && text.ends_with('…')),
            "long bio must be truncated with an ellipsis: {texts:?}"
        );

        // Follow state reflects the optimistic followed set.
        env.app.library.loaded[LibraryTab::Artists.index()] = true;
        env.app.set_artist_follow(77, true);
        let texts = render(&mut env.app);
        assert!(has(&texts, "Following"), "{texts:?}");
        assert!(env.app.artist_detail.following);

        // Tabs render their own album bucket and open albums on click.
        env.app.artist_detail.tab = ArtistTab::Albums;
        let texts = render(&mut env.app);
        assert!(has(&texts, "Discovery") && has(&texts, "2001"), "{texts:?}");
        assert!(!has(&texts, "EP One"));

        env.app.artist_detail.tab = ArtistTab::Eps;
        let texts = render(&mut env.app);
        assert!(has(&texts, "EP One"), "{texts:?}");
        assert!(!has(&texts, "Single One"));

        env.app.artist_detail.tab = ArtistTab::Singles;
        let texts = render(&mut env.app);
        assert!(has(&texts, "Single One"), "{texts:?}");
        assert!(!has(&texts, "EP One"));

        // Empty bucket copy.
        env.app.artist_detail.tab = ArtistTab::Albums;
        env.app.artist_detail.albums.clear();
        let texts = render(&mut env.app);
        assert!(has(&texts, "No albums available."), "{texts:?}");
    }

    #[test]
    fn artist_view_shows_error_state_with_retry() {
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_app(&dir);
        env.app.open_artist(88, "Unknown".to_owned());
        let requests = drain_requests(&mut env.cmds);
        let req_ids: Vec<u64> = requests.iter().map(|(id, _)| *id).collect();
        for id in req_ids {
            respond(
                &mut env.app,
                id,
                Err(crate::api::ApiError::Api {
                    status: 500,
                    message: "boom".to_owned(),
                }),
            );
        }
        assert!(!env.app.artist_detail.loading);
        let texts = render(&mut env.app);
        assert!(has(&texts, "Could not load the artist."), "{texts:?}");
        assert!(has(&texts, "Retry"), "{texts:?}");
    }

    #[test]
    fn detail_responses_landing_while_away_render_after_back_without_spinner() {
        // Album: both responses land while on Home; Back renders the loaded
        // album and tracks instead of a permanent spinner.
        let dir = tempfile::tempdir().unwrap();
        let mut env = test_app(&dir);
        env.app.open_album(42);
        let requests = drain_requests(&mut env.cmds);
        let album_req = find_request(&requests, |r| matches!(r, ApiRequest::Album { id: 42 }));
        let tracks_req = find_request(&requests, |r| {
            matches!(r, ApiRequest::AlbumTracks { id: 42 })
        });
        env.app.open_view(crate::app::View::Home);
        respond(
            &mut env.app,
            album_req,
            Ok(ApiPayload::AlbumDetail {
                album: discovery_album(),
                cover: None,
            }),
        );
        respond(
            &mut env.app,
            tracks_req,
            Ok(ApiPayload::Tracks(vec![track(
                1,
                "One More Time",
                320,
                1,
                "LOSSLESS",
            )])),
        );
        env.app.back();
        let texts = render(&mut env.app);
        for expected in ["Discovery", "Daft Punk", "One More Time", "Shuffle"] {
            assert!(has(&texts, expected), "missing {expected:?}: {texts:?}");
        }
        assert!(
            !has(&texts, "Loading…") && !has(&texts, "Retry"),
            "settled album must not show spinner or Retry: {texts:?}"
        );

        // Album tracks fail while away: returning shows the retryable tracks
        // error with the loaded header, not an endless spinner.
        env.app.open_album(43);
        let requests = drain_requests(&mut env.cmds);
        let album_req = find_request(&requests, |r| matches!(r, ApiRequest::Album { id: 43 }));
        let tracks_req = find_request(&requests, |r| {
            matches!(r, ApiRequest::AlbumTracks { id: 43 })
        });
        env.app.open_view(crate::app::View::Home);
        respond(
            &mut env.app,
            album_req,
            Ok(ApiPayload::AlbumDetail {
                album: Album {
                    id: 43,
                    title: "Broken Tracks".to_owned(),
                    ..Album::default()
                },
                cover: None,
            }),
        );
        respond(
            &mut env.app,
            tracks_req,
            Err(crate::api::ApiError::Api {
                status: 500,
                message: "boom".to_owned(),
            }),
        );
        env.app.back();
        let texts = render(&mut env.app);
        assert!(has(&texts, "Broken Tracks"), "{texts:?}");
        assert!(has(&texts, "Could not load the album tracks."), "{texts:?}");
        assert!(has(&texts, "Retry"), "{texts:?}");
        assert!(!has(&texts, "Loading…"), "{texts:?}");

        // Artist: all responses land while away; Back renders the header,
        // popular tracks and album buckets without a spinner.
        let dir2 = tempfile::tempdir().unwrap();
        let mut env2 = test_app(&dir2);
        env2.app.open_artist(77, "Daft Punk".to_owned());
        let requests = drain_requests(&mut env2.cmds);
        let profile_req = find_request(&requests, |r| matches!(r, ApiRequest::Artist { id: 77 }));
        let top_req = find_request(&requests, |r| {
            matches!(r, ApiRequest::ArtistTopTracks { id: 77 })
        });
        let albums_req = find_request(&requests, |r| {
            matches!(
                r,
                ApiRequest::ArtistAlbums {
                    id: 77,
                    kind: crate::api::AlbumKind::Albums
                }
            )
        });
        let eps_req = find_request(&requests, |r| {
            matches!(
                r,
                ApiRequest::ArtistAlbums {
                    id: 77,
                    kind: crate::api::AlbumKind::Eps
                }
            )
        });
        let singles_req = find_request(&requests, |r| {
            matches!(
                r,
                ApiRequest::ArtistAlbums {
                    id: 77,
                    kind: crate::api::AlbumKind::Singles
                }
            )
        });
        let bio_req = find_request(&requests, |r| matches!(r, ApiRequest::ArtistBio { id: 77 }));
        env2.app.open_view(crate::app::View::Home);
        respond(
            &mut env2.app,
            profile_req,
            Ok(ApiPayload::ArtistProfile(ArtistProfile {
                id: 77,
                name: "Daft Punk".to_owned(),
                picture: None,
            })),
        );
        respond(
            &mut env2.app,
            top_req,
            Ok(ApiPayload::Tracks(vec![track(
                1,
                "One More Time",
                320,
                1,
                "LOSSLESS",
            )])),
        );
        respond(
            &mut env2.app,
            albums_req,
            Ok(ApiPayload::Albums(vec![Album {
                id: 5,
                title: "Discovery".to_owned(),
                ..Album::default()
            }])),
        );
        respond(&mut env2.app, eps_req, Ok(ApiPayload::Albums(vec![])));
        respond(&mut env2.app, singles_req, Ok(ApiPayload::Albums(vec![])));
        respond(
            &mut env2.app,
            bio_req,
            Ok(ApiPayload::Bio("Bio".to_owned())),
        );
        env2.app.back();
        let texts = render(&mut env2.app);
        for expected in ["Daft Punk", "Artist radio", "One More Time", "Popular"] {
            assert!(has(&texts, expected), "missing {expected:?}: {texts:?}");
        }
        assert!(
            !has(&texts, "Loading…") && !has(&texts, "Retry"),
            "settled artist must not show spinner or Retry: {texts:?}"
        );
        env2.app.artist_detail.tab = ArtistTab::Albums;
        let texts = render(&mut env2.app);
        assert!(has(&texts, "Discovery"), "{texts:?}");
        assert!(!has(&texts, "Loading…"), "{texts:?}");

        // Artist with a section failure while away: returning shows data plus
        // the retryable error banner, never a spinner.
        let dir3 = tempfile::tempdir().unwrap();
        let mut env3 = test_app(&dir3);
        env3.app.open_artist(78, "Artist B".to_owned());
        let requests = drain_requests(&mut env3.cmds);
        let profile_req = find_request(&requests, |r| matches!(r, ApiRequest::Artist { id: 78 }));
        let top_req = find_request(&requests, |r| {
            matches!(r, ApiRequest::ArtistTopTracks { id: 78 })
        });
        let album_reqs: Vec<u64> = requests
            .iter()
            .filter(|(_, r)| matches!(r, ApiRequest::ArtistAlbums { id: 78, .. }))
            .map(|(id, _)| *id)
            .collect();
        let bio_req = find_request(&requests, |r| matches!(r, ApiRequest::ArtistBio { id: 78 }));
        assert_eq!(album_reqs.len(), 3);
        env3.app.open_view(crate::app::View::Home);
        respond(
            &mut env3.app,
            profile_req,
            Ok(ApiPayload::ArtistProfile(ArtistProfile {
                id: 78,
                name: "Artist B".to_owned(),
                picture: None,
            })),
        );
        respond(
            &mut env3.app,
            top_req,
            Ok(ApiPayload::Tracks(vec![track(
                2, "Survives", 120, 1, "LOSSLESS",
            )])),
        );
        respond(
            &mut env3.app,
            album_reqs[0],
            Err(crate::api::ApiError::Api {
                status: 500,
                message: "boom".to_owned(),
            }),
        );
        respond(
            &mut env3.app,
            album_reqs[1],
            Err(crate::api::ApiError::Api {
                status: 500,
                message: "boom".to_owned(),
            }),
        );
        respond(
            &mut env3.app,
            album_reqs[2],
            Err(crate::api::ApiError::Api {
                status: 500,
                message: "boom".to_owned(),
            }),
        );
        respond(
            &mut env3.app,
            bio_req,
            Err(crate::api::ApiError::Api {
                status: 500,
                message: "boom".to_owned(),
            }),
        );
        env3.app.back();
        let texts = render(&mut env3.app);
        assert!(has(&texts, "Artist B"), "{texts:?}");
        assert!(has(&texts, "Survives"), "{texts:?}");
        assert!(has(&texts, "Could not load the artist."), "{texts:?}");
        assert!(has(&texts, "Retry"), "{texts:?}");
        assert!(!has(&texts, "Loading…"), "{texts:?}");
    }

    #[test]
    fn membership_banner_shows_with_loaded_cache_and_retry_recovers() {
        use crate::app::LibraryTab;

        let dir = tempfile::tempdir().unwrap();
        let mut env = test_app(&dir);
        let strings = i18n::strings(env.app.lang);
        // Membership is cached as loaded (as after an uncertain favorite
        // change whose reconciliation load then failed): the banner and its
        // Retry must still be visible.
        env.app.library.loaded[LibraryTab::Albums.index()] = true;
        env.app.library.loaded[LibraryTab::Tracks.index()] = true;
        env.app.library.errors[LibraryTab::Albums.index()] =
            Some(strings.library_state_unconfirmed.to_owned());
        env.app.open_album(42);
        let requests = drain_requests(&mut env.cmds);
        let album_req = find_request(&requests, |r| matches!(r, ApiRequest::Album { id: 42 }));
        let tracks_req = find_request(&requests, |r| {
            matches!(r, ApiRequest::AlbumTracks { id: 42 })
        });
        respond(
            &mut env.app,
            album_req,
            Ok(ApiPayload::AlbumDetail {
                album: discovery_album(),
                cover: None,
            }),
        );
        respond(
            &mut env.app,
            tracks_req,
            Ok(ApiPayload::Tracks(vec![track(
                1,
                "One More Time",
                320,
                1,
                "LOSSLESS",
            )])),
        );

        // Album favorites banner (albums membership cached as loaded).
        let ctx = egui::Context::default();
        let texts = render(&mut env.app);
        assert!(
            has(&texts, strings.library_state_unconfirmed),
            "loaded album favorites with an error must still show the banner: {texts:?}"
        );
        assert!(has(&texts, "Retry"), "{texts:?}");
        click_label(&ctx, &mut env.app, "Retry");
        let retry = drain_requests(&mut env.cmds);
        assert_eq!(retry.len(), 1, "unexpected retry requests: {retry:?}");
        assert!(matches!(retry[0].1, ApiRequest::FavoriteAlbums));
        respond(
            &mut env.app,
            retry[0].0,
            Ok(ApiPayload::FavoriteAlbums(FavoriteAlbums {
                albums: vec![discovery_album()],
                member_ids: [42].into_iter().collect(),
            })),
        );
        let texts = render(&mut env.app);
        assert!(
            !has(&texts, strings.library_state_unconfirmed),
            "successful Retry must clear the banner: {texts:?}"
        );
        assert!(!has(&texts, "Retry"), "{texts:?}");
        assert!(env.app.is_album_favorite(42));

        // Track favorites banner (tracks membership cached as loaded).
        env.app.library.errors[LibraryTab::Tracks.index()] =
            Some(strings.library_state_unconfirmed.to_owned());
        let texts = render(&mut env.app);
        assert!(
            has(&texts, strings.library_state_unconfirmed),
            "loaded track favorites with an error must still show the banner: {texts:?}"
        );
        assert!(has(&texts, "Retry"), "{texts:?}");
        click_label(&ctx, &mut env.app, "Retry");
        let retry = drain_requests(&mut env.cmds);
        assert_eq!(retry.len(), 1, "unexpected retry requests: {retry:?}");
        assert!(matches!(retry[0].1, ApiRequest::FavoriteTracks));
        respond(
            &mut env.app,
            retry[0].0,
            Ok(ApiPayload::FavoriteTracks(FavoriteTracks::default())),
        );
        let texts = render(&mut env.app);
        assert!(
            !has(&texts, strings.library_state_unconfirmed) && !has(&texts, "Retry"),
            "successful tracks Retry must clear the banner: {texts:?}"
        );

        // Artist follows banner (artists membership cached as loaded).
        let dir2 = tempfile::tempdir().unwrap();
        let mut env2 = test_app(&dir2);
        let strings2 = i18n::strings(env2.app.lang);
        env2.app.library.loaded[LibraryTab::Artists.index()] = true;
        env2.app.library.loaded[LibraryTab::Tracks.index()] = true;
        env2.app.open_artist(77, "Daft Punk".to_owned());
        let _ = drain_requests(&mut env2.cmds);
        env2.app.library.errors[LibraryTab::Artists.index()] =
            Some(strings2.library_state_unconfirmed.to_owned());
        let ctx2 = egui::Context::default();
        let texts = render(&mut env2.app);
        assert!(
            has(&texts, strings2.library_state_unconfirmed),
            "loaded artist follows with an error must still show the banner: {texts:?}"
        );
        assert!(has(&texts, "Retry"), "{texts:?}");
        click_label(&ctx2, &mut env2.app, "Retry");
        let retry = drain_requests(&mut env2.cmds);
        assert_eq!(retry.len(), 1, "unexpected retry requests: {retry:?}");
        assert!(matches!(retry[0].1, ApiRequest::FavoriteArtists));
        respond(
            &mut env2.app,
            retry[0].0,
            Ok(ApiPayload::FavoriteArtists(FavoriteArtists::default())),
        );
        let texts = render(&mut env2.app);
        assert!(
            !has(&texts, strings2.library_state_unconfirmed) && !has(&texts, "Retry"),
            "successful artist Retry must clear the banner: {texts:?}"
        );
    }

    #[test]
    fn album_header_download_button_enqueues_loaded_tracks() {
        use crate::downloads::worker::DownloadCmd;

        let dir = tempfile::tempdir().unwrap();
        let mut env = test_app(&dir);
        let (dl_tx, mut dl_rx) = tokio::sync::mpsc::unbounded_channel();
        env.app.downloads.handle = Some(crate::downloads::worker::DownloadHandle::new(dl_tx));
        env.app.view = crate::app::View::Album(42);
        env.app.album_detail_id = 42;
        env.app.album_detail = crate::app::AlbumDetailState {
            album: Some(discovery_album()),
            tracks: Vec::new(),
            loading: false,
            ..crate::app::AlbumDetailState::default()
        };
        let ctx = egui::Context::default();

        // Empty track list: the button is rendered but disabled.
        let texts = render(&mut env.app);
        assert!(has(&texts, "Download"), "{texts:?}");
        click_label(&ctx, &mut env.app, "Download");
        assert!(dl_rx.try_recv().is_err(), "disabled with no tracks");

        env.app.album_detail.tracks = vec![
            track(1, "One More Time", 320, 1, "LOSSLESS"),
            track(2, "Aerodynamic", 212, 2, "LOSSLESS"),
        ];
        click_label(&ctx, &mut env.app, "Download");
        match dl_rx.try_recv().expect("album header EnqueueTracks") {
            DownloadCmd::EnqueueTracks { tracks, album_id } => {
                assert_eq!(tracks.iter().map(|t| t.id).collect::<Vec<_>>(), vec![1, 2]);
                assert_eq!(album_id, Some(42));
            }
            other => panic!("expected EnqueueTracks, got {other:?}"),
        }
    }

    #[test]
    fn bio_truncation_prefers_word_boundaries() {
        assert_eq!(truncate_bio_text("short bio", 20), "short bio");
        assert_eq!(
            truncate_bio_text("Milo J is the alias of Argentine rapper", 20),
            "Milo J is the alias…"
        );
        assert_eq!(
            truncate_bio_text("hello, world again", 13),
            "hello, world…",
            "trailing separator is trimmed before the ellipsis"
        );
        assert_eq!(truncate_bio_text("supercalifragilistic", 5), "super…");
    }
}
