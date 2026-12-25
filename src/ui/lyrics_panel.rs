//! Right-panel «Letras» tab: synced LRC lines with active-line highlight and
//! click-to-seek, or a selectable plain-text fallback.
//!
//! Every visible label comes from [`crate::i18n::strings`]; this module never
//! hardcodes user-facing copy.

use eframe::egui::{self, Align, Color32, CornerRadius, Margin, RichText, Sense, Stroke};

use crate::app::{App, LyricsState};
use crate::i18n::Strings;
use crate::lyrics::{self, ParsedLyrics};
use crate::ui::theme;

const LAST_ACTIVE_KEY: &str = "lyrics_panel_last_active_v1";

/// Paints the lyrics tab for `app.lyrics`.
pub fn show(ui: &mut egui::Ui, app: &mut App, s: &'static Strings) {
    // Safe fallback for an opened panel before any request was issued for a
    // restored/current track (normally `start_track` already requested it).
    if matches!(app.lyrics, LyricsState::Empty) && app.queue.current().is_some() {
        app.request_lyrics_for_current();
    }
    let state = app.lyrics.clone();
    match state {
        LyricsState::Empty | LyricsState::Loading { .. } => loading(ui, s),
        LyricsState::NotFound { .. } => status_message(ui, s.lyrics_none, theme::TEXT_SECONDARY),
        LyricsState::Error { message, .. } => {
            let text = if message.trim().is_empty() {
                s.lyrics_error
            } else {
                message.as_str()
            };
            status_message(ui, text, theme::ERROR);
        }
        LyricsState::Loaded { track_id, lyrics } => show_loaded(ui, app, &lyrics, track_id, s),
    }
}

fn loading(ui: &mut egui::Ui, s: &'static Strings) {
    ui.add_space(8.0);
    ui.horizontal(|ui| {
        ui.add(egui::Spinner::new().size(18.0).color(theme::ACCENT));
        ui.label(
            RichText::new(s.lyrics_loading)
                .font(theme::regular(13.0))
                .color(theme::TEXT_SECONDARY),
        );
    });
    ui.ctx().request_repaint();
}

fn status_message(ui: &mut egui::Ui, text: &str, color: eframe::egui::Color32) {
    ui.add_space(8.0);
    egui::Frame::new()
        .fill(theme::SURFACE)
        .stroke(Stroke::new(1.0, theme::BORDER))
        .corner_radius(CornerRadius::same(theme::RADIUS_MD))
        .inner_margin(Margin::symmetric(12, 10))
        .show(ui, |ui| {
            ui.add(
                egui::Label::new(RichText::new(text).font(theme::regular(13.5)).color(color))
                    .wrap(),
            );
        });
}

fn show_loaded(
    ui: &mut egui::Ui,
    app: &mut App,
    lyrics: &ParsedLyrics,
    track_id: u64,
    s: &'static Strings,
) {
    if !lyrics.synced.is_empty() {
        show_synced(ui, app, &lyrics.synced, track_id);
        return;
    }
    if let Some(plain) = lyrics
        .plain
        .as_deref()
        .filter(|text| !text.trim().is_empty())
    {
        egui::ScrollArea::vertical()
            .id_salt(("lyrics_plain", track_id))
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.add(
                    egui::Label::new(
                        RichText::new(plain)
                            .font(theme::regular(14.0))
                            .color(theme::TEXT_SECONDARY),
                    )
                    .wrap()
                    .selectable(true),
                );
            });
        return;
    }
    status_message(ui, s.lyrics_none, theme::TEXT_SECONDARY);
}

fn show_synced(ui: &mut egui::Ui, app: &mut App, synced: &[lyrics::LyricLine], track_id: u64) {
    let active = lyrics::active_line(synced, app.current_position());
    let last_key = egui::Id::unique(LAST_ACTIVE_KEY);
    let last: Option<(u64, Option<usize>)> = ui.ctx().data(|data| data.get_temp(last_key));
    let active_changed = last != Some((track_id, active));

    egui::ScrollArea::vertical()
        .id_salt(("lyrics_synced", track_id))
        .auto_shrink([false, false])
        .animated(false)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 6.0;
            for (index, line) in synced.iter().enumerate() {
                let is_active = active == Some(index);
                let clickable = line.time_secs.is_some();
                let color = if is_active {
                    theme::ACCENT
                } else {
                    theme::TEXT_SECONDARY
                };
                let rich = RichText::new(&line.text)
                    .font(if is_active {
                        theme::semibold(15.0)
                    } else {
                        theme::regular(14.0)
                    })
                    .color(color);
                let frame = if is_active {
                    egui::Frame::new()
                        .fill(theme::ACCENT_SOFT)
                        .stroke(Stroke::new(1.0, theme::accent_outline()))
                        .corner_radius(CornerRadius::same(theme::RADIUS_MD))
                        .inner_margin(Margin::symmetric(10, 7))
                } else {
                    egui::Frame::new()
                        .fill(Color32::TRANSPARENT)
                        .corner_radius(CornerRadius::same(theme::RADIUS_MD))
                        .inner_margin(Margin::symmetric(10, 7))
                };
                let response = frame
                    .show(ui, |ui| ui.add(egui::Label::new(rich).wrap()))
                    .response;
                let response = if clickable {
                    response.interact(Sense::click())
                } else {
                    response
                };
                if clickable {
                    crate::ui::controls::pointer_on_hover(ui, &response);
                    crate::ui::controls::focus_ring(ui, &response, response.rect, theme::RADIUS_MD);
                }
                if clickable
                    && response.clicked()
                    && let Some(secs) = line.time_secs
                {
                    app.seek_to(secs);
                }
                if is_active && active_changed {
                    // Only when the highlighted line moves (never on every
                    // frame) so manual scrolling is not fought; the ScrollArea
                    // is non-animated so the jump is immediate.
                    response.scroll_to_me(Some(Align::Center));
                }
            }
        });

    if active_changed {
        ui.ctx()
            .data_mut(|data| data.insert_temp(last_key, (track_id, active)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::ApiHandle;
    use crate::api::worker::WorkerCmd;
    use crate::app::{LoginUiState, PlaybackStatus};
    use crate::config::{APP_DIR, Config, ConfigWriter, Paths, RepeatMode};
    use crate::i18n::{Language, strings};
    use crate::lyrics::{LyricLine, ParsedLyrics, parse_lrc};
    use crate::queue::{Queue, QueueTrack};
    use eframe::egui::{
        Color32, Event, Margin, Modifiers, PointerButton, Pos2, RawInput, Rect, Shape,
    };
    use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

    const WIDTH: f32 = 372.0;

    fn test_app(dir: &tempfile::TempDir) -> (App, UnboundedReceiver<WorkerCmd>) {
        let paths = Paths::at(
            dir.path().join("roaming").join(APP_DIR),
            dir.path().join("local").join(APP_DIR),
        );
        let (cmds, cmd_rx) = unbounded_channel();
        let (_event_tx, api_rx) = unbounded_channel();
        let writer = ConfigWriter::spawn(paths.clone());
        let app = App::new_for_tests(
            paths,
            Config::default(),
            Language::En,
            ApiHandle { cmds },
            api_rx,
            writer,
            LoginUiState::Idle,
        );
        (app, cmd_rx)
    }

    fn seed_track(app: &mut App, id: u64, duration: u32) {
        app.queue = Queue::new(false, RepeatMode::Off);
        app.queue.play_now(
            &[QueueTrack {
                id,
                title: "Song".to_owned(),
                artists: "Artist".to_owned(),
                duration,
                ..QueueTrack::default()
            }],
            0,
        );
        app.playback.track = app.queue.current().cloned();
        app.playback.status = PlaybackStatus::Paused;
        app.playback.duration = duration as f64;
        app.playback.position_base = 0.0;
        app.playback.position_at = None;
    }

    fn loaded(track_id: u64, synced: Vec<LyricLine>, plain: Option<&str>) -> LyricsState {
        LyricsState::Loaded {
            track_id,
            lyrics: ParsedLyrics {
                synced,
                plain: plain.map(str::to_owned),
            },
        }
    }

    fn screen_input(height: f32) -> RawInput {
        RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(WIDTH, height))),
            ..Default::default()
        }
    }

    fn pointer_input(pos: Pos2, height: f32, pressed: bool) -> RawInput {
        let mut events = Vec::new();
        if pressed {
            events.push(Event::PointerMoved(pos));
        }
        events.push(Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed,
            modifiers: Modifiers::default(),
        });
        RawInput {
            events,
            ..screen_input(height)
        }
    }

    fn run_frame(ctx: &egui::Context, app: &mut App, input: RawInput) -> egui::FullOutput {
        ctx.run_ui(input, |ui| {
            egui::CentralPanel::default()
                .frame(
                    egui::Frame::new()
                        .fill(theme::SURFACE)
                        .inner_margin(Margin::same(16)),
                )
                .show(ui, |ui| {
                    let s = strings(app.lang);
                    show(ui, app, s);
                });
        })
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

    fn text_color(output: &egui::FullOutput, needle: &str) -> Option<Color32> {
        fn color_of(text: &egui::epaint::TextShape) -> Color32 {
            if let Some(color) = text.override_text_color {
                return color;
            }
            text.galley
                .job
                .sections
                .iter()
                .map(|section| section.format.color)
                .find(|color| *color != Color32::PLACEHOLDER)
                .unwrap_or(text.fallback_color)
        }
        fn walk(shape: &Shape, needle: &str, out: &mut Option<Color32>) {
            match shape {
                Shape::Text(text) => {
                    if out.is_none() && text.galley.text() == needle {
                        *out = Some(color_of(text));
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

    #[test]
    fn lyrics_panel_renders_empty_loading_not_found_and_error_states() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut cmd_rx) = test_app(&dir);
        let ctx = egui::Context::default();

        // Empty without a track shows the loading placeholder (nothing to request).
        app.lyrics = LyricsState::Empty;
        let output = run_frame(&ctx, &mut app, screen_input(700.0));
        let texts = rendered_texts(&output);
        output.drop_without_applying_deltas();
        assert!(
            texts.iter().any(|text| text == "Loading lyrics…"),
            "{texts:?}"
        );
        assert!(cmd_rx.try_recv().is_err());

        app.lyrics = LyricsState::Loading { track_id: 1 };
        let output = run_frame(&ctx, &mut app, screen_input(700.0));
        let texts = rendered_texts(&output);
        output.drop_without_applying_deltas();
        assert!(
            texts.iter().any(|text| text == "Loading lyrics…"),
            "{texts:?}"
        );

        app.lyrics = LyricsState::NotFound { track_id: 1 };
        let output = run_frame(&ctx, &mut app, screen_input(700.0));
        let texts = rendered_texts(&output);
        output.drop_without_applying_deltas();
        assert!(
            texts.iter().any(|text| text == "No lyrics for this track"),
            "{texts:?}"
        );

        let error_text = strings(Language::En).lyrics_error.to_owned();
        app.lyrics = LyricsState::Error {
            track_id: 1,
            message: error_text.clone(),
        };
        let output = run_frame(&ctx, &mut app, screen_input(700.0));
        let texts = rendered_texts(&output);
        output.drop_without_applying_deltas();
        assert!(texts.iter().any(|text| text == &error_text), "{texts:?}");
        assert!(app.toasts.items.is_empty(), "lyrics errors are inline only");

        // Empty state with a current track triggers the safe fallback request.
        seed_track(&mut app, 5, 200);
        app.lyrics = LyricsState::Empty;
        let output = run_frame(&ctx, &mut app, screen_input(700.0));
        let texts = rendered_texts(&output);
        output.drop_without_applying_deltas();
        assert!(matches!(app.lyrics, LyricsState::Loading { track_id: 5 }));
        assert!(
            texts.iter().any(|text| text == "Loading lyrics…"),
            "{texts:?}"
        );
        match cmd_rx.try_recv() {
            Ok(WorkerCmd::Request {
                req: crate::api::ApiRequest::Lyrics { track_id: 5 },
                ..
            }) => {}
            other => panic!("expected lyrics request, got {other:?}"),
        }
    }

    #[test]
    fn lyrics_panel_renders_plain_selectable_text_and_none_when_empty() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _cmd_rx) = test_app(&dir);
        let ctx = egui::Context::default();
        seed_track(&mut app, 1, 200);

        app.lyrics = loaded(1, Vec::new(), Some("Plain line one\nPlain line two"));
        let output = run_frame(&ctx, &mut app, screen_input(700.0));
        let texts = rendered_texts(&output);
        let center = text_center(&output, "Plain line one\nPlain line two");
        output.drop_without_applying_deltas();
        assert!(
            texts
                .iter()
                .any(|text| text.contains("Plain line one") && text.contains("Plain line two")),
            "{texts:?}"
        );
        let center = center.expect("plain lyrics label rendered");
        // Clicking plain lyrics must not seek (no timestamps).
        let press = run_frame(&ctx, &mut app, pointer_input(center, 700.0, true));
        press.drop_without_applying_deltas();
        let release = run_frame(&ctx, &mut app, pointer_input(center, 700.0, false));
        release.drop_without_applying_deltas();
        assert_eq!(app.playback.position_base, 0.0);

        // Loaded with neither synced lines nor non-blank plain -> none message.
        app.lyrics = loaded(1, Vec::new(), None);
        let output = run_frame(&ctx, &mut app, screen_input(700.0));
        let texts = rendered_texts(&output);
        output.drop_without_applying_deltas();
        assert!(
            texts.iter().any(|text| text == "No lyrics for this track"),
            "{texts:?}"
        );

        app.lyrics = loaded(1, Vec::new(), Some("   \n "));
        let output = run_frame(&ctx, &mut app, screen_input(700.0));
        let texts = rendered_texts(&output);
        output.drop_without_applying_deltas();
        assert!(
            texts.iter().any(|text| text == "No lyrics for this track"),
            "{texts:?}"
        );
    }

    #[test]
    fn lyrics_panel_synced_highlights_active_line_updates_with_position_and_seeks_on_click() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _cmd_rx) = test_app(&dir);
        let ctx = egui::Context::default();
        seed_track(&mut app, 1, 200);
        let synced = parse_lrc("[00:05.00]First line\n[00:10.00]Second line\n[00:20.00]Third line");
        app.lyrics = loaded(
            1,
            synced,
            Some("Plain fallback ignored while synced exists"),
        );

        // Before the first timestamp: no line is highlighted.
        app.playback.position_base = 0.0;
        let output = run_frame(&ctx, &mut app, screen_input(700.0));
        let texts = rendered_texts(&output);
        for line in ["First line", "Second line", "Third line"] {
            assert!(texts.iter().any(|text| text == line), "{texts:?}");
            assert_eq!(
                text_color(&output, line),
                Some(theme::TEXT_SECONDARY),
                "{line:?} must be secondary before the first timestamp"
            );
        }
        assert!(
            !texts
                .iter()
                .any(|text| text == "Plain fallback ignored while synced exists")
        );
        output.drop_without_applying_deltas();

        // Position 10 s: active line is "Second line".
        app.playback.position_base = 10.0;
        let output = run_frame(&ctx, &mut app, screen_input(700.0));
        assert_eq!(
            text_color(&output, "First line"),
            Some(theme::TEXT_SECONDARY)
        );
        assert_eq!(text_color(&output, "Second line"), Some(theme::ACCENT));
        assert_eq!(
            text_color(&output, "Third line"),
            Some(theme::TEXT_SECONDARY)
        );
        output.drop_without_applying_deltas();

        // Position advances to 25 s: active moves to "Third line".
        app.playback.position_base = 25.0;
        let output = run_frame(&ctx, &mut app, screen_input(700.0));
        assert_eq!(
            text_color(&output, "Second line"),
            Some(theme::TEXT_SECONDARY)
        );
        assert_eq!(text_color(&output, "Third line"), Some(theme::ACCENT));
        output.drop_without_applying_deltas();

        // Clicking a timed line seeks to its timestamp and updates the active
        // highlight on the next frame.
        let output = run_frame(&ctx, &mut app, screen_input(700.0));
        let pos = text_center(&output, "First line").expect("First line rendered");
        output.drop_without_applying_deltas();
        let press = run_frame(&ctx, &mut app, pointer_input(pos, 700.0, true));
        press.drop_without_applying_deltas();
        let release = run_frame(&ctx, &mut app, pointer_input(pos, 700.0, false));
        release.drop_without_applying_deltas();
        assert_eq!(app.playback.position_base, 5.0);
        assert_eq!(app.playback.resume_at, Some(5.0));
        let output = run_frame(&ctx, &mut app, screen_input(700.0));
        assert_eq!(text_color(&output, "First line"), Some(theme::ACCENT));
        assert_eq!(
            text_color(&output, "Third line"),
            Some(theme::TEXT_SECONDARY)
        );
        output.drop_without_applying_deltas();

        // Mixed untimed entries render but are not clickable (no seek).
        app.lyrics = loaded(
            1,
            vec![
                LyricLine {
                    time_secs: Some(5.0),
                    text: "First line".to_owned(),
                },
                LyricLine {
                    time_secs: None,
                    text: "Untimed note".to_owned(),
                },
                LyricLine {
                    time_secs: Some(10.0),
                    text: "Second line".to_owned(),
                },
            ],
            None,
        );
        let output = run_frame(&ctx, &mut app, screen_input(700.0));
        let untimed = text_center(&output, "Untimed note").expect("untimed line rendered");
        output.drop_without_applying_deltas();
        let press = run_frame(&ctx, &mut app, pointer_input(untimed, 700.0, true));
        press.drop_without_applying_deltas();
        let release = run_frame(&ctx, &mut app, pointer_input(untimed, 700.0, false));
        release.drop_without_applying_deltas();
        assert_eq!(
            app.playback.position_base, 5.0,
            "clicking an untimed line must not seek"
        );
    }

    #[test]
    fn lyrics_panel_scrolls_active_line_into_view_when_it_changes() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _cmd_rx) = test_app(&dir);
        let ctx = egui::Context::default();
        seed_track(&mut app, 1, 400);
        let lrc = (0..40)
            .map(|index| format!("[00:{:02}.00]Line {:02}", index, index))
            .collect::<Vec<_>>()
            .join("\n");
        let synced = parse_lrc(&lrc);
        assert_eq!(synced.len(), 40);
        app.lyrics = loaded(1, synced, None);
        app.playback.position_base = 0.0;

        let height = 360.0;
        let output = run_frame(&ctx, &mut app, screen_input(height));
        let first_y = text_center(&output, "Line 00").unwrap().y;
        output.drop_without_applying_deltas();
        assert!(
            first_y < height,
            "first line starts inside the viewport: {first_y}"
        );

        // Jump to the middle: active line 25 changes and is scrolled into view
        // (without scrolling, its laid-out position would be far below 360 px).
        app.playback.position_base = 25.0;
        let first_pass = run_frame(&ctx, &mut app, screen_input(height));
        first_pass.drop_without_applying_deltas();
        let output = run_frame(&ctx, &mut app, screen_input(height));
        let texts = rendered_texts(&output);
        let mid_y = text_center(&output, "Line 25").map(|pos| pos.y);
        output.drop_without_applying_deltas();
        assert!(
            mid_y.is_some_and(|y| y > 0.0 && y < height),
            "active line must scroll into the viewport, y={mid_y:?}, texts={texts:?}"
        );
    }
}
