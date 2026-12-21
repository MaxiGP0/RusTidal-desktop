//! Add-to-playlist picker modal.
//!
//! Opened when `app.pending_add_to_playlist` is consumed at frame start (the
//! track context menu sets it). Lists owned playlists from the shared Library
//! snapshot, lets the user add the track to one of them or create a new
//! playlist and add the track in one step. Every visible label comes from
//! [`crate::i18n::strings`].

use eframe::egui::{self, CornerRadius, RichText, Stroke};

use crate::app::{App, LibraryTab};
use crate::i18n::{self, Strings};
use crate::ui::theme;

/// Consumes `pending_add_to_playlist` and renders the picker modal when open.
pub fn show(ctx: &egui::Context, app: &mut App) {
    app.consume_pending_add_to_playlist();
    if !app.playlist_picker.open {
        return;
    }
    // Guarded loader: dispatches UserPlaylists + OwnedPlaylistIds only when
    // the Playlists membership is neither loaded, loading nor failed.
    app.ensure_membership_loaded(LibraryTab::Playlists);
    let s = i18n::strings(app.lang);
    let mut close_requested = false;
    let modal = egui::Modal::new(egui::Id::unique("playlist_picker_modal")).show(ctx, |ui| {
        ui.set_width(420.0);
        ui.label(
            RichText::new(s.picker_title)
                .font(theme::semibold(18.0))
                .color(theme::TEXT),
        );
        ui.add_space(10.0);
        picker_body(ui, app, s);
        ui.add_space(10.0);
        ui.separator();
        ui.add_space(6.0);
        ui.label(
            RichText::new(s.picker_new_playlist)
                .font(theme::regular(12.5))
                .color(theme::TEXT_SECONDARY),
        );
        let busy = app.playlist_picker.busy;
        let response = ui.add_enabled(
            !busy,
            egui::TextEdit::singleline(&mut app.playlist_picker.new_name)
                .hint_text(s.playlist_name)
                .desired_width(f32::INFINITY),
        );
        let enter = response.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter));
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            let valid = !busy && !app.playlist_picker.new_name.trim().is_empty();
            let text = RichText::new(s.picker_create_add)
                .font(theme::semibold(13.5))
                .color(if valid {
                    theme::BG
                } else {
                    theme::TEXT_SECONDARY
                });
            let create = ui.add_enabled(
                valid,
                egui::Button::new(text)
                    .fill(if valid { theme::ACCENT } else { theme::SURFACE })
                    .corner_radius(CornerRadius::same(theme::RADIUS_SM)),
            );
            if create.clicked() || (enter && valid) {
                let name = app.playlist_picker.new_name.clone();
                if let Some(track_id) = app.playlist_picker.track_id {
                    // Closes the picker on request; the add outcome arrives
                    // as a toast once the new playlist is created.
                    app.create_playlist(name, Some(track_id));
                }
            }
            if ui
                .add(
                    egui::Button::new(
                        RichText::new(s.common_cancel)
                            .font(theme::regular(13.5))
                            .color(theme::TEXT),
                    )
                    .fill(theme::SURFACE_ELEVATED),
                )
                .clicked()
            {
                close_requested = true;
            }
        });
    });
    if modal.should_close() {
        close_requested = true;
    }
    if close_requested {
        app.close_playlist_picker();
    }
}

fn picker_body(ui: &mut egui::Ui, app: &mut App, s: &'static Strings) {
    let index = LibraryTab::Playlists.index();
    let loaded = app.library.loaded[index];
    let loading = app.library.loading[index];
    let error = app.library.errors[index].clone();

    if loading && !loaded {
        ui.horizontal(|ui| {
            ui.spinner();
            ui.label(
                RichText::new(s.common_loading)
                    .font(theme::regular(13.0))
                    .color(theme::TEXT_SECONDARY),
            );
        });
        return;
    }
    if !loaded {
        if let Some(message) = error {
            picker_error(ui, app, &message, s);
        } else {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(
                    RichText::new(s.common_loading)
                        .font(theme::regular(13.0))
                        .color(theme::TEXT_SECONDARY),
                );
            });
        }
        return;
    }
    if let Some(message) = error {
        picker_error(ui, app, &message, s);
        ui.add_space(8.0);
    }

    let mut owned: Vec<(String, String)> = app
        .library
        .playlists
        .iter()
        .filter(|playlist| app.library.owned_ids.contains(&playlist.uuid))
        .map(|playlist| {
            let title = if playlist.title.trim().is_empty() {
                s.playlist_untitled.to_owned()
            } else {
                playlist.title.clone()
            };
            (playlist.uuid.clone(), title)
        })
        .collect();
    // Owned ids missing from the collection still appear so the user can add
    // to every owned playlist.
    for id in &app.library.owned_ids {
        if !owned.iter().any(|(uuid, _)| uuid == id) {
            owned.push((id.clone(), s.playlist_untitled.to_owned()));
        }
    }
    if owned.is_empty() {
        ui.label(
            RichText::new(s.picker_empty)
                .font(theme::regular(13.5))
                .color(theme::TEXT_SECONDARY),
        );
        return;
    }
    egui::ScrollArea::vertical()
        .max_height(220.0)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            for (uuid, title) in owned {
                let button = egui::Button::new(
                    RichText::new(title)
                        .font(theme::regular(13.5))
                        .color(theme::TEXT),
                )
                .fill(theme::SURFACE_ELEVATED)
                .stroke(Stroke::new(1.0, theme::SURFACE_ELEVATED))
                .corner_radius(CornerRadius::same(theme::RADIUS_SM))
                .min_size(egui::vec2(ui.available_width(), 34.0));
                let response = ui.add_enabled(!app.playlist_picker.busy, button);
                if response.clicked()
                    && let Some(track_id) = app.playlist_picker.track_id
                {
                    // Closes the picker and keeps `busy` until the add settles.
                    app.add_track_to_playlist(uuid, track_id);
                }
            }
        });
}

fn picker_error(ui: &mut egui::Ui, app: &mut App, message: &str, s: &'static Strings) {
    ui.horizontal_wrapped(|ui| {
        ui.label(
            RichText::new(message)
                .font(theme::regular(13.0))
                .color(theme::ERROR),
        );
        let retry = egui::Button::new(
            RichText::new(s.common_retry)
                .font(theme::regular(12.5))
                .color(theme::TEXT),
        )
        .fill(theme::SURFACE);
        if ui.add(retry).clicked() {
            app.retry_library_tab(LibraryTab::Playlists);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::{Event, Key, Modifiers, PointerButton, Pos2, Rect, Shape};

    use crate::api::worker::WorkerCmd;
    use crate::api::{ApiError, ApiEvent, ApiPayload, ApiRequest, Playlist};
    use crate::app::{LoginUiState, View};
    use crate::config::{APP_DIR, Config, ConfigWriter, Paths};
    use crate::i18n::Language;
    use crate::ui::toast::ToastLevel;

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

    fn requests_since(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<WorkerCmd>,
    ) -> Vec<(u64, ApiRequest)> {
        let mut out = Vec::new();
        while let Ok(WorkerCmd::Request { id, req }) = rx.try_recv() {
            out.push((id, req));
        }
        out
    }

    fn respond_ok(app: &mut App, id: u64, payload: ApiPayload) {
        app.handle_api_event(ApiEvent::Response {
            id,
            session_generation: 1,
            result: Ok(payload),
        });
    }

    fn respond_err(app: &mut App, id: u64, error: ApiError) {
        app.handle_api_event(ApiEvent::Response {
            id,
            session_generation: 1,
            result: Err(error),
        });
    }

    fn screen_input(events: Vec<Event>) -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(900.0, 700.0))),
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

    fn run_picker_frame(
        ctx: &egui::Context,
        input: egui::RawInput,
        app: &mut App,
    ) -> egui::FullOutput {
        ctx.run_ui(input, |ui| {
            let ctx = ui.ctx().clone();
            show(&ctx, app);
        })
    }

    fn click_label(ctx: &egui::Context, app: &mut App, label: &str) -> egui::FullOutput {
        let output = run_picker_frame(ctx, screen_input(vec![]), app);
        let pos = text_center(&output, label).unwrap_or_else(|| {
            panic!(
                "label {label:?} not rendered; texts: {:?}",
                rendered_texts(&output)
            )
        });
        output.drop_without_applying_deltas();
        let press = screen_input(vec![
            Event::PointerMoved(pos),
            Event::PointerButton {
                pos,
                button: PointerButton::Primary,
                pressed: true,
                modifiers: Modifiers::default(),
            },
        ]);
        run_picker_frame(ctx, press, app).drop_without_applying_deltas();
        let release = screen_input(vec![Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed: false,
            modifiers: Modifiers::default(),
        }]);
        run_picker_frame(ctx, release, app)
    }

    fn playlist(uuid: &str, title: &str, kind: &str) -> Playlist {
        Playlist {
            uuid: uuid.to_owned(),
            title: title.to_owned(),
            playlist_type: Some(kind.to_owned()),
            ..Playlist::default()
        }
    }

    fn loaded_library(app: &mut App, playlists: Vec<Playlist>, owned: &[&str]) {
        app.library.playlists = playlists;
        app.library.owned_ids = owned.iter().map(|id| (*id).to_owned()).collect();
        app.library.owned_ids_loaded = true;
        app.library.loaded[LibraryTab::Playlists.index()] = true;
    }

    #[test]
    fn picker_consumes_pending_loads_membership_lists_owned_and_adds() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app(&dir);
        let ctx = egui::Context::default();
        app.pending_add_to_playlist = Some(42);

        // First frame consumes the pending track and registers the new modal
        // Area (invisible on its first frame); the second frame paints it.
        run_picker_frame(&ctx, screen_input(vec![]), &mut app).drop_without_applying_deltas();
        assert!(app.playlist_picker.open, "pending track opens the picker");
        assert_eq!(app.playlist_picker.track_id, Some(42));
        assert!(
            app.pending_add_to_playlist.is_none(),
            "pending is consumed once"
        );

        // Untouched library triggers exactly UserPlaylists + OwnedPlaylistIds once.
        let reqs = requests_since(&mut cmd_rx);
        assert_eq!(reqs.len(), 2, "unexpected requests: {reqs:?}");
        let playlists_id = reqs
            .iter()
            .find(|(_, req)| matches!(req, ApiRequest::UserPlaylists))
            .map(|(id, _)| *id)
            .expect("UserPlaylists must be dispatched");
        let owned_id = reqs
            .iter()
            .find(|(_, req)| matches!(req, ApiRequest::OwnedPlaylistIds))
            .map(|(id, _)| *id)
            .expect("OwnedPlaylistIds must be dispatched");

        // Visible loading state; no duplicate requests while loading.
        let output = run_picker_frame(&ctx, screen_input(vec![]), &mut app);
        let texts = rendered_texts(&output);
        output.drop_without_applying_deltas();
        assert!(has(&texts, "Add to playlist"), "{texts:?}");
        assert!(has(&texts, "Loading…"), "{texts:?}");
        assert!(requests_since(&mut cmd_rx).is_empty());

        respond_ok(
            &mut app,
            playlists_id,
            ApiPayload::Playlists(vec![
                playlist("p1", "My List", "USER"),
                playlist("p2", "Saved List", "USER"),
                playlist("m1", "Mix One", "MIX"),
            ]),
        );
        respond_ok(
            &mut app,
            owned_id,
            ApiPayload::OwnedPlaylistIds(["p1".to_owned(), "p3".to_owned()].into_iter().collect()),
        );

        let output = run_picker_frame(&ctx, screen_input(vec![]), &mut app);
        let texts = rendered_texts(&output);
        output.drop_without_applying_deltas();
        for expected in [
            "Add to playlist",
            "My List",
            "Untitled playlist",
            "New playlist…",
            "Create & add",
            "Cancel",
        ] {
            assert!(has(&texts, expected), "missing {expected:?} in {texts:?}");
        }
        assert!(
            !has(&texts, "Saved List"),
            "non-owned playlists are not listed: {texts:?}"
        );
        assert!(
            !has(&texts, "Mix One"),
            "non-owned mixes are not listed: {texts:?}"
        );

        // Clicking an owned row adds the track, closes the picker and sets busy.
        let output = click_label(&ctx, &mut app, "My List");
        output.drop_without_applying_deltas();
        assert!(!app.playlist_picker.open, "picker closes on request");
        assert!(app.playlist_picker.busy, "busy until the add settles");
        let reqs = requests_since(&mut cmd_rx);
        let add_id = reqs
            .iter()
            .find_map(|(id, req)| match req {
                ApiRequest::AddToPlaylist { uuid, track_id: 42 } if uuid == "p1" => Some(*id),
                _ => None,
            })
            .unwrap_or_else(|| panic!("expected AddToPlaylist for p1/42, got {reqs:?}"));
        let output = run_picker_frame(&ctx, screen_input(vec![]), &mut app);
        let texts = rendered_texts(&output);
        output.drop_without_applying_deltas();
        assert!(
            !has(&texts, "Add to playlist"),
            "closed picker renders no modal"
        );

        respond_ok(
            &mut app,
            add_id,
            ApiPayload::AddOutcome(crate::api::AddOutcome::Added {
                item_id: "item-1".to_owned(),
            }),
        );
        assert!(!app.playlist_picker.busy);
        assert_eq!(
            app.toasts.items.last().map(|t| (t.level, t.text.as_str())),
            Some((ToastLevel::Success, "Added to playlist"))
        );
    }

    #[test]
    fn picker_create_add_cancel_escape_empty_and_error_retry() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app(&dir);
        let ctx = egui::Context::default();
        loaded_library(&mut app, vec![playlist("p1", "My List", "USER")], &["p1"]);

        // Create & add closes the picker and dispatches CreatePlaylist.
        app.pending_add_to_playlist = Some(7);
        run_picker_frame(&ctx, screen_input(vec![]), &mut app).drop_without_applying_deltas();
        assert!(requests_since(&mut cmd_rx).is_empty());
        app.playlist_picker.new_name = "Fresh Mix".to_owned();
        let output = click_label(&ctx, &mut app, "Create & add");
        output.drop_without_applying_deltas();
        assert!(!app.playlist_picker.open);
        assert!(app.playlist_picker.busy);
        let reqs = requests_since(&mut cmd_rx);
        let create_id = reqs
            .iter()
            .find_map(|(id, req)| match req {
                ApiRequest::CreatePlaylist { name } if name == "Fresh Mix" => Some(*id),
                _ => None,
            })
            .unwrap_or_else(|| panic!("expected CreatePlaylist, got {reqs:?}"));
        let output = run_picker_frame(&ctx, screen_input(vec![]), &mut app);
        let texts = rendered_texts(&output);
        output.drop_without_applying_deltas();
        assert!(
            !has(&texts, "Add to playlist"),
            "closed picker renders no modal"
        );

        // Definite rejection: toast, busy settled, picker stays closed.
        respond_err(
            &mut app,
            create_id,
            ApiError::Api {
                status: 400,
                message: "bad request".to_owned(),
            },
        );
        assert!(!app.playlist_picker.busy);
        assert!(!app.playlist_picker.open);
        assert_eq!(
            app.toasts.items.last().map(|t| t.text.as_str()),
            Some("Could not create the playlist.")
        );

        // Reopen through a new pending track; Cancel closes without requests.
        app.pending_add_to_playlist = Some(8);
        run_picker_frame(&ctx, screen_input(vec![]), &mut app).drop_without_applying_deltas();
        assert!(app.playlist_picker.open);
        assert_eq!(app.playlist_picker.track_id, Some(8));
        assert!(!app.playlist_picker.busy);
        let output = click_label(&ctx, &mut app, "Cancel");
        output.drop_without_applying_deltas();
        assert!(!app.playlist_picker.open);
        assert!(app.playlist_picker.new_name.is_empty());
        assert!(requests_since(&mut cmd_rx).is_empty());

        // Escape closes the open picker too.
        app.pending_add_to_playlist = Some(9);
        run_picker_frame(&ctx, screen_input(vec![]), &mut app).drop_without_applying_deltas();
        assert!(app.playlist_picker.open);
        let esc = screen_input(vec![Event::Key {
            key: Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::default(),
        }]);
        run_picker_frame(&ctx, esc, &mut app).drop_without_applying_deltas();
        assert!(!app.playlist_picker.open, "Escape must close the picker");

        // Empty owned list shows the localized empty message.
        let dir_empty = tempfile::tempdir().unwrap();
        let (mut app_empty, _rx) = test_app(&dir_empty);
        loaded_library(
            &mut app_empty,
            vec![playlist("p2", "Saved List", "USER")],
            &[],
        );
        app_empty.pending_add_to_playlist = Some(1);
        run_picker_frame(&ctx, screen_input(vec![]), &mut app_empty).drop_without_applying_deltas();
        let output = run_picker_frame(&ctx, screen_input(vec![]), &mut app_empty);
        let texts = rendered_texts(&output);
        output.drop_without_applying_deltas();
        assert!(
            has(&texts, "You don't have any playlists yet."),
            "{texts:?}"
        );

        // Failed membership load shows the error + Retry; Retry re-dispatches.
        let dir_err = tempfile::tempdir().unwrap();
        let (mut app_err, mut rx_err) = test_app(&dir_err);
        app_err.library.errors[LibraryTab::Playlists.index()] =
            Some("Could not load your library.".to_owned());
        app_err.pending_add_to_playlist = Some(5);
        run_picker_frame(&ctx, screen_input(vec![]), &mut app_err).drop_without_applying_deltas();
        let output = run_picker_frame(&ctx, screen_input(vec![]), &mut app_err);
        let texts = rendered_texts(&output);
        output.drop_without_applying_deltas();
        assert!(has(&texts, "Could not load your library."), "{texts:?}");
        assert!(has(&texts, "Retry"), "{texts:?}");
        let output = click_label(&ctx, &mut app_err, "Retry");
        output.drop_without_applying_deltas();
        let reqs = requests_since(&mut rx_err);
        assert!(
            reqs.iter()
                .any(|(_, req)| matches!(req, ApiRequest::UserPlaylists))
                && reqs
                    .iter()
                    .any(|(_, req)| matches!(req, ApiRequest::OwnedPlaylistIds)),
            "Retry must re-request playlists + owned ids: {reqs:?}"
        );
        assert!(app_err.library.loading[LibraryTab::Playlists.index()]);
        assert_eq!(app_err.view, View::Home);
    }

    #[test]
    fn picker_cancel_closes_while_previous_request_busy_and_clears_stale_track() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app(&dir);
        let ctx = egui::Context::default();
        loaded_library(&mut app, vec![playlist("p1", "My List", "USER")], &["p1"]);

        app.pending_add_to_playlist = Some(7);
        run_picker_frame(&ctx, screen_input(vec![]), &mut app).drop_without_applying_deltas();
        app.playlist_picker.new_name = "Fresh".to_owned();
        let output = click_label(&ctx, &mut app, "Create & add");
        output.drop_without_applying_deltas();
        assert!(!app.playlist_picker.open);
        assert!(app.playlist_picker.busy);
        let reqs = requests_since(&mut cmd_rx);
        let create_id = reqs
            .iter()
            .find_map(|(id, req)| match req {
                ApiRequest::CreatePlaylist { name } if name == "Fresh" => Some(*id),
                _ => None,
            })
            .unwrap_or_else(|| panic!("expected CreatePlaylist, got {reqs:?}"));

        // Reopen for another track while the previous create is still in
        // flight: the draft is cleared, rows/create disabled, Cancel still works.
        app.pending_add_to_playlist = Some(8);
        run_picker_frame(&ctx, screen_input(vec![]), &mut app).drop_without_applying_deltas();
        assert!(app.playlist_picker.open);
        assert_eq!(app.playlist_picker.track_id, Some(8));
        assert!(app.playlist_picker.busy);
        let output = click_label(&ctx, &mut app, "Cancel");
        output.drop_without_applying_deltas();
        assert!(
            !app.playlist_picker.open,
            "Cancel must close a reopened picker even while a previous request is busy"
        );
        assert!(
            app.playlist_picker.busy,
            "busy stays bound to the in-flight request until it settles"
        );
        assert_eq!(app.playlist_picker.track_id, None);

        // Old request settles: busy clears and the picker stays closed.
        respond_err(
            &mut app,
            create_id,
            ApiError::Api {
                status: 400,
                message: "bad request".to_owned(),
            },
        );
        assert!(!app.playlist_picker.busy);
        assert!(!app.playlist_picker.open);

        // Idle open + Cancel clears track_id; a later direct add for that same
        // track id no longer infers a picker flow.
        app.pending_add_to_playlist = Some(9);
        run_picker_frame(&ctx, screen_input(vec![]), &mut app).drop_without_applying_deltas();
        assert_eq!(app.playlist_picker.track_id, Some(9));
        assert!(!app.playlist_picker.busy);
        let output = click_label(&ctx, &mut app, "Cancel");
        output.drop_without_applying_deltas();
        assert!(!app.playlist_picker.open);
        assert!(!app.playlist_picker.busy);
        assert_eq!(app.playlist_picker.track_id, None);

        app.add_track_to_playlist("p1".to_owned(), 9);
        assert!(
            !app.playlist_picker.busy,
            "a direct add must not set picker busy after the picker was closed"
        );
        let reqs = requests_since(&mut cmd_rx);
        let add_id = reqs
            .iter()
            .find_map(|(id, req)| match req {
                ApiRequest::AddToPlaylist { uuid, track_id: 9 } if uuid == "p1" => Some(*id),
                _ => None,
            })
            .unwrap_or_else(|| panic!("expected direct AddToPlaylist, got {reqs:?}"));
        respond_ok(
            &mut app,
            add_id,
            ApiPayload::AddOutcome(crate::api::AddOutcome::Added {
                item_id: "item-1".to_owned(),
            }),
        );
        assert!(!app.playlist_picker.busy);
    }
}
