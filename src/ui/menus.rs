//! Shared context menus for tracks, albums and playlists.
//!
//! Each `*_context_menu` function renders menu items into a caller-owned
//! popup (`Response::context_menu` / `Popup::menu`), closes it after an action
//! and reuses the Task 12 favorite/follow coordinator for heart toggles.
//! Every visible label comes from [`crate::i18n::strings`].

use eframe::egui::{self, RichText};

use crate::api::{Album, Playlist, PlaylistKind, Track};
use crate::app::{App, LibraryTab, View};
use crate::i18n;
use crate::ui::theme;
use crate::ui::toast::ToastLevel;

fn menu_item(ui: &mut egui::Ui, label: &str, enabled: bool) -> bool {
    ui.add_enabled(enabled, egui::Button::new(label)).clicked()
}

/// Credited artist identity for "Go to artist": only a real numeric id parsed
/// from `ArtistRef` counts. Display-name matches are never used because two
/// different artists can share a name and the opened profile is actionable
/// (Follow/Unfollow mutates that id).
fn track_artist_target(track: &Track) -> Option<(u64, String)> {
    track
        .artists
        .iter()
        .chain(track.artist.iter())
        .find_map(|artist| artist.artist_id().map(|id| (id, artist.name.clone())))
}

fn album_artist_target(album: &Album) -> Option<(u64, String)> {
    album
        .artist
        .as_ref()
        .and_then(|artist| artist.artist_id().map(|id| (id, artist.name.clone())))
}

/// Where the tracks of `album_id` currently stand for Play / Add to queue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AlbumTracksAccess {
    /// Tracks are loaded in `app.album_detail` and can be played/enqueued.
    Ready,
    /// The album is the current detail view and its requests are in flight.
    Loading,
    /// Tracks are not loaded for this album (another album or none is open).
    NotLoaded,
}

fn album_tracks_access(app: &App, album_id: u64) -> AlbumTracksAccess {
    let is_current = app.album_detail_matches(album_id) || app.view == View::Album(album_id);
    if !is_current {
        return AlbumTracksAccess::NotLoaded;
    }
    if !app.album_detail.tracks.is_empty() {
        AlbumTracksAccess::Ready
    } else if app.album_detail.loading {
        AlbumTracksAccess::Loading
    } else {
        AlbumTracksAccess::NotLoaded
    }
}

/// Track context menu: play, play next, enqueue, add to playlist, favorite
/// toggle, artist/album navigation, radio and copy link.
pub fn track_context_menu(ui: &mut egui::Ui, app: &mut App, track: &Track) {
    let s = i18n::strings(app.lang);
    let album_id = track.album_id().filter(|id| *id != 0);
    let artist_target = track_artist_target(track);
    let favorite_known = app.library.loaded[LibraryTab::Tracks.index()];
    let is_favorite = app.is_track_favorite(track.id);
    let is_downloaded = app.downloads.index.get(track.id).is_some();
    let share_url = track.share_url();

    if menu_item(ui, s.play, true) {
        app.play_now(std::slice::from_ref(track), 0, false);
        ui.close();
    }
    if menu_item(ui, s.play_next, true) {
        app.play_next_track(track);
        ui.close();
    }
    if menu_item(ui, s.add_to_queue, true) {
        app.enqueue_tracks(std::slice::from_ref(track));
        app.toast(ToastLevel::Success, s.toast_added_to_queue);
        ui.close();
    }
    if menu_item(ui, s.add_to_playlist, true) {
        // Consumed at frame start by the add-to-playlist picker modal.
        app.pending_add_to_playlist = Some(track.id);
        ui.close();
    }
    if is_downloaded {
        if menu_item(ui, s.remove_download, true) {
            // Destructive: opens the confirmation modal; the worker Remove
            // command is dispatched only from `App::confirm_remove_download`.
            app.request_remove_download(track.id, track.title.clone());
            ui.close();
        }
    } else if menu_item(ui, s.download, true) {
        // Signed-out clicks surface the localized login-required toast in App.
        app.download_tracks(std::slice::from_ref(track), track.album_id());
        ui.close();
    }
    ui.separator();
    if menu_item(
        ui,
        if is_favorite { s.unlike } else { s.like },
        favorite_known,
    ) {
        app.set_track_favorite(track.id, !is_favorite);
        ui.close();
    }
    if menu_item(ui, s.go_to_artist, artist_target.is_some()) {
        if let Some((id, name)) = artist_target {
            app.open_artist(id, name);
        }
        ui.close();
    }
    if menu_item(ui, s.go_to_album, album_id.is_some()) {
        if let Some(id) = album_id {
            app.open_album(id);
        }
        ui.close();
    }
    if menu_item(ui, s.start_radio, true) {
        app.start_radio_track(track.id);
        ui.close();
    }
    if menu_item(ui, s.copy_link, true) {
        ui.ctx().copy_text(share_url);
        app.toast(ToastLevel::Info, s.link_copied);
        ui.close();
    }
}

/// Album context menu: play/enqueue its tracks, favorite toggle, optional
/// artist navigation and copy link. Play/Add to queue use the loaded detail
/// tracks when this album is open; otherwise they open the album so its
/// tracks load (the item is disabled while that load is in flight).
pub fn album_context_menu(ui: &mut egui::Ui, app: &mut App, album: &Album) {
    let s = i18n::strings(app.lang);
    let access = album_tracks_access(app, album.id);
    let tracks_action_enabled = access != AlbumTracksAccess::Loading;
    let artist_target = album_artist_target(album);
    let favorite_known = app.library.loaded[LibraryTab::Albums.index()];
    let is_favorite = app.is_album_favorite(album.id);
    let share_url = album.share_url();

    if menu_item(ui, s.play, tracks_action_enabled) {
        match access {
            AlbumTracksAccess::Ready => {
                let tracks = app.album_detail.tracks.clone();
                app.play_now(&tracks, 0, false);
            }
            AlbumTracksAccess::NotLoaded => {
                // Loads the album detail; Play is one click away there.
                app.open_album(album.id);
            }
            AlbumTracksAccess::Loading => {}
        }
        ui.close();
    }
    if menu_item(ui, s.add_to_queue, tracks_action_enabled) {
        match access {
            AlbumTracksAccess::Ready => {
                let tracks = app.album_detail.tracks.clone();
                app.enqueue_tracks(&tracks);
                app.toast(ToastLevel::Success, s.toast_added_to_queue);
            }
            AlbumTracksAccess::NotLoaded => {
                app.open_album(album.id);
            }
            AlbumTracksAccess::Loading => {}
        }
        ui.close();
    }
    if menu_item(ui, s.download, tracks_action_enabled) {
        match access {
            AlbumTracksAccess::Ready => {
                let tracks = app.album_detail.tracks.clone();
                app.download_tracks(&tracks, Some(album.id));
            }
            AlbumTracksAccess::NotLoaded => {
                // Loads the album detail so Download is one click away there;
                // never enqueues a partial/unknown track list.
                app.open_album(album.id);
            }
            AlbumTracksAccess::Loading => {}
        }
        ui.close();
    }
    ui.separator();
    if menu_item(
        ui,
        if is_favorite { s.unlike } else { s.like },
        favorite_known,
    ) {
        app.set_album_favorite(album.id, !is_favorite);
        ui.close();
    }
    if menu_item(ui, s.go_to_artist, artist_target.is_some()) {
        if let Some((id, name)) = artist_target {
            app.open_artist(id, name);
        }
        ui.close();
    }
    if menu_item(ui, s.copy_link, true) {
        ui.ctx().copy_text(share_url);
        app.toast(ToastLevel::Info, s.link_copied);
        ui.close();
    }
}

/// Playlist context menu: Open (starts the detail load), Save/Unsave for
/// non-owned standard playlists (disabled until collection membership is
/// known), Rename/Delete for owned playlists (they open the confirmation
/// dialogs rendered by `ui::playlists::show_dialogs`) and Copy Tidal link for
/// non-mix playlists. Play/Shuffle live in the detail header because they need
/// the loaded track list; Mix playlists only offer Open.
pub fn playlist_context_menu(
    ui: &mut egui::Ui,
    app: &mut App,
    playlist: &Playlist,
    kind: PlaylistKind,
) {
    let s = i18n::strings(app.lang);
    // Search refuses to classify playlists before ownership is known (Task 13);
    // keep the menu's Open action consistent with that gate.
    let can_open = !(matches!(app.view, View::Search) && !app.library.owned_ids_loaded);
    if menu_item(ui, s.open, can_open) {
        if can_open {
            app.open_playlist(playlist.uuid.clone(), kind, playlist.title.clone());
        }
        ui.close();
    }
    let owned = kind == PlaylistKind::Yours || app.library.owned_ids.contains(&playlist.uuid);
    if kind == PlaylistKind::Mix {
        return;
    }
    if !owned {
        let saved = app
            .library
            .playlists
            .iter()
            .any(|candidate| candidate.uuid == playlist.uuid);
        let known = app.playlist_saved_known(&playlist.uuid);
        let label = if saved { s.unsave } else { s.save };
        if menu_item(ui, label, known) {
            app.set_playlist_saved(playlist.uuid.clone(), !saved);
            ui.close();
        }
    } else {
        ui.separator();
        if menu_item(ui, s.rename, true) {
            app.open_rename_playlist_dialog(&playlist.uuid, &playlist.title);
            ui.close();
        }
        if menu_item(ui, s.delete, true) {
            app.open_delete_playlist_dialog(&playlist.uuid, &playlist.title);
            ui.close();
        }
    }
    ui.separator();
    if menu_item(ui, s.copy_link, true) {
        ui.ctx().copy_text(format!(
            "https://tidal.com/browse/playlist/{}",
            playlist.uuid
        ));
        app.toast(ToastLevel::Info, s.link_copied);
        ui.close();
    }
}

/// `⋯` overflow button that opens [`album_context_menu`] in a popup (used by
/// the album detail header). Clicking the button or pressing Escape closes it.
pub fn album_overflow_button(ui: &mut egui::Ui, app: &mut App, album: &Album) {
    let s = i18n::strings(app.lang);
    let response = ui
        .add(
            egui::Button::new(
                RichText::new("⋯")
                    .font(theme::regular(16.0))
                    .color(theme::TEXT_SECONDARY),
            )
            .frame(false)
            .min_size(egui::Vec2::splat(32.0)),
        )
        .on_hover_text(s.more_actions);
    egui::Popup::menu(&response).show(|ui| album_context_menu(ui, app, album));
}

/// Renders the download-removal confirmation modal when open. Called once per
/// frame from `ui::show`. Confirming dispatches the destructive worker
/// `Remove` command; Cancel, Escape and outside clicks dismiss it without
/// sending anything.
pub fn show_remove_download_confirm(ctx: &egui::Context, app: &mut App) {
    let Some(pending) = app.downloads.pending_removal.clone() else {
        return;
    };
    let s = i18n::strings(app.lang);
    let mut confirm = false;
    let mut cancel = false;
    let modal =
        egui::Modal::new(egui::Id::unique("download_remove_confirm_modal")).show(ctx, |ui| {
            ui.set_width(380.0);
            ui.label(
                RichText::new(s.remove_download)
                    .font(theme::semibold(18.0))
                    .color(theme::TEXT),
            );
            ui.add_space(8.0);
            ui.add(
                egui::Label::new(
                    RichText::new(s.remove_download_confirm.replace("{title}", &pending.title))
                        .font(theme::regular(13.5))
                        .color(theme::TEXT_SECONDARY),
                )
                .wrap(),
            );
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                let confirm_button = egui::Button::new(
                    RichText::new(s.remove_download)
                        .font(theme::semibold(13.5))
                        .color(theme::TEXT),
                )
                .fill(theme::ERROR)
                .corner_radius(egui::CornerRadius::same(theme::RADIUS_SM));
                if ui.add(confirm_button).clicked() {
                    confirm = true;
                }
                let cancel_button = egui::Button::new(
                    RichText::new(s.common_cancel)
                        .font(theme::regular(13.5))
                        .color(theme::TEXT),
                )
                .fill(theme::SURFACE_ELEVATED);
                if ui.add(cancel_button).clicked() {
                    cancel = true;
                }
            });
        });
    if confirm {
        app.confirm_remove_download();
    } else if cancel || modal.should_close() {
        app.cancel_remove_download();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::{self, Event, Modifiers, PointerButton, Pos2, Shape};

    use crate::api::worker::WorkerCmd;
    use crate::api::{ApiEvent, ApiPayload, ApiRequest, ArtistRef, Playlist, Track};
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

    fn test_app(
        dir: &tempfile::TempDir,
    ) -> (
        App,
        tokio::sync::mpsc::UnboundedReceiver<WorkerCmd>,
        tokio::sync::mpsc::UnboundedSender<ApiEvent>,
    ) {
        let paths = Paths::at(
            dir.path().join("roaming").join(APP_DIR),
            dir.path().join("local").join(APP_DIR),
        );
        let (cmds, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (event_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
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
        (app, cmd_rx, event_tx)
    }

    fn screen_input() -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                Pos2::ZERO,
                egui::vec2(700.0, 800.0),
            )),
            ..Default::default()
        }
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

    fn run_menu_frame(
        ctx: &egui::Context,
        input: egui::RawInput,
        app: &mut App,
        draw: impl Fn(&mut egui::Ui, &mut App),
    ) -> egui::FullOutput {
        ctx.run_ui(input, |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                draw(ui, app);
            });
        })
    }

    /// Renders `draw`, locates `label` and performs a press + release click on
    /// it. Returns the release frame output so clipboard commands can be
    /// inspected.
    fn click_label(
        ctx: &egui::Context,
        app: &mut App,
        label: &str,
        draw: impl Fn(&mut egui::Ui, &mut App),
    ) -> egui::FullOutput {
        let output = run_menu_frame(ctx, screen_input(), app, &draw);
        let pos = text_center(&output, label)
            .unwrap_or_else(|| panic!("menu label {label:?} not rendered"));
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
            ..screen_input()
        };
        let output = run_menu_frame(ctx, press, app, &draw);
        output.drop_without_applying_deltas();

        let release = egui::RawInput {
            events: vec![Event::PointerButton {
                pos,
                button: PointerButton::Primary,
                pressed: false,
                modifiers: Modifiers::default(),
            }],
            ..screen_input()
        };
        run_menu_frame(ctx, release, app, &draw)
    }

    fn sample_track(id: u64) -> Track {
        Track {
            id,
            title: "Lanterns".to_owned(),
            duration: 200,
            artists: vec![ArtistRef {
                id: Some(77),
                name: "Band".to_owned(),
            }],
            album: Some(Album {
                id: 9,
                title: "Record".to_owned(),
                ..Album::default()
            }),
            ..Track::default()
        }
    }

    fn next_request(rx: &mut tokio::sync::mpsc::UnboundedReceiver<WorkerCmd>) -> (u64, ApiRequest) {
        match rx.try_recv() {
            Ok(WorkerCmd::Request { id, req }) => (id, req),
            other => panic!("expected worker request, got {other:?}"),
        }
    }

    #[test]
    fn track_menu_exposes_actions_and_wires_playlist_like_copy_and_queue() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx, _tx) = test_app(&dir);
        app.library.loaded[0] = true;
        app.library.artists.push(crate::api::Artist {
            id: 77,
            name: "Band".to_owned(),
            ..Default::default()
        });
        let track = sample_track(5);
        let ctx = egui::Context::default();

        let output = run_menu_frame(&ctx, screen_input(), &mut app, |ui, app| {
            track_context_menu(ui, app, &track);
        });
        let texts = rendered_texts(&output);
        for expected in [
            "Play",
            "Play next",
            "Add to queue",
            "Add to playlist…",
            "Like",
            "Go to artist",
            "Go to album",
            "Start radio",
            "Copy Tidal link",
        ] {
            assert!(
                texts.iter().any(|text| text == expected),
                "missing menu item {expected:?} in {texts:?}"
            );
        }
        output.drop_without_applying_deltas();

        // Add to playlist sets the pending track consumed by Task 16.
        let output = click_label(&ctx, &mut app, "Add to playlist…", |ui, app| {
            track_context_menu(ui, app, &track);
        });
        output.drop_without_applying_deltas();
        assert_eq!(app.pending_add_to_playlist, Some(5));

        // Like toggles through the favorite coordinator and queues the request.
        let output = click_label(&ctx, &mut app, "Like", |ui, app| {
            track_context_menu(ui, app, &track);
        });
        output.drop_without_applying_deltas();
        assert!(app.is_track_favorite(5));
        let (_id, req) = next_request(&mut cmd_rx);
        assert!(matches!(
            req,
            ApiRequest::SetFavoriteTrack {
                track_id: 5,
                favorite: true
            }
        ));
        // The dynamic label now offers Remove.
        let output = run_menu_frame(&ctx, screen_input(), &mut app, |ui, app| {
            track_context_menu(ui, app, &track);
        });
        assert!(rendered_texts(&output).iter().any(|text| text == "Remove"));
        output.drop_without_applying_deltas();

        // Copy link copies the Tidal URL and shows the localized info toast.
        let output = click_label(&ctx, &mut app, "Copy Tidal link", |ui, app| {
            track_context_menu(ui, app, &track);
        });
        assert!(output.platform_output.commands.iter().any(|cmd| matches!(
            cmd,
            egui::OutputCommand::CopyText(url) if url == "https://tidal.com/browse/track/5"
        )));
        output.drop_without_applying_deltas();
        assert_eq!(
            app.toasts.items.last().map(|t| (t.level, t.text.as_str())),
            Some((ToastLevel::Info, "Link copied"))
        );

        // Play next inserts into the queue; Add to queue appends and toasts.
        let output = click_label(&ctx, &mut app, "Play next", |ui, app| {
            track_context_menu(ui, app, &track);
        });
        output.drop_without_applying_deltas();
        assert_eq!(
            app.queue
                .playback_order()
                .iter()
                .map(|t| t.id)
                .collect::<Vec<_>>(),
            vec![5]
        );
        let output = click_label(&ctx, &mut app, "Add to queue", |ui, app| {
            track_context_menu(ui, app, &track);
        });
        output.drop_without_applying_deltas();
        assert_eq!(app.queue.len(), 2);
        assert_eq!(
            app.toasts.items.last().map(|t| t.text.as_str()),
            Some("Added to queue")
        );

        // Start radio dispatches RadioTrack.
        let output = click_label(&ctx, &mut app, "Start radio", |ui, app| {
            track_context_menu(ui, app, &track);
        });
        output.drop_without_applying_deltas();
        let (_id, req) = next_request(&mut cmd_rx);
        assert!(matches!(req, ApiRequest::RadioTrack { track_id: 5 }));

        // Go to artist resolves the name from followed artists and opens it.
        let output = click_label(&ctx, &mut app, "Go to artist", |ui, app| {
            track_context_menu(ui, app, &track);
        });
        output.drop_without_applying_deltas();
        assert_eq!(
            app.view,
            View::Artist {
                id: 77,
                name: "Band".to_owned()
            }
        );
    }

    #[test]
    fn track_menu_artist_and_like_items_disable_without_known_state() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx, _tx) = test_app(&dir);
        let mut track = sample_track(6);
        track.artists[0].id = None;
        let ctx = egui::Context::default();

        // Membership unknown: Like is disabled and never mutates.
        let output = click_label(&ctx, &mut app, "Like", |ui, app| {
            track_context_menu(ui, app, &track);
        });
        output.drop_without_applying_deltas();
        assert!(!app.is_track_favorite(6));
        assert!(cmd_rx.try_recv().is_err());

        // The credited artist has no id: Go to artist is disabled and never
        // resolves by display name.
        let output = click_label(&ctx, &mut app, "Go to artist", |ui, app| {
            track_context_menu(ui, app, &track);
        });
        output.drop_without_applying_deltas();
        assert_eq!(app.view, View::Home);
    }

    #[test]
    fn go_to_artist_uses_real_artist_id_and_never_display_name_ambiguity() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx, _tx) = test_app(&dir);
        app.library.artists.push(crate::api::Artist {
            id: 77,
            name: "Band".to_owned(),
            ..Default::default()
        });
        app.library.loaded[2] = true;
        let ctx = egui::Context::default();

        // 1. A same-name followed artist must not capture a track whose
        //    credited ArtistRef has no id.
        let mut anonymous_track = sample_track(30);
        anonymous_track.artists[0].id = None;
        let output = click_label(&ctx, &mut app, "Go to artist", |ui, app| {
            track_context_menu(ui, app, &anonymous_track);
        });
        output.drop_without_applying_deltas();
        assert_eq!(
            app.view,
            View::Home,
            "Go to artist must stay disabled without a real artist id, even with a same-name followed artist"
        );

        // 2. Same for album credits: a display-name match is never enough.
        let anonymous_album = Album {
            id: 9,
            title: "Record".to_owned(),
            artist: Some(ArtistRef {
                id: None,
                name: "Band".to_owned(),
            }),
            ..Album::default()
        };
        let output = click_label(&ctx, &mut app, "Go to artist", |ui, app| {
            album_context_menu(ui, app, &anonymous_album);
        });
        output.drop_without_applying_deltas();
        assert_eq!(
            app.view,
            View::Home,
            "album Go to artist must stay disabled when the album artist has no id"
        );

        // 3. A track with a real artist id opens exactly that id, even though
        //    followed artist 77 shares the same display name "Band".
        let mut identified_track = sample_track(31);
        identified_track.artists[0].id = Some(88);
        let output = click_label(&ctx, &mut app, "Go to artist", |ui, app| {
            track_context_menu(ui, app, &identified_track);
        });
        output.drop_without_applying_deltas();
        assert_eq!(
            app.view,
            View::Artist {
                id: 88,
                name: "Band".to_owned()
            },
            "Go to artist must open the credited artist id, not the same-name followed artist"
        );

        // 4. While viewing an artist named "Band", an album credited to id 89
        //    opens 89 (not the currently open 88). The anonymous track stays
        //    disabled and does not reload the open artist either.
        let _ = requests_since(&mut cmd_rx);
        let output = click_label(&ctx, &mut app, "Go to artist", |ui, app| {
            track_context_menu(ui, app, &anonymous_track);
        });
        output.drop_without_applying_deltas();
        assert_eq!(
            app.view,
            View::Artist {
                id: 88,
                name: "Band".to_owned()
            }
        );
        assert!(
            cmd_rx.try_recv().is_err(),
            "anonymous track menu must not reload the open same-name artist"
        );

        let identified_album = Album {
            id: 10,
            title: "Other Record".to_owned(),
            artist: Some(ArtistRef {
                id: Some(89),
                name: "Band".to_owned(),
            }),
            ..Album::default()
        };
        let output = click_label(&ctx, &mut app, "Go to artist", |ui, app| {
            album_context_menu(ui, app, &identified_album);
        });
        output.drop_without_applying_deltas();
        assert_eq!(
            app.view,
            View::Artist {
                id: 89,
                name: "Band".to_owned()
            },
            "album Go to artist must open the album artist id, not the same-name open artist"
        );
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

    #[test]
    fn album_menu_plays_loaded_tracks_or_opens_album_and_copies_link() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx, _tx) = test_app(&dir);
        app.library.loaded[1] = true;
        let album = Album {
            id: 9,
            title: "Record".to_owned(),
            artist: Some(ArtistRef {
                id: None,
                name: "Band".to_owned(),
            }),
            ..Album::default()
        };
        let ctx = egui::Context::default();

        // Without loaded tracks, Play opens the album so its tracks load.
        let output = click_label(&ctx, &mut app, "Play", |ui, app| {
            album_context_menu(ui, app, &album);
        });
        output.drop_without_applying_deltas();
        assert_eq!(app.view, View::Album(9));
        assert!(app.album_detail.loading);
        let mut ids = Vec::new();
        let mut album_req = None;
        let mut tracks_req = None;
        while let Ok(WorkerCmd::Request { id, req }) = cmd_rx.try_recv() {
            match req {
                ApiRequest::Album { id: 9 } => album_req = Some(id),
                ApiRequest::AlbumTracks { id: 9 } => tracks_req = Some(id),
                ApiRequest::FavoriteAlbums | ApiRequest::FavoriteTracks => {}
                other => panic!("unexpected request while opening album: {other:?}"),
            }
            ids.push(id);
        }
        assert!(album_req.is_some() && tracks_req.is_some());
        let track = Track {
            id: 31,
            title: "One".to_owned(),
            duration: 100,
            ..Track::default()
        };
        app.handle_api_event(ApiEvent::Response {
            id: album_req.unwrap(),
            session_generation: 1,
            result: Ok(ApiPayload::AlbumDetail {
                album: album.clone(),
                cover: None,
            }),
        });
        app.handle_api_event(ApiEvent::Response {
            id: tracks_req.unwrap(),
            session_generation: 1,
            result: Ok(ApiPayload::Tracks(vec![track.clone()])),
        });
        assert!(!app.album_detail.loading);

        // With loaded detail tracks, Play starts them directly.
        let output = click_label(&ctx, &mut app, "Play", |ui, app| {
            album_context_menu(ui, app, &album);
        });
        output.drop_without_applying_deltas();
        assert_eq!(app.queue.current().map(|t| t.id), Some(31));
        let (resolve_id, req) = next_request(&mut cmd_rx);
        assert!(matches!(
            req,
            ApiRequest::ResolveStream { track_id: 31, .. }
        ));
        app.pending.remove(&resolve_id);

        // Add to queue appends the loaded tracks and toasts.
        let output = click_label(&ctx, &mut app, "Add to queue", |ui, app| {
            album_context_menu(ui, app, &album);
        });
        output.drop_without_applying_deltas();
        assert_eq!(app.queue.len(), 2);
        assert_eq!(
            app.toasts.items.last().map(|t| t.text.as_str()),
            Some("Added to queue")
        );

        // Like goes through the album favorite coordinator.
        let output = click_label(&ctx, &mut app, "Like", |ui, app| {
            album_context_menu(ui, app, &album);
        });
        output.drop_without_applying_deltas();
        assert!(app.is_album_favorite(9));
        let mut queued = Vec::new();
        while let Ok(WorkerCmd::Request { req, .. }) = cmd_rx.try_recv() {
            queued.push(req);
        }
        assert!(
            queued.iter().any(|req| matches!(
                req,
                ApiRequest::SetFavoriteAlbum {
                    album_id: 9,
                    favorite: true
                }
            )),
            "expected album favorite request, got {queued:?}"
        );

        // Copy link copies the Tidal album URL and toasts.
        let output = click_label(&ctx, &mut app, "Copy Tidal link", |ui, app| {
            album_context_menu(ui, app, &album);
        });
        assert!(output.platform_output.commands.iter().any(|cmd| matches!(
            cmd,
            egui::OutputCommand::CopyText(url) if url == "https://tidal.com/browse/album/9"
        )));
        output.drop_without_applying_deltas();
        assert_eq!(
            app.toasts.items.last().map(|t| t.text.as_str()),
            Some("Link copied")
        );
    }

    #[test]
    fn playlist_menu_opens_saves_renames_deletes_and_copies_link() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx, _tx) = test_app(&dir);
        let ctx = egui::Context::default();
        let tidal = Playlist {
            uuid: "tidal-list".to_owned(),
            title: "Tidal List".to_owned(),
            playlist_type: Some("TIDAL".to_owned()),
            ..Playlist::default()
        };
        app.library.owned_ids_loaded = true;
        app.library.loaded[3] = true;
        app.library.loaded[0] = true;

        let output = run_menu_frame(&ctx, screen_input(), &mut app, |ui, app| {
            playlist_context_menu(ui, app, &tidal, PlaylistKind::Tidal);
        });
        let texts = rendered_texts(&output);
        for expected in ["Open", "Save", "Copy Tidal link"] {
            assert!(
                texts.iter().any(|text| text == expected),
                "missing playlist item {expected:?} in {texts:?}"
            );
        }
        assert!(!texts.iter().any(|text| text == "Rename"));
        assert!(!texts.iter().any(|text| text == "Delete"));
        assert!(!texts.iter().any(|text| text == "Play"));
        assert!(!texts.iter().any(|text| text == "Shuffle"));
        output.drop_without_applying_deltas();

        // Save dispatches SetPlaylistSaved for the non-owned playlist.
        let output = click_label(&ctx, &mut app, "Save", |ui, app| {
            playlist_context_menu(ui, app, &tidal, PlaylistKind::Tidal);
        });
        output.drop_without_applying_deltas();
        let (save_id, req) = next_request(&mut cmd_rx);
        assert!(matches!(
            req,
            ApiRequest::SetPlaylistSaved {
                uuid,
                saved: true
            } if uuid == "tidal-list"
        ));
        assert_eq!(app.view, View::Home);
        // Settle the save so the per-playlist pending guard allows the
        // opposite action next; Save Ok also starts a membership reload.
        app.handle_api_event(ApiEvent::Response {
            id: save_id,
            session_generation: 1,
            result: Ok(ApiPayload::Unit),
        });
        let _ = requests_since(&mut cmd_rx);

        // When the playlist is in the collection the menu offers Unsave.
        app.library.playlists.push(tidal.clone());
        let output = run_menu_frame(&ctx, screen_input(), &mut app, |ui, app| {
            playlist_context_menu(ui, app, &tidal, PlaylistKind::Tidal);
        });
        let texts = rendered_texts(&output);
        assert!(texts.iter().any(|text| text == "Unsave"), "{texts:?}");
        output.drop_without_applying_deltas();
        let output = click_label(&ctx, &mut app, "Unsave", |ui, app| {
            playlist_context_menu(ui, app, &tidal, PlaylistKind::Tidal);
        });
        output.drop_without_applying_deltas();
        let (_id, req) = next_request(&mut cmd_rx);
        assert!(matches!(
            req,
            ApiRequest::SetPlaylistSaved {
                uuid,
                saved: false
            } if uuid == "tidal-list"
        ));

        // Copy link copies the Tidal playlist URL and shows the info toast.
        let output = click_label(&ctx, &mut app, "Copy Tidal link", |ui, app| {
            playlist_context_menu(ui, app, &tidal, PlaylistKind::Tidal);
        });
        assert!(output.platform_output.commands.iter().any(|cmd| matches!(
            cmd,
            egui::OutputCommand::CopyText(url)
                if url == "https://tidal.com/browse/playlist/tidal-list"
        )));
        output.drop_without_applying_deltas();
        assert_eq!(
            app.toasts.items.last().map(|t| (t.level, t.text.as_str())),
            Some((ToastLevel::Info, "Link copied"))
        );

        // Open starts the playlist detail load (membership is already loaded).
        let output = click_label(&ctx, &mut app, "Open", |ui, app| {
            playlist_context_menu(ui, app, &tidal, PlaylistKind::Tidal);
        });
        output.drop_without_applying_deltas();
        assert_eq!(
            app.view,
            View::Playlist {
                uuid: "tidal-list".to_owned(),
                kind: PlaylistKind::Tidal,
                title: "Tidal List".to_owned()
            }
        );
        assert_eq!(app.playlist_detail.uuid, "tidal-list");
        let queued = requests_since(&mut cmd_rx);
        assert!(queued.iter().any(|(_, req)| matches!(
            req,
            ApiRequest::Playlist { uuid } if uuid == "tidal-list"
        )));
        assert!(queued.iter().any(|(_, req)| matches!(
            req,
            ApiRequest::PlaylistTracks { uuid, next: None } if uuid == "tidal-list"
        )));

        // Owned playlists expose Rename/Delete (which open confirmation
        // dialogs) and Copy link, but no Save.
        app.view = View::Home;
        app.library.owned_ids.insert("owned".to_owned());
        let owned = Playlist {
            uuid: "owned".to_owned(),
            title: "Mine".to_owned(),
            playlist_type: Some("USER".to_owned()),
            ..Playlist::default()
        };
        let output = run_menu_frame(&ctx, screen_input(), &mut app, |ui, app| {
            playlist_context_menu(ui, app, &owned, PlaylistKind::Yours);
        });
        let texts = rendered_texts(&output);
        for expected in ["Open", "Rename", "Delete", "Copy Tidal link"] {
            assert!(
                texts.iter().any(|text| text == expected),
                "missing owned playlist item {expected:?} in {texts:?}"
            );
        }
        assert!(!texts.iter().any(|text| text == "Save"));
        output.drop_without_applying_deltas();
        let output = click_label(&ctx, &mut app, "Rename", |ui, app| {
            playlist_context_menu(ui, app, &owned, PlaylistKind::Yours);
        });
        output.drop_without_applying_deltas();
        let dialog = app
            .playlist_dialogs
            .rename
            .clone()
            .expect("Rename must open the dialog");
        assert_eq!(dialog.uuid, "owned");
        assert_eq!(dialog.name, "Mine");
        app.close_rename_playlist_dialog();
        let output = click_label(&ctx, &mut app, "Delete", |ui, app| {
            playlist_context_menu(ui, app, &owned, PlaylistKind::Yours);
        });
        output.drop_without_applying_deltas();
        let dialog = app
            .playlist_dialogs
            .delete
            .clone()
            .expect("Delete must open the confirmation dialog");
        assert_eq!(dialog.uuid, "owned");
        assert_eq!(app.view, View::Home);
        assert!(
            requests_since(&mut cmd_rx).is_empty(),
            "opening the rename/delete dialogs must not dispatch mutations yet"
        );

        // Mix playlists only offer Open (no Save/Rename/Delete/Copy link).
        let mix = Playlist {
            uuid: "mix-1".to_owned(),
            title: "Mix".to_owned(),
            playlist_type: Some("MIX".to_owned()),
            ..Playlist::default()
        };
        app.view = View::Home;
        let output = run_menu_frame(&ctx, screen_input(), &mut app, |ui, app| {
            playlist_context_menu(ui, app, &mix, PlaylistKind::Mix);
        });
        let texts = rendered_texts(&output);
        assert!(texts.iter().any(|text| text == "Open"), "{texts:?}");
        for hidden in ["Save", "Rename", "Delete", "Copy Tidal link"] {
            assert!(
                !texts.iter().any(|text| text == hidden),
                "Mix menu must not offer {hidden:?}: {texts:?}"
            );
        }
        output.drop_without_applying_deltas();

        // In Search, Open stays disabled until playlist ownership is known.
        app.view = View::Search;
        app.library.owned_ids_loaded = false;
        let output = click_label(&ctx, &mut app, "Open", |ui, app| {
            playlist_context_menu(ui, app, &tidal, PlaylistKind::Tidal);
        });
        output.drop_without_applying_deltas();
        assert_eq!(app.view, View::Search);
    }

    fn install_fake_download_worker(
        app: &mut App,
    ) -> tokio::sync::mpsc::UnboundedReceiver<crate::downloads::worker::DownloadCmd> {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        app.downloads.handle = Some(crate::downloads::worker::DownloadHandle { cmds: tx });
        rx
    }

    fn sample_download_entry(
        root: &std::path::Path,
        track_id: u64,
    ) -> crate::downloads::store::DownloadEntry {
        crate::downloads::store::DownloadEntry {
            track_id,
            root: root.to_path_buf(),
            rel_path: std::path::PathBuf::from(format!(
                "Band/Record/{track_id:02} - Lanterns.flac"
            )),
            title: "Lanterns".to_owned(),
            artists: "Band".to_owned(),
            album: "Record".to_owned(),
            album_id: Some(9),
            cover: None,
            duration: 200,
            codec: crate::api::StreamCodec::Flac,
            bit_depth: Some(24),
            sample_rate: Some(96_000),
            bytes: 42,
            downloaded_at: "2026-12-22T00:00:00+00:00".to_owned(),
            file_identity: None,
        }
    }

    #[test]
    fn track_menu_download_and_remove_download_send_worker_commands() {
        use crate::downloads::worker::DownloadCmd;

        let dir = tempfile::tempdir().unwrap();
        let (mut app, _cmd_rx, _tx) = test_app(&dir);
        let mut dl_rx = install_fake_download_worker(&mut app);
        let track = sample_track(5);
        let ctx = egui::Context::default();

        let output = run_menu_frame(&ctx, screen_input(), &mut app, |ui, app| {
            track_context_menu(ui, app, &track);
        });
        let texts = rendered_texts(&output);
        assert!(texts.iter().any(|text| text == "Download"), "{texts:?}");
        assert!(
            !texts.iter().any(|text| text == "Remove download"),
            "{texts:?}"
        );
        output.drop_without_applying_deltas();

        let output = click_label(&ctx, &mut app, "Download", |ui, app| {
            track_context_menu(ui, app, &track);
        });
        output.drop_without_applying_deltas();
        match dl_rx.try_recv().expect("EnqueueTracks command") {
            DownloadCmd::EnqueueTracks { tracks, album_id } => {
                assert_eq!(tracks.iter().map(|t| t.id).collect::<Vec<_>>(), vec![5]);
                assert_eq!(album_id, Some(9));
                assert_eq!(tracks[0].title, "Lanterns");
            }
            other => panic!("expected EnqueueTracks, got {other:?}"),
        }
        assert_eq!(
            app.toasts.items.last().map(|t| t.text.as_str()),
            Some("Download started")
        );

        // Once the track is in the downloads index the menu offers removal.
        app.downloads
            .index
            .insert(sample_download_entry(dir.path(), 5));
        let output = run_menu_frame(&ctx, screen_input(), &mut app, |ui, app| {
            track_context_menu(ui, app, &track);
        });
        let texts = rendered_texts(&output);
        assert!(
            texts.iter().any(|text| text == "Remove download"),
            "{texts:?}"
        );
        assert!(!texts.iter().any(|text| text == "Download"), "{texts:?}");
        output.drop_without_applying_deltas();

        let output = click_label(&ctx, &mut app, "Remove download", |ui, app| {
            track_context_menu(ui, app, &track);
        });
        output.drop_without_applying_deltas();
        // Destructive removal requires confirmation: the menu only opens the
        // confirmation state and dispatches nothing yet.
        let pending = app
            .downloads
            .pending_removal
            .clone()
            .expect("Remove download must open the confirmation");
        assert_eq!(pending.track_id, 5);
        assert_eq!(pending.title, "Lanterns");
        assert!(
            dl_rx.try_recv().is_err(),
            "Remove command must not be sent before confirmation"
        );
    }

    #[test]
    fn remove_download_confirmation_modal_confirm_cancel_and_escape() {
        use crate::downloads::worker::DownloadCmd;
        use eframe::egui::{Event, Key, Modifiers};

        let dir = tempfile::tempdir().unwrap();
        let (mut app, _cmd_rx, _tx) = test_app(&dir);
        let mut dl_rx = install_fake_download_worker(&mut app);
        app.downloads
            .index
            .insert(sample_download_entry(dir.path(), 5));
        app.request_remove_download(5, "Lanterns");
        let ctx = egui::Context::default();
        let run_modal =
            |ctx: &egui::Context, input: egui::RawInput, app: &mut App| -> egui::FullOutput {
                ctx.run_ui(input, |ui| {
                    show_remove_download_confirm(ui.ctx(), app);
                })
            };
        let click_modal = |ctx: &egui::Context, app: &mut App, label: &str| -> egui::FullOutput {
            let output = run_modal(ctx, screen_input(), app);
            // Use the last matching text: the modal heading and its confirm
            // button share the localized "Remove download" copy, and the
            // button is painted after the heading.
            fn last_text_center(output: &egui::FullOutput, needle: &str) -> Option<Pos2> {
                fn walk(shape: &Shape, needle: &str, out: &mut Option<Pos2>) {
                    match shape {
                        Shape::Text(text) => {
                            if text.galley.text() == needle {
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
            let pos = last_text_center(&output, label)
                .unwrap_or_else(|| panic!("modal label {label:?} not rendered"));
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
                ..screen_input()
            };
            run_modal(ctx, press, app).drop_without_applying_deltas();
            let release = egui::RawInput {
                events: vec![Event::PointerButton {
                    pos,
                    button: PointerButton::Primary,
                    pressed: false,
                    modifiers: Modifiers::default(),
                }],
                ..screen_input()
            };
            run_modal(ctx, release, app)
        };

        // A newly created modal Area is invisible on its first frame: prime it.
        run_modal(&ctx, screen_input(), &mut app).drop_without_applying_deltas();
        let output = run_modal(&ctx, screen_input(), &mut app);
        let texts = rendered_texts(&output);
        assert!(
            texts
                .iter()
                .any(|text| text.contains("Lanterns") && text.contains("Remove the download")),
            "confirmation copy with the track title expected: {texts:?}"
        );
        for expected in ["Remove download", "Cancel"] {
            assert!(
                texts.iter().any(|text| text == expected),
                "missing {expected:?} in {texts:?}"
            );
        }
        output.drop_without_applying_deltas();
        assert!(
            dl_rx.try_recv().is_err(),
            "modal must not dispatch Remove before confirming"
        );

        // Cancel dismisses the modal without dispatching Remove.
        let output = click_modal(&ctx, &mut app, "Cancel");
        output.drop_without_applying_deltas();
        assert!(app.downloads.pending_removal.is_none());
        assert!(dl_rx.try_recv().is_err(), "Cancel must not dispatch Remove");

        // Escape dismisses the modal without dispatching Remove.
        app.request_remove_download(5, "Lanterns");
        run_modal(&ctx, screen_input(), &mut app).drop_without_applying_deltas();
        run_modal(&ctx, screen_input(), &mut app).drop_without_applying_deltas();
        let escape = egui::RawInput {
            events: vec![Event::Key {
                key: Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::default(),
            }],
            ..screen_input()
        };
        let output = run_modal(&ctx, escape, &mut app);
        output.drop_without_applying_deltas();
        assert!(
            app.downloads.pending_removal.is_none(),
            "Escape must dismiss the confirmation"
        );
        assert!(dl_rx.try_recv().is_err(), "Escape must not dispatch Remove");

        // Confirm clears the modal and dispatches exactly one Remove command.
        app.request_remove_download(5, "Lanterns");
        run_modal(&ctx, screen_input(), &mut app).drop_without_applying_deltas();
        run_modal(&ctx, screen_input(), &mut app).drop_without_applying_deltas();
        let output = click_modal(&ctx, &mut app, "Remove download");
        output.drop_without_applying_deltas();
        assert!(app.downloads.pending_removal.is_none());
        assert!(matches!(
            dl_rx.try_recv(),
            Ok(DownloadCmd::Remove { track_id: 5 })
        ));
        assert!(dl_rx.try_recv().is_err());
    }

    #[test]
    fn album_menu_download_uses_loaded_tracks_or_opens_album() {
        use crate::app::AlbumDetailState;
        use crate::downloads::worker::DownloadCmd;

        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx, _tx) = test_app(&dir);
        let mut dl_rx = install_fake_download_worker(&mut app);
        app.library.loaded[1] = true;
        let album = Album {
            id: 9,
            title: "Record".to_owned(),
            artist: Some(ArtistRef {
                id: None,
                name: "Band".to_owned(),
            }),
            ..Album::default()
        };
        let ctx = egui::Context::default();

        // Tracks not loaded: Download opens the album (no partial enqueue).
        let output = click_label(&ctx, &mut app, "Download", |ui, app| {
            album_context_menu(ui, app, &album);
        });
        output.drop_without_applying_deltas();
        assert_eq!(app.view, View::Album(9));
        assert!(dl_rx.try_recv().is_err());
        let _ = requests_since(&mut cmd_rx);

        // Loaded detail tracks: Download enqueues them all with the album id.
        app.album_detail_id = 9;
        app.album_detail = AlbumDetailState {
            album: Some(album.clone()),
            tracks: vec![sample_track(5), sample_track(6)],
            loading: false,
            ..AlbumDetailState::default()
        };
        let output = click_label(&ctx, &mut app, "Download", |ui, app| {
            album_context_menu(ui, app, &album);
        });
        output.drop_without_applying_deltas();
        match dl_rx.try_recv().expect("album EnqueueTracks command") {
            DownloadCmd::EnqueueTracks { tracks, album_id } => {
                assert_eq!(tracks.iter().map(|t| t.id).collect::<Vec<_>>(), vec![5, 6]);
                assert_eq!(album_id, Some(9));
            }
            other => panic!("expected EnqueueTracks, got {other:?}"),
        }
    }
}
