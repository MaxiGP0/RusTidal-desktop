//! Song information view (`View::Track`).
//!
//! Every visible label comes from [`crate::i18n::strings`]; this module never
//! hardcodes user-facing copy.

use eframe::egui::{self, CornerRadius, RichText};

use crate::api::Track;
use crate::app::{App, LibraryTab};
use crate::covers::CoverSize;
use crate::i18n::{self, Strings};
use crate::ui::controls::{self, ButtonVariant};
use crate::ui::theme;
use crate::ui::widgets;

const TRACK_COVER_PX: f32 = 200.0;

/// Paints the song info view for `id`, loading its details when the retained
/// state does not belong to that track yet.
pub fn show(ui: &mut egui::Ui, app: &mut App, id: u64) {
    if !app.track_detail_matches(id) {
        app.open_track(id);
    }
    let s = i18n::strings(app.lang);
    let state = app.track_detail.clone();
    let Some(track) = state.track.clone() else {
        if let Some(message) = state.error.clone() {
            widgets::error_state(ui, &message, s.common_retry, || app.retry_track(id));
            return;
        }
        if state.loading {
            widgets::loading_state(ui, s.common_loading);
            return;
        }
        widgets::error_state(ui, s.track_load_failed, s.common_retry, || {
            app.retry_track(id);
        });
        return;
    };
    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            header(ui, app, &track, state.cover.as_deref(), s);
            ui.add_space(14.0);
            if let Some(message) = state.error.clone() {
                widgets::error_banner(ui, &message, s.common_retry, || app.retry_track(id));
                ui.add_space(8.0);
            }
            membership_banner(ui, app, s);
            info_card(ui, app, &track, s);
            ui.add_space(16.0);
        });
}

fn header(
    ui: &mut egui::Ui,
    app: &mut App,
    track: &Track,
    cover: Option<&str>,
    s: &'static Strings,
) {
    let cover = cover.or_else(|| track.cover());
    let palette = app.palette_for_cover(cover, CoverSize::Large);
    widgets::hero_frame_with_palette(palette.as_ref()).show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        // With the right panel open (or a narrow window) a 200 px cover plus a
        // 20 px gap leaves too little room for the title and action buttons:
        // stack the cover above the metadata and wrap whole buttons instead.
        let compact = ui.available_width() < 560.0;
        let cover_px = if compact { 132.0 } else { TRACK_COVER_PX };
        let title_size = if compact { 24.0 } else { 30.0 };

        let info = |ui: &mut egui::Ui, app: &mut App| {
            egui::Frame::new()
                .fill(theme::ACCENT_SOFT)
                .corner_radius(CornerRadius::same(6))
                .inner_margin(egui::Margin::symmetric(7, 2))
                .show(ui, |ui| {
                    ui.label(
                        RichText::new(s.view_track)
                            .font(theme::semibold(10.5))
                            .color(theme::ACCENT),
                    );
                });
            ui.add_space(6.0);
            ui.add(
                egui::Label::new(
                    RichText::new(&track.title)
                        .font(theme::semibold(title_size))
                        .color(theme::TEXT),
                )
                .wrap(),
            );
            ui.add_space(4.0);
            artist_links(ui, app, track);
            if !track.album_title().trim().is_empty() {
                ui.add_space(2.0);
                let album_id = track.album_id().filter(|id| *id != 0);
                if let Some(album_id) = album_id {
                    let response = controls::text_link(
                        ui,
                        track.album_title(),
                        theme::regular(13.5),
                        theme::TEXT_SECONDARY,
                        theme::ACCENT_HOVER,
                    )
                    .on_hover_text(s.go_to_album);
                    if response.clicked() {
                        app.open_album(album_id);
                    }
                } else {
                    ui.add(
                        egui::Label::new(
                            RichText::new(track.album_title())
                                .font(theme::regular(13.5))
                                .color(theme::TEXT_SECONDARY),
                        )
                        .wrap(),
                    );
                }
            }
            ui.add_space(8.0);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                if track.duration > 0 {
                    ui.label(
                        RichText::new(track.duration_display())
                            .font(theme::regular(12.5))
                            .color(theme::TEXT_SECONDARY),
                    );
                }
                if let Some(year) = release_year(track) {
                    if track.duration > 0 {
                        ui.label(
                            RichText::new("·")
                                .font(theme::regular(12.5))
                                .color(theme::TEXT_SECONDARY),
                        );
                    }
                    ui.label(
                        RichText::new(year)
                            .font(theme::regular(12.5))
                            .color(theme::TEXT_SECONDARY),
                    );
                }
                widgets::quality_badge(ui, track.quality_badge());
            });
            ui.add_space(14.0);
            let tracks = std::slice::from_ref(track);
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                ui.spacing_mut().item_spacing.y = 8.0;
                if controls::button(ui, s.play, ButtonVariant::Primary, true).clicked() {
                    app.play_now(tracks, 0, false);
                }
                if controls::button(ui, s.play_next, ButtonVariant::Secondary, true).clicked() {
                    app.play_next_track(track);
                }
                if controls::button(ui, s.add_to_queue, ButtonVariant::Secondary, true).clicked() {
                    app.enqueue_tracks(tracks);
                    app.toast(
                        crate::ui::toast::ToastLevel::Success,
                        s.toast_added_to_queue,
                    );
                }
                if controls::button(ui, s.download, ButtonVariant::Secondary, true).clicked() {
                    app.download_tracks(tracks, track.album_id().filter(|id| *id != 0));
                }
                let favorite_known = app.library.loaded[LibraryTab::Tracks.index()];
                let is_favorite = app.is_track_favorite(track.id);
                let toggled = std::cell::Cell::new(false);
                let _ = widgets::heart_button_enabled(ui, is_favorite, favorite_known, || {
                    toggled.set(true)
                });
                if toggled.get() {
                    app.set_track_favorite(track.id, !is_favorite);
                }
                let overflow =
                    controls::icon_glyph_button(ui, "⋯", 30.0, true).on_hover_text(s.more_actions);
                egui::Popup::menu(&overflow).show(|ui| {
                    overflow_menu(ui, app, track, s);
                });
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

fn artist_links(ui: &mut egui::Ui, app: &mut App, track: &Track) {
    let artists: Vec<_> = if track.artists.is_empty() {
        track.artist.iter().cloned().collect()
    } else {
        track.artists.clone()
    };
    if artists.is_empty() {
        return;
    }
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        for (index, artist) in artists.iter().enumerate() {
            if index > 0 {
                ui.label(
                    RichText::new(",")
                        .font(theme::regular(14.0))
                        .color(theme::TEXT_SECONDARY),
                );
            }
            if let Some(id) = artist.artist_id() {
                let response = controls::text_link(
                    ui,
                    &artist.name,
                    theme::semibold(14.0),
                    theme::ACCENT,
                    theme::ACCENT_HOVER,
                );
                if response.clicked() {
                    app.open_artist(id, artist.name.clone());
                }
            } else {
                ui.label(
                    RichText::new(&artist.name)
                        .font(theme::regular(14.0))
                        .color(theme::TEXT_SECONDARY),
                );
            }
        }
    });
}

fn release_year(track: &Track) -> Option<&str> {
    let album = track.album.as_ref()?;
    let date = album.release_date.as_deref().map(str::trim)?;
    let year = date.get(..4)?;
    year.chars().all(|c| c.is_ascii_digit()).then_some(year)
}

fn info_card(ui: &mut egui::Ui, app: &mut App, track: &Track, s: &'static Strings) {
    widgets::card_frame().show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        widgets::section_header(ui, s.track_info_title);
        ui.add_space(4.0);
        egui::Grid::new("track_info_grid")
            .num_columns(2)
            .spacing([24.0, 10.0])
            .show(ui, |ui| {
                if track.duration > 0 {
                    ui.label(
                        RichText::new(s.track_info_duration)
                            .font(theme::regular(13.0))
                            .color(theme::TEXT_SECONDARY),
                    );
                    ui.label(
                        RichText::new(track.duration_display())
                            .font(theme::regular(13.5))
                            .color(theme::TEXT),
                    );
                    ui.end_row();
                }
                if let Some(badge) = track.quality_badge() {
                    ui.label(
                        RichText::new(s.track_info_quality)
                            .font(theme::regular(13.0))
                            .color(theme::TEXT_SECONDARY),
                    );
                    widgets::quality_badge(ui, Some(badge));
                    ui.end_row();
                }
                if !track.album_title().trim().is_empty() {
                    ui.label(
                        RichText::new(s.view_album)
                            .font(theme::regular(13.0))
                            .color(theme::TEXT_SECONDARY),
                    );
                    let album_id = track.album_id().filter(|id| *id != 0);
                    if let Some(album_id) = album_id {
                        let response = controls::text_link(
                            ui,
                            track.album_title(),
                            theme::regular(13.5),
                            theme::ACCENT,
                            theme::ACCENT_HOVER,
                        );
                        if response.clicked() {
                            app.open_album(album_id);
                        }
                    } else {
                        ui.label(
                            RichText::new(track.album_title())
                                .font(theme::regular(13.5))
                                .color(theme::TEXT),
                        );
                    }
                    ui.end_row();
                }
                if let Some(date) = track
                    .album
                    .as_ref()
                    .and_then(|album| album.release_date.as_deref())
                    .map(str::trim)
                    .filter(|date| !date.is_empty())
                {
                    ui.label(
                        RichText::new(s.track_info_release_date)
                            .font(theme::regular(13.0))
                            .color(theme::TEXT_SECONDARY),
                    );
                    ui.label(
                        RichText::new(date)
                            .font(theme::regular(13.5))
                            .color(theme::TEXT),
                    );
                    ui.end_row();
                }
                if let Some(number) = track.track_number {
                    ui.label(
                        RichText::new(s.track_info_track_number)
                            .font(theme::regular(13.0))
                            .color(theme::TEXT_SECONDARY),
                    );
                    let value = match track
                        .album
                        .as_ref()
                        .and_then(|album| album.number_of_tracks)
                        .filter(|total| *total > 0)
                    {
                        Some(total) => format!("{number} / {total}"),
                        None => number.to_string(),
                    };
                    ui.label(
                        RichText::new(value)
                            .font(theme::regular(13.5))
                            .color(theme::TEXT),
                    );
                    ui.end_row();
                }
                if let Some(disc) = track.disc_number {
                    ui.label(
                        RichText::new(s.track_info_disc_number)
                            .font(theme::regular(13.0))
                            .color(theme::TEXT_SECONDARY),
                    );
                    ui.label(
                        RichText::new(disc.to_string())
                            .font(theme::regular(13.5))
                            .color(theme::TEXT),
                    );
                    ui.end_row();
                }
            });
    });
}

fn overflow_menu(ui: &mut egui::Ui, app: &mut App, track: &Track, s: &'static Strings) {
    if controls::small_button(ui, s.add_to_playlist, ButtonVariant::Ghost, true).clicked() {
        app.pending_add_to_playlist = Some(track.id);
        ui.close();
    }
    if controls::small_button(ui, s.start_radio, ButtonVariant::Ghost, true).clicked() {
        app.start_radio_track(track.id);
        ui.close();
    }
    if controls::small_button(ui, s.copy_link, ButtonVariant::Ghost, true).clicked() {
        ui.ctx().copy_text(track.share_url());
        app.toast(crate::ui::toast::ToastLevel::Info, s.link_copied);
        ui.close();
    }
}

fn membership_banner(ui: &mut egui::Ui, app: &mut App, s: &'static Strings) {
    let index = LibraryTab::Tracks.index();
    if app.library.loading[index] {
        return;
    }
    let Some(message) = app.library.errors[index].clone() else {
        return;
    };
    widgets::error_banner(ui, &message, s.common_retry, || {
        app.retry_library_tab(LibraryTab::Tracks);
    });
    ui.add_space(8.0);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::worker::WorkerCmd;
    use crate::api::{Album, ApiEvent, ApiPayload, ApiRequest, ArtistRef, MediaMetadata, Track};
    use crate::app::{LoginUiState, View};
    use crate::config::{APP_DIR, Config, ConfigWriter, Paths};
    use crate::i18n::Language;
    use eframe::egui::{self, Pos2, RawInput, Rect, Shape};

    fn signed_in_config() -> Config {
        Config {
            access_token: Some("access".to_owned()),
            refresh_token: Some("refresh".to_owned()),
            expires_at: Some("2030-01-01T00:00:00Z".to_owned()),
            user_id: Some(1),
            ..Config::default()
        }
    }

    fn test_app(dir: &tempfile::TempDir) -> (App, tokio::sync::mpsc::UnboundedReceiver<WorkerCmd>) {
        let paths = Paths::at(
            dir.path().join("roaming").join(APP_DIR),
            dir.path().join("local").join(APP_DIR),
        );
        let (cmds, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (_event_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let writer = ConfigWriter::spawn(paths.clone());
        let app = App::new_for_tests(
            paths,
            signed_in_config(),
            Language::En,
            crate::api::ApiHandle { cmds },
            api_rx,
            writer,
            LoginUiState::Idle,
        );
        (app, cmd_rx)
    }

    fn sample_track() -> Track {
        Track {
            id: 431291038,
            title: "In the Name of the Father".to_owned(),
            duration: 227,
            artist: Some(ArtistRef {
                id: Some(77),
                name: "Travis".to_owned(),
            }),
            artists: vec![ArtistRef {
                id: Some(77),
                name: "Travis".to_owned(),
            }],
            album: Some(Album {
                id: 555,
                title: "The Book of Travis".to_owned(),
                release_date: Some("2026-05-01".to_owned()),
                cover: Some("https://resources.tidal.com/images/cover/640x640.jpg".to_owned()),
                ..Album::default()
            }),
            media_metadata: Some(MediaMetadata {
                tags: vec!["LOSSLESS".to_owned()],
            }),
            track_number: Some(2),
            disc_number: Some(1),
            ..Track::default()
        }
    }

    fn requests_since(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<WorkerCmd>,
    ) -> Vec<(u64, ApiRequest)> {
        let mut out = Vec::new();
        while let Ok(WorkerCmd::Request { id, req }) = rx.try_recv() {
            out.push((id, req));
        }
        out
    }

    fn screen_input(events: Vec<egui::Event>) -> RawInput {
        RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(1100.0, 820.0))),
            events,
            ..Default::default()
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

    fn has(texts: &[String], needle: &str) -> bool {
        texts.iter().any(|text| text == needle)
    }

    fn run_frame(
        ctx: &egui::Context,
        app: &mut App,
        draw: &dyn Fn(&mut egui::Ui, &mut App),
    ) -> egui::FullOutput {
        ctx.run_ui(screen_input(vec![]), |ui| {
            egui::CentralPanel::default().show(ui, |ui| draw(ui, app));
        })
    }

    fn run_texts(ctx: &egui::Context, app: &mut App) -> Vec<String> {
        let output = run_frame(ctx, app, &|ui, app| show(ui, app, 431291038));
        let texts = rendered_texts(&output);
        output.drop_without_applying_deltas();
        texts
    }

    fn click_label(ctx: &egui::Context, app: &mut App, label: &str) -> egui::FullOutput {
        let draw = |ui: &mut egui::Ui, app: &mut App| show(ui, app, 431291038);
        let output = run_frame(ctx, app, &draw);
        let pos = text_center(&output, label).unwrap_or_else(|| {
            panic!(
                "label {label:?} not rendered; texts: {:?}",
                rendered_texts(&output)
            )
        });
        output.drop_without_applying_deltas();
        let press = screen_input(vec![
            egui::Event::PointerMoved(pos),
            egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::default(),
            },
        ]);
        ctx.run_ui(press, |ui| {
            egui::CentralPanel::default().show(ui, |ui| draw(ui, app));
        })
        .drop_without_applying_deltas();
        let release = screen_input(vec![egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::default(),
        }]);
        let output = ctx.run_ui(release, |ui| {
            egui::CentralPanel::default().show(ui, |ui| draw(ui, app));
        });
        // A follow-up idle frame lets state changes settle visually.
        output.drop_without_applying_deltas();
        run_frame(ctx, app, &draw)
    }

    #[test]
    fn track_view_loads_details_and_renders_information_actions() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app(&dir);
        app.open_track(431291038);
        assert_eq!(app.view, View::Track(431291038));
        let reqs = requests_since(&mut cmd_rx);
        let req_id = reqs
            .iter()
            .find_map(|(id, req)| match req {
                ApiRequest::TrackDetails { id: track_id } if *track_id == 431291038 => Some(*id),
                _ => None,
            })
            .unwrap_or_else(|| panic!("opening the song view must request TrackDetails: {reqs:?}"));

        let ctx = egui::Context::default();
        let texts = run_texts(&ctx, &mut app);
        assert!(has(&texts, "Loading…"), "{texts:?}");

        app.handle_api_event(ApiEvent::Response {
            id: req_id,
            session_generation: 1,
            result: Ok(ApiPayload::TrackDetail {
                track: sample_track(),
                cover: Some("https://resources.tidal.com/images/cover/640x640.jpg".to_owned()),
            }),
        });
        let texts = run_texts(&ctx, &mut app);
        for expected in [
            "Song",
            "Song information",
            "In the Name of the Father",
            "Travis",
            "The Book of Travis",
            "3:47",
            "Duration",
            "Release date",
            "2026-05-01",
            "Track",
            "Disc",
        ] {
            assert!(has(&texts, expected), "missing {expected:?} in {texts:?}");
        }

        click_label(&ctx, &mut app, "Play");
        assert_eq!(app.queue.current().map(|track| track.id), Some(431291038));
        let reqs = requests_since(&mut cmd_rx);
        assert!(
            reqs.iter().any(|(_, req)| matches!(
                req,
                ApiRequest::ResolveStream {
                    track_id: 431291038,
                    ..
                }
            )),
            "Play must resolve the song stream: {reqs:?}"
        );
    }

    #[test]
    fn track_view_artist_and_album_links_navigate() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app(&dir);
        app.open_track(431291038);
        let reqs = requests_since(&mut cmd_rx);
        let req_id = reqs
            .iter()
            .find_map(|(id, req)| match req {
                ApiRequest::TrackDetails { id: track_id } if *track_id == 431291038 => Some(*id),
                _ => None,
            })
            .expect("TrackDetails request");
        app.handle_api_event(ApiEvent::Response {
            id: req_id,
            session_generation: 1,
            result: Ok(ApiPayload::TrackDetail {
                track: sample_track(),
                cover: None,
            }),
        });
        let ctx = egui::Context::default();
        click_label(&ctx, &mut app, "Travis");
        assert_eq!(
            app.view,
            View::Artist {
                id: 77,
                name: "Travis".to_owned()
            }
        );

        let dir2 = tempfile::tempdir().unwrap();
        let (mut app2, mut cmd_rx2) = test_app(&dir2);
        app2.open_track(431291038);
        let reqs = requests_since(&mut cmd_rx2);
        let req_id = reqs
            .iter()
            .find_map(|(id, req)| match req {
                ApiRequest::TrackDetails { id: track_id } if *track_id == 431291038 => Some(*id),
                _ => None,
            })
            .expect("TrackDetails request");
        app2.handle_api_event(ApiEvent::Response {
            id: req_id,
            session_generation: 1,
            result: Ok(ApiPayload::TrackDetail {
                track: sample_track(),
                cover: None,
            }),
        });
        let ctx2 = egui::Context::default();
        let output = run_frame(&ctx2, &mut app2, &|ui, app| show(ui, app, 431291038));
        let pos = text_center(&output, "The Book of Travis").expect("album link rendered");
        output.drop_without_applying_deltas();
        for pressed in [true, false] {
            let input = screen_input(vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::default(),
                },
            ]);
            let out = ctx2.run_ui(input, |ui| {
                egui::CentralPanel::default().show(ui, |ui| show(ui, &mut app2, 431291038));
            });
            out.drop_without_applying_deltas();
        }
        assert_eq!(app2.view, View::Album(555));
    }

    #[test]
    fn track_view_failure_shows_error_and_retry_reissues_request() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app(&dir);
        app.open_track(431291038);
        let reqs = requests_since(&mut cmd_rx);
        let req_id = reqs
            .iter()
            .find_map(|(id, req)| match req {
                ApiRequest::TrackDetails { id: track_id } if *track_id == 431291038 => Some(*id),
                _ => None,
            })
            .expect("TrackDetails request");
        app.handle_api_event(ApiEvent::Response {
            id: req_id,
            session_generation: 1,
            result: Err(crate::api::ApiError::Transport("offline".to_owned())),
        });
        let ctx = egui::Context::default();
        let texts = run_texts(&ctx, &mut app);
        assert!(has(&texts, "Could not load song information."), "{texts:?}");
        assert!(has(&texts, "Retry"), "{texts:?}");

        // Retry is rendered inside the error state; click it and expect a new request.
        let output = run_frame(&ctx, &mut app, &|ui, app| show(ui, app, 431291038));
        let pos = text_center(&output, "Retry").expect("Retry button rendered");
        output.drop_without_applying_deltas();
        for pressed in [true, false] {
            let input = screen_input(vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::default(),
                },
            ]);
            let out = ctx.run_ui(input, |ui| {
                egui::CentralPanel::default().show(ui, |ui| show(ui, &mut app, 431291038));
            });
            out.drop_without_applying_deltas();
        }
        let reqs = requests_since(&mut cmd_rx);
        assert!(
            reqs.iter()
                .any(|(_, req)| matches!(req, ApiRequest::TrackDetails { id: 431291038 })),
            "Retry must re-request TrackDetails: {reqs:?}"
        );
    }
}
