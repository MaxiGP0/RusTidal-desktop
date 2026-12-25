//! Transient toast notifications (bottom-left, above the now-playing bar).
//!
//! Every visible label comes from [`crate::i18n::strings`]; this module only
//! renders localized text supplied by the caller.

use std::time::{Duration, Instant};

use eframe::egui::{self, Align2, CornerRadius, Margin, RichText, Sense, Stroke};

use crate::app::App;
use crate::ui::theme;

/// How long a toast stays visible before it expires.
pub const TOAST_LIFETIME: Duration = Duration::from_secs(4);
/// Maximum number of stacked toasts; older ones are dropped first.
pub const MAX_TOASTS: usize = 4;
/// Gap between the toast stack and the window edges / now-playing bar.
pub const TOAST_MARGIN: f32 = 16.0;
/// Maximum width of a toast stack so long messages wrap instead of overflowing.
pub const TOAST_MAX_WIDTH: f32 = 380.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToastLevel {
    Info,
    Success,
    Error,
}

#[derive(Clone, Debug)]
pub struct Toast {
    pub level: ToastLevel,
    pub text: String,
    pub created: Instant,
}

#[derive(Default)]
pub struct ToastState {
    pub items: Vec<Toast>,
}

impl ToastState {
    /// Appends a toast created now, trimming the oldest entries beyond
    /// [`MAX_TOASTS`].
    pub fn push(&mut self, level: ToastLevel, text: impl Into<String>) {
        self.items.push(Toast {
            level,
            text: text.into(),
            created: Instant::now(),
        });
        if self.items.len() > MAX_TOASTS {
            let overflow = self.items.len() - MAX_TOASTS;
            self.items.drain(..overflow);
        }
    }

    /// Drops every toast whose [`TOAST_LIFETIME`] elapsed at `now`.
    pub fn expire(&mut self, now: Instant) {
        self.items
            .retain(|toast| now.saturating_duration_since(toast.created) < TOAST_LIFETIME);
    }

    /// Removes all toasts immediately (session end / account switch).
    pub fn clear(&mut self) {
        self.items.clear();
    }

    /// Time until the next toast expires, used to wake an idle UI so toasts
    /// disappear even when nothing else requests repaints.
    pub fn next_expiry_in(&self, now: Instant) -> Option<Duration> {
        self.items
            .iter()
            .map(|toast| (toast.created + TOAST_LIFETIME).saturating_duration_since(now))
            .min()
    }
}

/// Accent color associated with a toast level.
pub fn level_color(level: ToastLevel) -> egui::Color32 {
    match level {
        ToastLevel::Info => theme::ACCENT,
        ToastLevel::Success => theme::SUCCESS,
        ToastLevel::Error => theme::ERROR,
    }
}

/// Expires elapsed toasts, paints the remaining stack bottom-left above the
/// now-playing bar and schedules a repaint at the next expiration so toasts
/// vanish even while the app is idle.
pub fn show(ctx: &egui::Context, app: &mut App) {
    let now = Instant::now();
    app.toasts.expire(now);
    if app.toasts.items.is_empty() {
        return;
    }
    if let Some(remaining) = app.toasts.next_expiry_in(now) {
        ctx.request_repaint_after(remaining.max(Duration::from_millis(1)));
    }
    let bottom_offset = -(crate::ui::now_playing::NOW_PLAYING_HEIGHT + TOAST_MARGIN);
    egui::Area::new(egui::Id::unique("app_toasts"))
        .anchor(Align2::LEFT_BOTTOM, [TOAST_MARGIN, bottom_offset])
        .order(egui::Order::Foreground)
        .fade_in(false)
        .interactable(false)
        .show(ctx, |ui| {
            ui.set_max_width(TOAST_MAX_WIDTH);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 8.0;
                for toast in &app.toasts.items {
                    let color = level_color(toast.level);
                    egui::Frame::new()
                        .fill(theme::SURFACE_ELEVATED)
                        .stroke(Stroke::new(1.0, color))
                        .corner_radius(CornerRadius::same(theme::RADIUS_MD))
                        .inner_margin(Margin::symmetric(14, 10))
                        .show(ui, |ui| {
                            ui.set_max_width(TOAST_MAX_WIDTH - 28.0);
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 10.0;
                                let (dot, _) =
                                    ui.allocate_exact_size(egui::Vec2::splat(10.0), Sense::hover());
                                ui.painter().circle_filled(dot.center(), 4.0, color);
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(&toast.text)
                                            .font(theme::regular(13.0))
                                            .color(theme::TEXT),
                                    )
                                    .wrap(),
                                );
                            });
                        });
                }
            });
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::{self, Shape};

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

    fn raw_input() -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1024.0, 768.0),
            )),
            ..Default::default()
        }
    }

    /// Runs a sizing frame (new egui areas are invisible on their first frame
    /// and request an immediate repaint) followed by two visible frames so the
    /// reported repaint delay reflects the toast expiration timer.
    fn frame(ctx: &egui::Context, app: &mut App) -> egui::FullOutput {
        for _ in 0..2 {
            let output = ctx.run_ui(raw_input(), |ui| {
                show(ui.ctx(), app);
            });
            output.drop_without_applying_deltas();
        }
        ctx.run_ui(raw_input(), |ui| {
            show(ui.ctx(), app);
        })
    }

    #[test]
    fn toasts_expire_after_four_seconds() {
        let mut state = ToastState::default();
        let created = Instant::now();
        state.push(ToastLevel::Info, "saved to queue");
        state.items[0].created = created;

        state.expire(created + Duration::from_millis(3999));
        assert_eq!(state.items.len(), 1, "a toast stays visible before 4 s");

        state.expire(created + Duration::from_secs(4));
        assert!(
            state.items.is_empty(),
            "a toast must disappear once its 4 s lifetime elapses"
        );
    }

    #[test]
    fn toast_push_preserves_order_levels_and_bounds_stack() {
        let mut state = ToastState::default();
        state.push(ToastLevel::Info, "first");
        state.push(ToastLevel::Success, "second");
        state.push(ToastLevel::Error, "third");
        state.push(ToastLevel::Info, "fourth");
        state.push(ToastLevel::Error, "fifth");

        let texts: Vec<&str> = state.items.iter().map(|t| t.text.as_str()).collect();
        assert_eq!(texts, vec!["second", "third", "fourth", "fifth"]);
        let levels: Vec<ToastLevel> = state.items.iter().map(|t| t.level).collect();
        assert_eq!(
            levels,
            vec![
                ToastLevel::Success,
                ToastLevel::Error,
                ToastLevel::Info,
                ToastLevel::Error
            ]
        );
        assert_eq!(state.items.len(), MAX_TOASTS);
    }

    #[test]
    fn toast_expire_only_removes_elapsed_items() {
        let mut state = ToastState::default();
        let base = Instant::now();
        state.push(ToastLevel::Info, "old");
        state.push(ToastLevel::Success, "fresh");
        state.items[0].created = base;
        state.items[1].created = base + Duration::from_secs(1);

        state.expire(base + Duration::from_secs(4));
        let texts: Vec<&str> = state.items.iter().map(|t| t.text.as_str()).collect();
        assert_eq!(texts, vec!["fresh"]);

        state.expire(base + Duration::from_secs(5));
        assert!(state.items.is_empty());
    }

    #[test]
    fn toast_show_renders_level_colors_and_requests_expiration_repaint() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = test_app(&dir);
        let ctx = egui::Context::default();

        // Empty state: nothing painted, no repaint requested by the overlay.
        let output = frame(&ctx, &mut app);
        assert!(rendered_texts(&output).is_empty());
        output.drop_without_applying_deltas();

        for (level, text, expected_color) in [
            (ToastLevel::Info, "info toast", theme::ACCENT),
            (ToastLevel::Success, "success toast", theme::SUCCESS),
            (ToastLevel::Error, "error toast", theme::ERROR),
        ] {
            app.toasts.clear();
            app.toast(level, text);
            let output = frame(&ctx, &mut app);
            let texts = rendered_texts(&output);
            assert!(
                texts.iter().any(|t| t == text),
                "{level:?} toast text missing: {texts:?}"
            );
            let colored_frame = output.shapes.iter().any(|clipped| {
                matches!(
                    &clipped.shape,
                    Shape::Rect(rect)
                        if rect.stroke.color == expected_color && rect.stroke.width > 0.0
                )
            });
            assert!(
                colored_frame,
                "{level:?} toast must use its level color {expected_color:?}"
            );
            let delay = output
                .viewport_output
                .values()
                .map(|viewport| viewport.repaint_delay)
                .min()
                .unwrap_or(Duration::MAX);
            assert!(
                delay <= TOAST_LIFETIME && !delay.is_zero(),
                "{level:?} toast must wake the UI when it expires, got {delay:?}"
            );
            output.drop_without_applying_deltas();
        }

        // An already elapsed toast is dropped by `show` and paints nothing.
        app.toasts.clear();
        app.toast(ToastLevel::Info, "stale");
        app.toasts.items[0].created = Instant::now() - TOAST_LIFETIME - Duration::from_secs(1);
        let output = frame(&ctx, &mut app);
        assert!(rendered_texts(&output).is_empty());
        assert!(app.toasts.items.is_empty());
        output.drop_without_applying_deltas();
    }
}
