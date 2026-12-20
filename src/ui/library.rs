//! Library view: Tracks / Albums / Artists / Playlists favorites tabs.
//!
//! Every visible label comes from [`crate::i18n::strings`]; this module never
//! hardcodes user-facing copy.

use eframe::egui::{self, Align, CornerRadius, Layout, RichText, Stroke};

use crate::api::PlaylistKind;
use crate::app::{App, LibraryTab, View};
use crate::config::SortKey;
use crate::i18n::{self, Strings};
use crate::library;
use crate::ui::theme;
use crate::ui::widgets::{self, TrackRowActions};

/// Paints the Library view for the tab currently stored in `View::Library`.
pub fn show(ui: &mut egui::Ui, app: &mut App) {
    let s = i18n::strings(app.lang);
    if let View::Library(tab) = app.view {
        app.library.tab = tab;
        let index = tab.index();
        if !app.library.loaded[index]
            && !app.library.loading[index]
            && app.library.errors[index].is_none()
        {
            app.load_library_tab(tab);
        }
    }
    let mut tab = app.library.tab;

    ui.horizontal(|ui| {
        ui.vertical(|ui| {
            ui.label(
                RichText::new(s.nav_library)
                    .font(theme::semibold(26.0))
                    .color(theme::TEXT),
            );
            let (underline, _) =
                ui.allocate_exact_size(egui::vec2(44.0, 3.0), egui::Sense::hover());
            ui.painter()
                .rect_filled(underline, CornerRadius::same(2), theme::ACCENT);
        });
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            sort_combo(ui, app, tab, s);
            ui.add_space(6.0);
            ui.label(
                RichText::new(s.sort_label)
                    .font(theme::regular(12.5))
                    .color(theme::TEXT_SECONDARY),
            );
        });
    });
    ui.add_space(14.0);

    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        for candidate in LibraryTab::ALL {
            if tab_button(ui, tab_label(candidate, s), candidate == tab).clicked() {
                app.open_library_tab(candidate);
            }
        }
    });
    // Keep the rendered content in sync with a tab click from this frame.
    tab = app.library.tab;

    ui.add_space(14.0);
    let index = tab.index();
    if app.library.loading[index] && !app.library.loaded[index] {
        loading_state(ui, s);
        return;
    }
    if !app.library.loaded[index] {
        if let Some(message) = app.library.errors[index].clone() {
            error_state(ui, app, &message, tab, s);
        } else {
            loading_state(ui, s);
        }
        return;
    }
    if let Some(message) = app.library.errors[index].clone() {
        inline_error(ui, app, &message, tab, s);
    }

    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| match tab {
            LibraryTab::Tracks => tracks_tab(ui, app, s),
            LibraryTab::Albums => albums_tab(ui, app, s),
            LibraryTab::Artists => artists_tab(ui, app, s),
            LibraryTab::Playlists => playlists_tab(ui, app, s),
        });
}

fn tab_label(tab: LibraryTab, s: &'static Strings) -> &'static str {
    match tab {
        LibraryTab::Tracks => s.library_tracks,
        LibraryTab::Albums => s.library_albums,
        LibraryTab::Artists => s.library_artists,
        LibraryTab::Playlists => s.library_playlists,
    }
}

fn tab_button(ui: &mut egui::Ui, label: &str, selected: bool) -> egui::Response {
    let text = RichText::new(label)
        .font(if selected {
            theme::semibold(13.5)
        } else {
            theme::regular(13.5)
        })
        .color(if selected {
            theme::BG
        } else {
            theme::TEXT_SECONDARY
        });
    let button = egui::Button::new(text)
        .fill(if selected {
            theme::ACCENT
        } else {
            theme::SURFACE
        })
        .stroke(if selected {
            Stroke::NONE
        } else {
            Stroke::new(1.0, theme::SURFACE_ELEVATED)
        })
        .corner_radius(CornerRadius::same(theme::RADIUS_SM));
    ui.add(button)
}

/// Available sort keys for `tab` (By artist only applies to Tracks/Albums).
fn sort_options(tab: LibraryTab) -> &'static [SortKey] {
    match tab {
        LibraryTab::Tracks | LibraryTab::Albums => {
            &[SortKey::Alpha, SortKey::Date, SortKey::Artist]
        }
        LibraryTab::Artists | LibraryTab::Playlists => &[SortKey::Alpha, SortKey::Date],
    }
}

fn sort_label(key: SortKey, s: &'static Strings) -> &'static str {
    match key {
        SortKey::Alpha => s.sort_alpha,
        SortKey::Date => s.sort_date,
        SortKey::Artist => s.sort_artist,
    }
}

/// Artists/Playlists fall back to Alpha for `SortKey::Artist`, so display the
/// effective key even if an older config persisted `artist` for those tabs.
fn effective_sort(tab: LibraryTab, key: SortKey) -> SortKey {
    if matches!(tab, LibraryTab::Artists | LibraryTab::Playlists) && key == SortKey::Artist {
        SortKey::Alpha
    } else {
        key
    }
}

fn sort_combo(ui: &mut egui::Ui, app: &mut App, tab: LibraryTab, s: &'static Strings) {
    let current = effective_sort(tab, app.library_sort(tab));
    egui::ComboBox::from_id_salt(("library_sort", tab))
        .selected_text(sort_label(current, s))
        .width(140.0)
        .show_ui(ui, |ui| {
            for key in sort_options(tab).iter().copied() {
                if ui
                    .selectable_label(current == key, sort_label(key, s))
                    .clicked()
                    && app.library_sort(tab) != key
                {
                    app.set_library_sort(tab, key);
                }
            }
        });
}

fn loading_state(ui: &mut egui::Ui, s: &'static Strings) {
    ui.vertical_centered(|ui| {
        ui.add_space(48.0);
        ui.spinner();
        ui.add_space(8.0);
        ui.label(
            RichText::new(s.common_loading)
                .font(theme::regular(13.5))
                .color(theme::TEXT_SECONDARY),
        );
    });
}

fn error_state(
    ui: &mut egui::Ui,
    app: &mut App,
    message: &str,
    tab: LibraryTab,
    s: &'static Strings,
) {
    ui.vertical_centered(|ui| {
        ui.add_space(48.0);
        ui.label(
            RichText::new(message)
                .font(theme::regular(14.0))
                .color(theme::ERROR),
        );
        ui.add_space(10.0);
        let button = egui::Button::new(
            RichText::new(s.common_retry)
                .font(theme::semibold(13.5))
                .color(theme::TEXT),
        )
        .fill(theme::SURFACE_ELEVATED)
        .corner_radius(CornerRadius::same(theme::RADIUS_SM));
        if ui.add(button).clicked() {
            app.retry_library_tab(tab);
        }
    });
}

fn inline_error(
    ui: &mut egui::Ui,
    app: &mut App,
    message: &str,
    tab: LibraryTab,
    s: &'static Strings,
) {
    egui::Frame::new()
        .fill(theme::SURFACE_ELEVATED)
        .stroke(Stroke::new(1.0, theme::ERROR))
        .corner_radius(CornerRadius::same(theme::RADIUS_SM))
        .inner_margin(egui::Margin::symmetric(12, 8))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(message)
                        .font(theme::regular(13.0))
                        .color(theme::ERROR),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let button = egui::Button::new(
                        RichText::new(s.common_retry)
                            .font(theme::regular(13.0))
                            .color(theme::TEXT),
                    )
                    .fill(theme::SURFACE);
                    if ui.add(button).clicked() {
                        app.retry_library_tab(tab);
                    }
                });
            });
        });
    ui.add_space(10.0);
}

fn empty_state(ui: &mut egui::Ui, s: &'static Strings) {
    ui.vertical_centered(|ui| {
        ui.add_space(48.0);
        ui.label(
            RichText::new(s.empty_library)
                .font(theme::regular(14.0))
                .color(theme::TEXT_SECONDARY),
        );
    });
}

fn tracks_tab(ui: &mut egui::Ui, app: &mut App, s: &'static Strings) {
    let mut tracks = app.library.tracks.clone();
    if tracks.is_empty() {
        empty_state(ui, s);
        return;
    }
    library::sort_tracks(&mut tracks, app.library_sort(LibraryTab::Tracks));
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

fn albums_tab(ui: &mut egui::Ui, app: &mut App, s: &'static Strings) {
    let mut albums = app.library.albums.clone();
    if albums.is_empty() {
        empty_state(ui, s);
        return;
    }
    library::sort_albums(&mut albums, app.library_sort(LibraryTab::Albums));
    for album in &albums {
        if widgets::show_album_row(ui, app, album) {
            app.open_album(album.id);
        }
    }
}

fn artists_tab(ui: &mut egui::Ui, app: &mut App, s: &'static Strings) {
    let mut artists = app.library.artists.clone();
    if artists.is_empty() {
        empty_state(ui, s);
        return;
    }
    library::sort_artists(&mut artists, app.library_sort(LibraryTab::Artists));
    for artist in &artists {
        if widgets::show_artist_row(ui, app, artist) {
            app.open_artist(artist.id, artist.name.clone());
        }
    }
}

fn playlists_tab(ui: &mut egui::Ui, app: &mut App, s: &'static Strings) {
    let mut playlists = app.library.playlists.clone();
    if playlists.is_empty() {
        empty_state(ui, s);
        return;
    }
    library::sort_playlists(&mut playlists, app.library_sort(LibraryTab::Playlists));

    let owned_ids = app.library.owned_ids.clone();
    let mut yours = Vec::new();
    let mut saved = Vec::new();
    let mut tidal = Vec::new();
    for playlist in playlists {
        match playlist.kind(&owned_ids) {
            PlaylistKind::Yours => yours.push(playlist),
            PlaylistKind::Tidal => tidal.push(playlist),
            PlaylistKind::User | PlaylistKind::Mix | PlaylistKind::Other => saved.push(playlist),
        }
    }

    for (header, group) in [
        (s.tab_yours, &yours),
        (s.tab_saved, &saved),
        (s.tab_tidal, &tidal),
    ] {
        if group.is_empty() {
            continue;
        }
        widgets::section_header(ui, header);
        ui.add_space(4.0);
        for playlist in group {
            if widgets::show_playlist_row(ui, app, playlist) {
                let kind = playlist.kind(&app.library.owned_ids);
                app.open_view(View::Playlist {
                    uuid: playlist.uuid.clone(),
                    kind,
                    title: playlist.title.clone(),
                });
            }
        }
        ui.add_space(14.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::{Pos2, Rect, Shape};

    use crate::api::{Album, Artist, ArtistRef, Playlist, Track};
    use crate::app::LoginUiState;
    use crate::config::{APP_DIR, Config, ConfigWriter, Paths};
    use crate::i18n::Language;

    fn test_app(dir: &tempfile::TempDir) -> App {
        let paths = Paths::at(
            dir.path().join("roaming").join(APP_DIR),
            dir.path().join("local").join(APP_DIR),
        );
        let (cmds, _cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (_event_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let writer = ConfigWriter::spawn(paths.clone());
        let config = Config {
            access_token: Some("access".to_owned()),
            refresh_token: Some("refresh".to_owned()),
            expires_at: Some("2030-01-01T00:00:00Z".to_owned()),
            ..Config::default()
        };
        App::new_for_tests(
            paths,
            config,
            Language::En,
            crate::api::ApiHandle { cmds },
            api_rx,
            writer,
            LoginUiState::Idle,
        )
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

    fn run_frame(app: &mut App) -> Vec<String> {
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(1100.0, 800.0))),
            ..Default::default()
        };
        let output = ctx.run_ui(input, |ui| {
            egui::CentralPanel::default().show(ui, |ui| show(ui, app));
        });
        let texts = rendered_texts(&output);
        output.drop_without_applying_deltas();
        texts
    }

    fn has(texts: &[String], needle: &str) -> bool {
        texts.iter().any(|text| text == needle)
    }

    #[test]
    fn library_renders_tabs_sort_loaded_tracks_and_empty_state() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = test_app(&dir);
        app.view = View::Library(LibraryTab::Tracks);
        app.library.tab = LibraryTab::Tracks;
        app.library.loaded[0] = true;
        app.library.tracks = vec![
            Track {
                id: 1,
                title: "Beta Song".to_owned(),
                duration: 180,
                artists: vec![ArtistRef {
                    id: None,
                    name: "Artist One".to_owned(),
                }],
                ..Default::default()
            },
            Track {
                id: 2,
                title: "Alpha Song".to_owned(),
                duration: 61,
                ..Default::default()
            },
        ];
        app.library.favorite_track_ids = [1, 2].into();

        let texts = run_frame(&mut app);
        for expected in [
            "Library",
            "Tracks",
            "Albums",
            "Artists",
            "Playlists",
            "Sort",
            "A–Z",
            "Beta Song",
            "Alpha Song",
            "3:00",
            "1:01",
        ] {
            assert!(has(&texts, expected), "missing {expected:?} in {texts:?}");
        }
        let alpha = texts.iter().position(|t| t == "Alpha Song").unwrap();
        let beta = texts.iter().position(|t| t == "Beta Song").unwrap();
        assert!(alpha < beta, "Alpha sort must render Alpha Song first");

        app.set_library_sort(LibraryTab::Tracks, SortKey::Date);
        let texts = run_frame(&mut app);
        assert!(has(&texts, "Recent"), "sort combo must show the new key");

        app.library.tracks.clear();
        let texts = run_frame(&mut app);
        assert!(
            has(&texts, "Nothing in your library yet."),
            "empty loaded tab must show the empty state: {texts:?}"
        );
    }

    #[test]
    fn library_playlists_renders_three_sections_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = test_app(&dir);
        app.view = View::Library(LibraryTab::Playlists);
        app.library.tab = LibraryTab::Playlists;
        app.library.loaded[3] = true;
        app.library.owned_ids.insert("owned".to_owned());
        app.library.playlists = vec![
            Playlist {
                uuid: "saved".to_owned(),
                title: "Saved List".to_owned(),
                playlist_type: Some("USER".to_owned()),
                ..Default::default()
            },
            Playlist {
                uuid: "tidal".to_owned(),
                title: "Tidal List".to_owned(),
                playlist_type: Some("TIDAL".to_owned()),
                ..Default::default()
            },
            Playlist {
                uuid: "owned".to_owned(),
                title: "Owned List".to_owned(),
                playlist_type: Some("USER".to_owned()),
                ..Default::default()
            },
        ];

        let texts = run_frame(&mut app);
        for expected in [
            "Yours",
            "Saved",
            "From Tidal",
            "Owned List",
            "Saved List",
            "Tidal List",
        ] {
            assert!(has(&texts, expected), "missing {expected:?} in {texts:?}");
        }
        let pos = |needle: &str| texts.iter().position(|t| t == needle).unwrap();
        assert!(pos("Yours") < pos("Owned List"));
        assert!(pos("Owned List") < pos("Saved"));
        assert!(pos("Saved") < pos("Saved List"));
        assert!(pos("Saved List") < pos("From Tidal"));
        assert!(pos("From Tidal") < pos("Tidal List"));
    }

    #[test]
    fn library_renders_loading_error_album_and_artist_states() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = test_app(&dir);

        app.view = View::Library(LibraryTab::Albums);
        app.library.tab = LibraryTab::Albums;
        app.library.loading[1] = true;
        let texts = run_frame(&mut app);
        assert!(has(&texts, "Loading…"), "{texts:?}");

        app.library.loading[1] = false;
        app.library.errors[1] = Some("Could not load your library.".to_owned());
        let texts = run_frame(&mut app);
        assert!(has(&texts, "Could not load your library."), "{texts:?}");
        assert!(has(&texts, "Retry"), "{texts:?}");

        app.library.errors[1] = None;
        app.library.loaded[1] = true;
        app.library.albums = vec![Album {
            id: 5,
            title: "Discovery".to_owned(),
            artist: Some(ArtistRef {
                id: None,
                name: "Daft Punk".to_owned(),
            }),
            ..Default::default()
        }];
        let texts = run_frame(&mut app);
        assert!(
            has(&texts, "Discovery") && has(&texts, "Daft Punk"),
            "{texts:?}"
        );

        app.view = View::Library(LibraryTab::Artists);
        app.library.tab = LibraryTab::Artists;
        app.library.loaded[2] = true;
        app.library.artists = vec![Artist {
            id: 8,
            name: "Justice".to_owned(),
            ..Default::default()
        }];
        let texts = run_frame(&mut app);
        assert!(has(&texts, "Justice"), "{texts:?}");
    }

    #[test]
    fn library_renders_inline_error_with_loaded_rows() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = test_app(&dir);
        app.view = View::Library(LibraryTab::Tracks);
        app.library.tab = LibraryTab::Tracks;
        app.library.loaded[0] = true;
        app.library.errors[0] = Some("Could not load your library.".to_owned());
        app.library.tracks = vec![Track {
            id: 1,
            title: "Still Visible".to_owned(),
            duration: 100,
            ..Default::default()
        }];
        app.library.favorite_track_ids = [1].into();

        let texts = run_frame(&mut app);
        assert!(has(&texts, "Still Visible"), "{texts:?}");
        assert!(has(&texts, "Could not load your library."), "{texts:?}");
        assert!(has(&texts, "Retry"), "{texts:?}");
    }
}
