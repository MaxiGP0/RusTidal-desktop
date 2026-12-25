//! Right-panel «Cola» tab: now-playing entry plus the editable upcoming queue.
//!
//! Every visible label comes from [`crate::i18n::strings`]; this module never
//! hardcodes user-facing copy.

use eframe::egui::{
    self, Align, CornerRadius, Layout, Margin, Pos2, Rect, RichText, Sense, Stroke, Vec2,
};

use crate::app::App;
use crate::covers::CoverSize;
use crate::i18n::Strings;
use crate::queue::QueueTrack;
use crate::ui::controls::{self, ButtonVariant};
use crate::ui::{now_playing, theme, widgets};

const ROW_HEIGHT: f32 = 44.0;
const COVER_PX: f32 = 34.0;
const CTRL_SIZE: f32 = 24.0;

/// Paints the queue tab: «Sonando ahora» (highlighted current row) and
/// «A continuación» (upcoming rows with ↑ ↓ ✕ controls and click-to-jump).
pub fn show(ui: &mut egui::Ui, app: &mut App, s: &'static Strings) {
    // Snapshot the queue so rendering controls can mutate the App freely.
    let current = app.queue.current().cloned();
    let current_index = app.queue.current_order_index();
    let upcoming: Vec<(usize, QueueTrack)> = match current_index {
        Some(base) => app
            .queue
            .upcoming()
            .into_iter()
            .cloned()
            .enumerate()
            .map(|(offset, track)| (base + 1 + offset, track))
            .collect(),
        None => Vec::new(),
    };
    // With no current entry (stopped playback) "Add to queue" appends tracks
    // without a cursor: render those entries with their absolute order
    // positions instead of hiding them behind the empty state.
    let stopped_tracks: Vec<(usize, QueueTrack)> = if current_index.is_none() {
        app.queue
            .playback_order()
            .into_iter()
            .cloned()
            .enumerate()
            .collect()
    } else {
        Vec::new()
    };
    let rows: &[(usize, QueueTrack)] = if current_index.is_some() {
        &upcoming
    } else {
        &stopped_tracks
    };
    let clear_upcoming_enabled = !upcoming.is_empty();
    let empty_save_unsaved = app.empty_queue_save_unsaved();

    egui::ScrollArea::vertical()
        .id_salt("queue_panel_scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            widgets::section_header(ui, s.queue_now_playing);
            ui.add_space(4.0);
            match (&current, current_index) {
                (Some(track), Some(order_pos)) => {
                    current_row(ui, app, track, order_pos, s);
                }
                _ if !rows.is_empty() => {
                    ui.add_space(2.0);
                    ui.label(
                        RichText::new(s.now_playing_empty)
                            .font(theme::regular(12.5))
                            .color(theme::TEXT_SECONDARY),
                    );
                }
                _ => {
                    empty_state(ui, s);
                }
            }
            if empty_save_unsaved {
                ui.add_space(6.0);
                ui.add(
                    egui::Label::new(
                        RichText::new(s.queue_empty_unsaved)
                            .font(theme::regular(12.0))
                            .color(theme::ERROR),
                    )
                    .wrap(),
                );
            }

            ui.add_space(12.0);
            ui.horizontal(|ui| {
                widgets::section_header(ui, s.queue_up_next);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if controls::small_button(
                        ui,
                        s.queue_clear_upcoming,
                        ButtonVariant::Secondary,
                        clear_upcoming_enabled,
                    )
                    .clicked()
                    {
                        app.queue_clear_upcoming();
                    }
                });
            });
            ui.add_space(4.0);
            if rows.is_empty() {
                if current.is_some() {
                    ui.add_space(2.0);
                    ui.label(
                        RichText::new(s.queue_empty)
                            .font(theme::regular(12.5))
                            .color(theme::TEXT_SECONDARY),
                    );
                }
            } else {
                let total = rows.len();
                for (index, (order_pos, track)) in rows.iter().enumerate() {
                    upcoming_row(ui, app, track, *order_pos, index, total, s);
                }
            }
        });
}

fn empty_state(ui: &mut egui::Ui, s: &'static Strings) {
    ui.add_space(4.0);
    ui.label(
        RichText::new(s.queue_empty)
            .font(theme::regular(13.0))
            .color(theme::TEXT_SECONDARY),
    );
}

fn track_text(ui: &mut egui::Ui, track: &QueueTrack, width: f32, highlighted: bool) {
    ui.allocate_ui_with_layout(
        Vec2::new(width.max(40.0), COVER_PX),
        Layout::top_down(Align::Min),
        |ui| {
            ui.spacing_mut().item_spacing.y = 1.0;
            ui.add(
                egui::Label::new(
                    RichText::new(&track.title)
                        .font(theme::semibold(13.0))
                        .color(if highlighted {
                            theme::ACCENT
                        } else {
                            theme::TEXT
                        }),
                )
                .truncate(),
            );
            let duration = now_playing::format_time(track.duration as f64);
            let subtitle = if track.artists.trim().is_empty() {
                duration
            } else {
                format!("{} · {duration}", track.artists.trim())
            };
            ui.add(
                egui::Label::new(RichText::new(subtitle).font(theme::regular(11.5)).color(
                    if highlighted {
                        theme::ACCENT
                    } else {
                        theme::TEXT_SECONDARY
                    },
                ))
                .truncate(),
            );
        },
    );
}

fn current_row(
    ui: &mut egui::Ui,
    app: &mut App,
    track: &QueueTrack,
    order_pos: usize,
    s: &'static Strings,
) {
    egui::Frame::new()
        .fill(theme::SURFACE_ELEVATED)
        .stroke(Stroke::new(1.0, theme::accent_outline()))
        .corner_radius(CornerRadius::same(theme::RADIUS_MD))
        .inner_margin(Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                widgets::show_cover(
                    ui,
                    app,
                    track.cover.as_deref(),
                    CoverSize::Thumb,
                    COVER_PX,
                    f32::from(theme::RADIUS_SM),
                );
                let controls_w = CTRL_SIZE + 6.0;
                let text_w = (ui.available_width() - controls_w - 4.0).max(60.0);
                track_text(ui, track, text_w, true);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if control_button(ui, "✕", s.queue_remove, true).clicked() {
                        app.queue_remove(order_pos);
                    }
                });
            });
        });
}

#[allow(clippy::too_many_arguments)]
fn upcoming_row(
    ui: &mut egui::Ui,
    app: &mut App,
    track: &QueueTrack,
    order_pos: usize,
    upcoming_index: usize,
    upcoming_len: usize,
    s: &'static Strings,
) {
    let width = ui.available_width();
    let (rect, _background) = ui.allocate_exact_size(Vec2::new(width, ROW_HEIGHT), Sense::hover());
    let inner = rect.shrink2(Vec2::new(6.0, 3.0));
    let controls_w = CTRL_SIZE * 3.0 + 2.0 * 2.0;
    let left_w = (inner.width() - controls_w - 4.0).max(80.0);
    let left_rect = Rect::from_min_size(inner.min, Vec2::new(left_w, inner.height()));
    let controls_rect =
        Rect::from_min_max(Pos2::new(inner.max.x - controls_w, inner.min.y), inner.max);
    let row_id = ui.scope_id().with(("queue_upcoming_row", order_pos));
    if ui.rect_contains_pointer(left_rect) {
        let pill = rect.shrink2(Vec2::new(0.0, 2.0));
        ui.painter().rect_filled(
            pill,
            CornerRadius::same(theme::RADIUS_MD),
            theme::SURFACE_ELEVATED,
        );
        ui.painter().rect_stroke(
            pill,
            CornerRadius::same(theme::RADIUS_MD),
            Stroke::new(1.0, theme::BORDER),
            egui::StrokeKind::Inside,
        );
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }

    let mut left = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(left_rect)
            .layout(Layout::left_to_right(Align::Center))
            .id_salt(("queue_upcoming_left", order_pos)),
    );
    left.spacing_mut().item_spacing.x = 8.0;
    widgets::show_cover(
        &mut left,
        app,
        track.cover.as_deref(),
        CoverSize::Thumb,
        COVER_PX,
        f32::from(theme::RADIUS_SM),
    );
    let text_w = left.available_width().max(50.0);
    track_text(&mut left, track, text_w, false);

    let mut right = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(controls_rect)
            .layout(Layout::left_to_right(Align::Center))
            .id_salt(("queue_upcoming_controls", order_pos)),
    );
    right.spacing_mut().item_spacing.x = 2.0;
    let can_move_up = upcoming_index > 0;
    let can_move_down = upcoming_index + 1 < upcoming_len;
    let mut acted = false;
    if control_button(&mut right, "↑", s.move_up, can_move_up).clicked() {
        app.queue_move_up(order_pos);
        acted = true;
    }
    if control_button(&mut right, "↓", s.move_down, can_move_down).clicked() {
        app.queue_move_down(order_pos);
        acted = true;
    }
    if control_button(&mut right, "✕", s.queue_remove, true).clicked() {
        app.queue_remove(order_pos);
        acted = true;
    }
    // Register the row click target after the (hover-only) text labels so it
    // wins pointer clicks on the title/cover area, while remaining disjoint
    // from the controls rect on the right.
    let row = ui.interact(left_rect, row_id, Sense::click());
    crate::ui::controls::pointer_on_hover(ui, &row);
    crate::ui::controls::focus_ring(ui, &row, left_rect, theme::RADIUS_MD);
    let keyboard_activate = row.has_focus()
        && ui.input(|input| {
            input.key_pressed(egui::Key::Enter) || input.key_pressed(egui::Key::Space)
        });
    if (row.clicked() || keyboard_activate) && !acted {
        app.queue_jump(order_pos);
    }
}

fn control_button(ui: &mut egui::Ui, glyph: &str, tooltip: &str, enabled: bool) -> egui::Response {
    controls::icon_glyph_button(ui, glyph, CTRL_SIZE, enabled).on_hover_text(tooltip)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::ApiHandle;
    use crate::api::worker::WorkerCmd;
    use crate::app::{LoginUiState, PlaybackStatus};
    use crate::config::{APP_DIR, Config, ConfigWriter, Paths};
    use crate::i18n::Language;
    use crate::queue::Queue;
    use eframe::egui::{Event, Modifiers, PointerButton, Pos2, RawInput, Rect, Shape};
    use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

    const WIDTH: f32 = 372.0; // 340 px panel content + margins
    const HEIGHT: f32 = 800.0;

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

    fn queue_track(id: u64, title: &str, artist: &str, duration: u32) -> QueueTrack {
        QueueTrack {
            id,
            title: title.to_owned(),
            artists: artist.to_owned(),
            album: "Album".to_owned(),
            duration,
            ..QueueTrack::default()
        }
    }

    fn seed_queue(app: &mut App, tracks: &[QueueTrack]) {
        app.queue = Queue::new(false, crate::config::RepeatMode::Off);
        app.queue.play_now(tracks, 0);
        app.playback.track = app.queue.current().cloned();
        app.playback.status = PlaybackStatus::Paused;
        app.playback.duration = app
            .queue
            .current()
            .map(|track| track.duration as f64)
            .unwrap_or(0.0);
        app.playback.position_base = 0.0;
        app.playback.position_at = None;
    }

    fn screen_input() -> RawInput {
        RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(WIDTH, HEIGHT))),
            ..Default::default()
        }
    }

    fn pointer_input(pos: Pos2, pressed: bool) -> RawInput {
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
            ..screen_input()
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
                    let s = crate::i18n::strings(app.lang);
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

    /// Text centers in reading order (top-to-bottom, left-to-right).
    fn text_centers(output: &egui::FullOutput, needle: &str) -> Vec<Pos2> {
        fn walk(shape: &Shape, needle: &str, out: &mut Vec<Pos2>) {
            match shape {
                Shape::Text(text) => {
                    if text.galley.text() == needle {
                        out.push(text.pos + text.galley.size() / 2.0);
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
        let mut out = Vec::new();
        for clipped in &output.shapes {
            walk(&clipped.shape, needle, &mut out);
        }
        out.sort_by(|a, b| {
            a.y.partial_cmp(&b.y)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.x.partial_cmp(&b.x).unwrap_or(std::cmp::Ordering::Equal))
        });
        out
    }

    fn click_position(ctx: &egui::Context, app: &mut App, pos: Pos2) {
        let press = run_frame(ctx, app, pointer_input(pos, true));
        press.drop_without_applying_deltas();
        let release = run_frame(ctx, app, pointer_input(pos, false));
        release.drop_without_applying_deltas();
    }

    fn click_text_at(ctx: &egui::Context, app: &mut App, needle: &str, index: usize) {
        let output = run_frame(ctx, app, screen_input());
        let centers = text_centers(&output, needle);
        output.drop_without_applying_deltas();
        let pos = *centers
            .get(index)
            .unwrap_or_else(|| panic!("text {needle:?}[{index}] not rendered (found {centers:?})"));
        click_position(ctx, app, pos);
    }

    fn order_ids(app: &App) -> Vec<u64> {
        app.queue
            .playback_order()
            .iter()
            .map(|track| track.id)
            .collect()
    }

    #[test]
    fn queue_panel_renders_current_upcoming_order_and_empty_state() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _cmd_rx) = test_app(&dir);
        let ctx = egui::Context::default();

        let output = run_frame(&ctx, &mut app, screen_input());
        let texts = rendered_texts(&output);
        output.drop_without_applying_deltas();
        for expected in [
            "Now playing",
            "Up next",
            "The queue is empty.",
            "Clear upcoming",
        ] {
            assert!(
                texts.iter().any(|text| text == expected),
                "empty queue tab missing {expected:?}: {texts:?}"
            );
        }
        assert!(!texts.iter().any(|text| text == "✕"));

        seed_queue(
            &mut app,
            &[
                queue_track(1, "One", "Artist A", 180),
                queue_track(2, "Two", "Artist B", 190),
                queue_track(3, "Three", "Artist C", 200),
            ],
        );
        let output = run_frame(&ctx, &mut app, screen_input());
        let texts = rendered_texts(&output);
        let one_y = text_centers(&output, "One")[0].y;
        let two_y = text_centers(&output, "Two")[0].y;
        let three_y = text_centers(&output, "Three")[0].y;
        // Two upcoming rows expose ↑ ↓ ✕ (first ↑ and last ↓ disabled but
        // still rendered); the current row exposes only ✕.
        assert_eq!(text_centers(&output, "↑").len(), 2, "up arrows: {texts:?}");
        assert_eq!(
            text_centers(&output, "↓").len(),
            2,
            "down arrows: {texts:?}"
        );
        assert_eq!(text_centers(&output, "✕").len(), 3, "removes: {texts:?}");
        output.drop_without_applying_deltas();
        assert!(
            one_y < two_y && two_y < three_y,
            "{one_y} {two_y} {three_y}"
        );
        for expected in ["Artist A · 3:00", "Artist B · 3:10", "Artist C · 3:20"] {
            assert!(
                texts.iter().any(|text| text == expected),
                "queue row subtitle missing {expected:?}: {texts:?}"
            );
        }
    }

    #[test]
    fn queue_panel_controls_reorder_remove_jump_clear_and_respect_disabled_states() {
        let dir = tempfile::tempdir().unwrap();

        // Reorder: move first upcoming down, then move it back up.
        let (mut app, _cmd_rx) = test_app(&dir);
        let ctx = egui::Context::default();
        seed_queue(
            &mut app,
            &[
                queue_track(1, "One", "A", 180),
                queue_track(2, "Two", "B", 190),
                queue_track(3, "Three", "C", 200),
                queue_track(4, "Four", "D", 210),
            ],
        );
        click_text_at(&ctx, &mut app, "↓", 0);
        assert_eq!(order_ids(&app), vec![1, 3, 2, 4]);
        assert_eq!(app.queue.current().map(|t| t.id), Some(1));
        // Re-render: row order is now 3, 2, 4; move track 2 (second row) up.
        click_text_at(&ctx, &mut app, "↑", 1);
        assert_eq!(order_ids(&app), vec![1, 2, 3, 4]);
        assert_eq!(app.queue.current().map(|t| t.id), Some(1));

        // Disabled boundary controls: first upcoming ↑ and last upcoming ↓.
        let (mut app_disabled, _cmd_rx2) = test_app(&dir);
        let ctx2 = egui::Context::default();
        seed_queue(
            &mut app_disabled,
            &[
                queue_track(1, "One", "A", 180),
                queue_track(2, "Two", "B", 190),
                queue_track(3, "Three", "C", 200),
            ],
        );
        click_text_at(&ctx2, &mut app_disabled, "↑", 0);
        assert_eq!(order_ids(&app_disabled), vec![1, 2, 3]);
        click_text_at(&ctx2, &mut app_disabled, "↓", 1);
        assert_eq!(order_ids(&app_disabled), vec![1, 2, 3]);
        assert_eq!(app_disabled.queue.current().map(|t| t.id), Some(1));

        // Clicking an upcoming title jumps to it (starts playback).
        click_text_at(&ctx2, &mut app_disabled, "Three", 0);
        assert_eq!(app_disabled.queue.current().map(|t| t.id), Some(3));
        assert_eq!(app_disabled.playback.status, PlaybackStatus::Loading);
        assert!(matches!(
            app_disabled.lyrics,
            crate::app::LyricsState::Loading { track_id: 3 }
        ));

        // Remove an upcoming row via its ✕ without triggering a row jump.
        let (mut app_remove, _cmd_rx3) = test_app(&dir);
        let ctx3 = egui::Context::default();
        seed_queue(
            &mut app_remove,
            &[
                queue_track(1, "One", "A", 180),
                queue_track(2, "Two", "B", 190),
                queue_track(3, "Three", "C", 200),
            ],
        );
        // Reading order: current ✕, then upcoming track 2 ✕, upcoming track 3 ✕.
        click_text_at(&ctx3, &mut app_remove, "✕", 1);
        assert_eq!(order_ids(&app_remove), vec![1, 3]);
        assert_eq!(app_remove.queue.current().map(|t| t.id), Some(1));

        // Removing the current row advances/removes coherently.
        click_text_at(&ctx3, &mut app_remove, "✕", 0);
        assert_eq!(app_remove.queue.current().map(|t| t.id), Some(3));
        // Now only the current row (track 3) remains; remove it -> empty stop.
        click_text_at(&ctx3, &mut app_remove, "✕", 0);
        assert!(app_remove.queue.is_empty());
        assert_eq!(app_remove.playback.status, PlaybackStatus::Stopped);
        assert_eq!(app_remove.playback.track, None);

        // Clear upcoming keeps the current track playing; disabled second
        // click is a harmless no-op.
        let (mut app_clear, _cmd_rx4) = test_app(&dir);
        let ctx4 = egui::Context::default();
        seed_queue(
            &mut app_clear,
            &[
                queue_track(1, "One", "A", 180),
                queue_track(2, "Two", "B", 190),
                queue_track(3, "Three", "C", 200),
            ],
        );
        click_text_at(&ctx4, &mut app_clear, "Clear upcoming", 0);
        assert_eq!(order_ids(&app_clear), vec![1]);
        assert_eq!(app_clear.queue.current().map(|t| t.id), Some(1));
        assert_eq!(app_clear.playback.status, PlaybackStatus::Paused);
        click_text_at(&ctx4, &mut app_clear, "Clear upcoming", 0);
        assert_eq!(order_ids(&app_clear), vec![1]);
    }

    #[test]
    fn queue_panel_renders_stopped_queued_tracks_and_unsaved_empty_warning() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _cmd_rx) = test_app(&dir);
        let ctx = egui::Context::default();
        app.queue = Queue::new(false, crate::config::RepeatMode::Off);
        app.queue.enqueue(&[
            queue_track(7, "Queued one", "Artist Q", 100),
            queue_track(8, "Queued two", "Artist R", 120),
        ]);
        app.playback.status = PlaybackStatus::Stopped;
        app.playback.track = None;

        // Stopped queue with entries: both rows render (no false empty state).
        let output = run_frame(&ctx, &mut app, screen_input());
        let texts = rendered_texts(&output);
        let one_y = text_centers(&output, "Queued one")[0].y;
        let two_y = text_centers(&output, "Queued two")[0].y;
        assert_eq!(text_centers(&output, "↑").len(), 2);
        assert_eq!(text_centers(&output, "↓").len(), 2);
        assert_eq!(text_centers(&output, "✕").len(), 2);
        output.drop_without_applying_deltas();
        assert!(one_y < two_y, "{one_y} {two_y}");
        assert!(
            !texts
                .iter()
                .any(|text| text == crate::i18n::strings(Language::En).queue_empty),
            "stopped queue with entries must not show empty state: {texts:?}"
        );

        // Reorder stopped rows: first ↓ swaps the two entries.
        click_text_at(&ctx, &mut app, "↓", 0);
        assert_eq!(order_ids(&app), vec![8, 7]);
        assert_eq!(app.queue.current(), None);

        // Clicking a stopped row jumps to its absolute order position.
        click_text_at(&ctx, &mut app, "Queued one", 0);
        assert_eq!(app.queue.current().map(|t| t.id), Some(7));
        assert_eq!(app.playback.status, PlaybackStatus::Loading);

        // Fresh stopped queue: removing rows empties it without a false empty
        // state and shows the localized unsaved-empty warning (signed-out test
        // app cannot persist an owner-scoped empty snapshot).
        let (mut app_remove, _cmd_rx2) = test_app(&dir);
        let ctx2 = egui::Context::default();
        app_remove.queue = Queue::new(false, crate::config::RepeatMode::Off);
        app_remove.queue.enqueue(&[
            queue_track(7, "Queued one", "Artist Q", 100),
            queue_track(8, "Queued two", "Artist R", 120),
        ]);
        click_text_at(&ctx2, &mut app_remove, "✕", 0);
        assert_eq!(order_ids(&app_remove), vec![8]);
        assert_eq!(app_remove.queue.current(), None);
        let output = run_frame(&ctx2, &mut app_remove, screen_input());
        let texts = rendered_texts(&output);
        output.drop_without_applying_deltas();
        assert!(texts.iter().any(|text| text == "Queued two"), "{texts:?}");
        assert!(
            !texts
                .iter()
                .any(|text| text == crate::i18n::strings(Language::En).queue_empty),
            "{texts:?}"
        );

        click_text_at(&ctx2, &mut app_remove, "✕", 0);
        assert!(app_remove.queue.is_empty());
        assert_eq!(app_remove.playback.status, PlaybackStatus::Stopped);
        assert_eq!(app_remove.playback.track, None);
        assert!(
            app_remove.empty_queue_save_unsaved(),
            "explicit empty removal stays pending when no owner can persist it"
        );
        let output = run_frame(&ctx2, &mut app_remove, screen_input());
        let texts = rendered_texts(&output);
        output.drop_without_applying_deltas();
        assert!(
            texts
                .iter()
                .any(|text| text == crate::i18n::strings(Language::En).queue_empty),
            "{texts:?}"
        );
        assert!(
            texts
                .iter()
                .any(|text| text == crate::i18n::strings(Language::En).queue_empty_unsaved),
            "pending empty snapshot must show the inline retry warning: {texts:?}"
        );
    }
}
