//! Root layout for Tidal Desktop.
//!
//! Every visible label comes from [`crate::i18n::strings`]; UI modules never
//! hardcode user-facing copy.

pub mod controls;
pub mod detail;
pub mod downloads;
pub mod home;
pub mod island;
pub mod island_settings;
pub mod library;
pub mod login;
pub mod lyrics_panel;
pub mod menus;
pub mod now_playing;
pub mod playlist_picker;
pub mod playlists;
pub mod queue_panel;
pub mod search;
pub mod settings;
pub mod shell;
pub mod shortcuts_help;
pub mod theme;
pub mod toast;
pub mod track;
pub mod widgets;

use eframe::egui::{self, CornerRadius};

use crate::app::App;
use crate::config::RightPanelTab;
use crate::i18n::Strings;

/// Paints the whole application shell into the root `ui` provided by eframe,
/// then overlays the transient toast stack above the now-playing bar.
pub fn show(ui: &mut eframe::egui::Ui, app: &mut App) {
    // Frame-start consumption: the track menu sets `pending_add_to_playlist`;
    // the picker opens once and clears the slot.
    app.consume_pending_add_to_playlist();
    shell::show(ui, app);
    playlist_picker::show(ui.ctx(), app);
    playlists::show_dialogs(ui.ctx(), app);
    menus::show_remove_download_confirm(ui.ctx(), app);
    home::show_recent_clear_confirm(ui.ctx(), app);
    settings::show_sign_out_confirm(ui.ctx(), app);
    shortcuts_help::show(ui.ctx(), app);
    toast::show(ui.ctx(), app);
}

/// Right side panel: «Cola» / «Letras» tabs switching the persisted
/// `right_panel_tab` preference, with the active tab body below.
pub(crate) fn right_panel(ui: &mut egui::Ui, app: &mut App, s: &'static Strings) {
    ui.spacing_mut().item_spacing = egui::vec2(8.0, 8.0);
    let active_tab = app.config.prefs.right_panel_tab;
    egui::Frame::new()
        .fill(theme::BG)
        .corner_radius(CornerRadius::same(theme::RADIUS_MD))
        .inner_margin(egui::Margin::same(4))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                for (tab, label) in [
                    (RightPanelTab::Queue, s.panel_queue),
                    (RightPanelTab::Lyrics, s.panel_lyrics),
                ] {
                    let active = active_tab == tab;
                    if crate::ui::controls::tab_button(ui, label, active).clicked() && !active {
                        app.config.prefs.right_panel_tab = tab;
                        app.persist_prefs();
                    }
                }
            });
        });
    ui.add_space(8.0);
    ui.separator();
    ui.add_space(6.0);
    match app.config.prefs.right_panel_tab {
        RightPanelTab::Queue => queue_panel::show(ui, app, s),
        RightPanelTab::Lyrics => lyrics_panel::show(ui, app, s),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::ApiHandle;
    use crate::app::{LoginUiState, View};
    use crate::config::{self, APP_DIR, Config, ConfigWriter, Paths, RightPanelTab};
    use crate::i18n::{Language, strings};
    use eframe::egui::{Event, Modifiers, PointerButton, Pos2, RawInput, Rect, Shape};
    use tokio::sync::mpsc::unbounded_channel;

    fn signed_in_config() -> Config {
        Config {
            access_token: Some("access".to_owned()),
            refresh_token: Some("refresh".to_owned()),
            expires_at: Some("2030-01-01T00:00:00Z".to_owned()),
            session_id: Some("session".to_owned()),
            user_id: Some(1),
            country_code: "US".to_owned(),
            ..Config::default()
        }
    }

    fn test_app(dir: &tempfile::TempDir) -> App {
        let paths = Paths::at(
            dir.path().join("roaming").join(APP_DIR),
            dir.path().join("local").join(APP_DIR),
        );
        let config = signed_in_config();
        // Persist the initial profile so the conditional preference writer
        // actually writes the updated prefs to disk in this test.
        config::save_config(&paths, &config).unwrap();
        let (cmds, _cmd_rx) = unbounded_channel();
        let (_event_tx, api_rx) = unbounded_channel();
        let writer = ConfigWriter::spawn(paths.clone());
        let mut app = App::new_for_tests(
            paths,
            config,
            Language::En,
            ApiHandle { cmds },
            api_rx,
            writer,
            LoginUiState::Idle,
        );
        app.view = View::Downloads;
        app
    }

    fn screen_input(width: f32, height: f32) -> RawInput {
        RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(width, height))),
            ..Default::default()
        }
    }

    fn run_shell(ctx: &egui::Context, app: &mut App, width: f32, height: f32) -> egui::FullOutput {
        // First frame registers panels/areas; the second paints them fully.
        let first = ctx.run_ui(screen_input(width, height), |ui| show(ui, app));
        first.drop_without_applying_deltas();
        ctx.run_ui(screen_input(width, height), |ui| show(ui, app))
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
        let mut out = None;
        for clipped in &output.shapes {
            walk(&clipped.shape, needle, &mut out);
        }
        out
    }

    fn click_text(ctx: &egui::Context, app: &mut App, needle: &str, width: f32, height: f32) {
        let output = run_shell(ctx, app, width, height);
        let pos =
            text_center(&output, needle).unwrap_or_else(|| panic!("text {needle:?} not rendered"));
        output.drop_without_applying_deltas();
        let press = RawInput {
            events: vec![
                Event::PointerMoved(pos),
                Event::PointerButton {
                    pos,
                    button: PointerButton::Primary,
                    pressed: true,
                    modifiers: Modifiers::default(),
                },
            ],
            ..screen_input(width, height)
        };
        let output = ctx.run_ui(press, |ui| show(ui, app));
        output.drop_without_applying_deltas();
        let release = RawInput {
            events: vec![Event::PointerButton {
                pos,
                button: PointerButton::Primary,
                pressed: false,
                modifiers: Modifiers::default(),
            }],
            ..screen_input(width, height)
        };
        let output = ctx.run_ui(release, |ui| show(ui, app));
        output.drop_without_applying_deltas();
    }

    #[test]
    fn right_panel_visible_only_when_open_and_tabs_switch_and_persist() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = test_app(&dir);
        let ctx = egui::Context::default();
        assert!(!app.config.prefs.queue_panel_open);

        let output = run_shell(&ctx, &mut app, 1280.0, 800.0);
        let texts = rendered_texts(&output);
        output.drop_without_applying_deltas();
        assert!(
            !texts.iter().any(|text| text == "Now playing"),
            "closed panel must not render the queue tab: {texts:?}"
        );
        assert!(!texts.iter().any(|text| text == "Up next"));
        assert!(
            !texts.iter().any(|text| text == "Lyrics"),
            "closed panel must not render panel tabs: {texts:?}"
        );

        app.config.prefs.queue_panel_open = true;
        app.config.prefs.right_panel_tab = RightPanelTab::Queue;
        let output = run_shell(&ctx, &mut app, 1280.0, 800.0);
        let texts = rendered_texts(&output);
        output.drop_without_applying_deltas();
        for expected in [
            "Queue",
            "Lyrics",
            "Now playing",
            "Up next",
            "Clear upcoming",
        ] {
            assert!(
                texts.iter().any(|text| text == expected),
                "open queue tab missing {expected:?}: {texts:?}"
            );
        }

        // Switching to the lyrics tab updates prefs and persists via the
        // ordered conditional writer.
        click_text(&ctx, &mut app, "Lyrics", 1280.0, 800.0);
        assert_eq!(app.config.prefs.right_panel_tab, RightPanelTab::Lyrics);
        assert!(app.config.prefs.queue_panel_open);
        app.flush_config().expect("prefs write flushes");
        let persisted = config::load_config(&app.paths);
        assert_eq!(persisted.prefs.right_panel_tab, RightPanelTab::Lyrics);
        let output = run_shell(&ctx, &mut app, 1280.0, 800.0);
        let texts = rendered_texts(&output);
        output.drop_without_applying_deltas();
        assert!(
            texts
                .iter()
                .any(|text| text == strings(Language::En).lyrics_loading),
            "lyrics tab body must render: {texts:?}"
        );
        assert!(!texts.iter().any(|text| text == "Up next"));

        // Switching back to the queue tab works the same way.
        click_text(&ctx, &mut app, "Queue", 1280.0, 800.0);
        assert_eq!(app.config.prefs.right_panel_tab, RightPanelTab::Queue);
        app.flush_config().expect("prefs write flushes");
        assert_eq!(
            config::load_config(&app.paths).prefs.right_panel_tab,
            RightPanelTab::Queue
        );
    }

    #[test]
    fn right_panel_is_340px_and_fits_minimum_window_above_now_playing() {
        assert_eq!(shell::RIGHT_PANEL_WIDTH, 340.0);
        let dir = tempfile::tempdir().unwrap();
        let mut app = test_app(&dir);
        app.config.prefs.queue_panel_open = true;
        app.config.prefs.right_panel_tab = RightPanelTab::Queue;
        let ctx = egui::Context::default();

        let (width, height) = (1024.0_f32, 680.0_f32);
        let output = run_shell(&ctx, &mut app, width, height);
        let header = text_center(&output, "Now playing").expect("queue header rendered");
        let empty_bar = text_center(&output, "Nothing playing");
        output.drop_without_applying_deltas();
        let panel_left = width - shell::RIGHT_PANEL_WIDTH;
        assert!(
            header.x >= panel_left && header.x < width,
            "header {header:?} must sit inside the 340 px right panel (left={panel_left})"
        );
        assert!(
            header.y < height - crate::ui::now_playing::NOW_PLAYING_HEIGHT,
            "right panel content must stay above the now-playing bar: {header:?}"
        );
        let empty_bar = empty_bar.expect("now-playing bar still renders");
        assert!(
            empty_bar.y >= height - crate::ui::now_playing::NOW_PLAYING_HEIGHT,
            "now-playing bar must keep its own bottom area: {empty_bar:?}"
        );
    }

    fn run_right_panel(ctx: &egui::Context, app: &mut App, height: f32) -> egui::FullOutput {
        ctx.run_ui(screen_input(372.0, height), |ui| {
            egui::CentralPanel::default()
                .frame(
                    egui::Frame::new()
                        .fill(crate::ui::theme::SURFACE)
                        .inner_margin(egui::Margin::same(16)),
                )
                .show(ui, |ui| {
                    let s = strings(app.lang);
                    right_panel(ui, app, s);
                });
        })
    }

    #[test]
    fn right_panel_tabs_and_tracks_keep_independent_scroll_offsets() {
        use crate::app::{LyricsState, PlaybackStatus};
        use crate::config::RepeatMode;
        use crate::lyrics::{ParsedLyrics, parse_lrc};
        use crate::queue::{Queue, QueueTrack};

        let dir = tempfile::tempdir().unwrap();
        let mut app = test_app(&dir);
        app.config.prefs.queue_panel_open = true;
        app.config.prefs.right_panel_tab = RightPanelTab::Lyrics;
        app.queue = Queue::new(false, RepeatMode::Off);
        app.queue.play_now(
            &[QueueTrack {
                id: 1,
                title: "Song One".to_owned(),
                artists: "Artist".to_owned(),
                duration: 400,
                ..QueueTrack::default()
            }],
            0,
        );
        app.playback.track = app.queue.current().cloned();
        app.playback.status = PlaybackStatus::Paused;
        app.playback.duration = 400.0;
        app.playback.position_base = 25.0;
        let lrc = (0..40)
            .map(|index| format!("[00:{:02}.00]Line {:02}", index, index))
            .collect::<Vec<_>>()
            .join("\n");
        app.lyrics = LyricsState::Loaded {
            track_id: 1,
            lyrics: ParsedLyrics {
                synced: parse_lrc(&lrc),
                plain: None,
            },
        };
        let ctx = egui::Context::default();
        let height = 360.0;

        // Initial frames scroll the active line (25) into view.
        let first = run_right_panel(&ctx, &mut app, height);
        first.drop_without_applying_deltas();
        let output = run_right_panel(&ctx, &mut app, height);
        let y = text_center(&output, "Line 25")
            .expect("active line visible before tab switch")
            .y;
        output.drop_without_applying_deltas();
        assert!(y > 0.0 && y < height, "active line y={y}");

        // Switch to the short Queue tab and back: the lyrics ScrollArea must
        // keep its own offset (active_changed is false on return).
        app.config.prefs.right_panel_tab = RightPanelTab::Queue;
        let queue_frame = run_right_panel(&ctx, &mut app, height);
        queue_frame.drop_without_applying_deltas();
        let queue_frame = run_right_panel(&ctx, &mut app, height);
        queue_frame.drop_without_applying_deltas();
        app.config.prefs.right_panel_tab = RightPanelTab::Lyrics;
        let output = run_right_panel(&ctx, &mut app, height);
        let y = text_center(&output, "Line 25")
            .map(|pos| pos.y)
            .unwrap_or_else(|| panic!("Line 25 lost after tab round-trip"));
        output.drop_without_applying_deltas();
        assert!(
            y > 0.0 && y < height,
            "lyrics offset must survive Queue tab round-trip, y={y}"
        );

        // A different track's lyrics document gets a distinct scroll identity:
        // track 2 has no active line at position 0, so it must start at the top
        // instead of inheriting track 1's mid-document offset.
        app.queue = Queue::new(false, RepeatMode::Off);
        app.queue.play_now(
            &[QueueTrack {
                id: 2,
                title: "Song Two".to_owned(),
                artists: "Artist".to_owned(),
                duration: 400,
                ..QueueTrack::default()
            }],
            0,
        );
        app.playback.track = app.queue.current().cloned();
        app.playback.position_base = 0.0;
        let lrc2 = (0..40)
            .map(|index| format!("[00:{:02}.00]Track2 {:02}", index + 5, index))
            .collect::<Vec<_>>()
            .join("\n");
        app.lyrics = LyricsState::Loaded {
            track_id: 2,
            lyrics: ParsedLyrics {
                synced: parse_lrc(&lrc2),
                plain: None,
            },
        };
        let first = run_right_panel(&ctx, &mut app, height);
        first.drop_without_applying_deltas();
        let output = run_right_panel(&ctx, &mut app, height);
        let y = text_center(&output, "Track2 00")
            .map(|pos| pos.y)
            .unwrap_or_else(|| panic!("track 2 lyrics must start at the top"));
        output.drop_without_applying_deltas();
        assert!(
            y > 0.0 && y < height / 2.0,
            "track 2 must not inherit track 1 offset, y={y}"
        );
    }

    #[test]
    fn shortcuts_help_modal_renders_title_and_rows_and_about_button_opens_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = test_app(&dir);
        let ctx = egui::Context::default();
        let s = strings(Language::En);
        app.view = View::Settings;

        // The About section button opens the modal.
        let output = run_shell(&ctx, &mut app, 1280.0, 5000.0);
        let texts = rendered_texts(&output);
        output.drop_without_applying_deltas();
        assert!(
            texts.iter().any(|text| text == s.shortcuts_help_button),
            "About section must render the shortcuts help button: {texts:?}"
        );
        click_text(&ctx, &mut app, s.shortcuts_help_button, 1280.0, 5000.0);
        assert!(app.settings.shortcuts_help_open);

        // The open modal renders its title, rows and close button.
        let output = run_shell(&ctx, &mut app, 1280.0, 5000.0);
        let texts = rendered_texts(&output);
        output.drop_without_applying_deltas();
        assert!(
            texts.iter().any(|text| text == s.shortcuts_help_title),
            "modal must render its title: {texts:?}"
        );
        assert!(
            texts.iter().any(|text| text == s.shortcut_like),
            "modal must render the like shortcut row: {texts:?}"
        );
        assert!(
            texts.iter().any(|text| text == s.shortcuts_help_note),
            "modal must render its note: {texts:?}"
        );
        assert!(
            texts.iter().any(|text| text == s.shortcuts_help_close),
            "modal must render the close button: {texts:?}"
        );

        // The close button dismisses the modal.
        click_text(&ctx, &mut app, s.shortcuts_help_close, 1280.0, 5000.0);
        assert!(!app.settings.shortcuts_help_open);

        // Reopening by state renders it, and handle_escape clears it.
        app.settings.shortcuts_help_open = true;
        let output = run_shell(&ctx, &mut app, 1280.0, 5000.0);
        let texts = rendered_texts(&output);
        output.drop_without_applying_deltas();
        assert!(texts.iter().any(|text| text == s.shortcuts_help_title));
        assert!(texts.iter().any(|text| text == s.shortcut_like));
        assert!(app.handle_escape());
        assert!(!app.settings.shortcuts_help_open);
    }
}
