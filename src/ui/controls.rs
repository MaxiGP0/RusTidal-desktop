//! Shared interactive controls with consistent hover, pressed, disabled and
//! keyboard-focus treatment.
//!
//! egui's explicit `Button::fill` overrides hover feedback, so the styled
//! variants here temporarily install state-specific [`WidgetVisuals`] in a
//! child scope and let egui paint through its normal interaction states. This
//! keeps accessibility metadata and keyboard activation intact.

use eframe::egui::{
    self, Color32, CornerRadius, CursorIcon, Response, RichText, Stroke, StrokeKind, Ui,
    style::WidgetVisuals,
};

use crate::ui::theme;

/// Semantic button variants used across the app.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ButtonVariant {
    Primary,
    Secondary,
    Ghost,
    Danger,
}

impl ButtonVariant {
    fn visuals(self, enabled: bool) -> [WidgetVisuals; 4] {
        // Order: idle, hovered, active/pressed, disabled.
        let radius = CornerRadius::same(theme::RADIUS_MD);
        let disabled = WidgetVisuals {
            bg_fill: theme::SURFACE,
            weak_bg_fill: theme::SURFACE,
            bg_stroke: Stroke::new(1.0, theme::BORDER),
            fg_stroke: Stroke::new(1.0, theme::TEXT_MUTED),
            corner_radius: radius,
            expansion: 0.0,
        };
        if !enabled {
            return [disabled; 4];
        }
        match self {
            ButtonVariant::Primary => [
                widget(theme::ACCENT, theme::BG, Stroke::NONE, radius),
                widget(theme::ACCENT_HOVER, theme::BG, Stroke::NONE, radius),
                widget(theme::ACCENT_PRESSED, theme::BG, Stroke::NONE, radius),
                disabled,
            ],
            ButtonVariant::Secondary => [
                widget(
                    theme::SURFACE_ELEVATED,
                    theme::TEXT,
                    Stroke::new(1.0, theme::BORDER_STRONG),
                    radius,
                ),
                widget(
                    theme::SURFACE_HOVER,
                    theme::TEXT,
                    Stroke::new(1.0, theme::BORDER_STRONG),
                    radius,
                ),
                widget(
                    theme::ACTIVE_FILL,
                    theme::TEXT,
                    Stroke::new(1.0, theme::ACCENT),
                    radius,
                ),
                disabled,
            ],
            ButtonVariant::Ghost => [
                widget(
                    Color32::TRANSPARENT,
                    theme::TEXT_SECONDARY,
                    Stroke::NONE,
                    radius,
                ),
                widget(
                    theme::SURFACE_HOVER,
                    theme::TEXT,
                    Stroke::new(1.0, theme::BORDER),
                    radius,
                ),
                widget(
                    theme::ACTIVE_FILL,
                    theme::TEXT,
                    Stroke::new(1.0, theme::BORDER_STRONG),
                    radius,
                ),
                disabled,
            ],
            ButtonVariant::Danger => [
                widget(
                    theme::SURFACE_ELEVATED,
                    theme::ERROR,
                    Stroke::new(1.0, theme::ERROR.gamma_multiply(0.55)),
                    radius,
                ),
                widget(
                    theme::ERROR_SOFT,
                    theme::ERROR,
                    Stroke::new(1.0, theme::ERROR),
                    radius,
                ),
                widget(
                    Color32::from_rgb(0x3B, 0x1B, 0x23),
                    theme::TEXT,
                    Stroke::new(1.5, theme::ERROR),
                    radius,
                ),
                disabled,
            ],
        }
    }
}

fn widget(fill: Color32, text: Color32, stroke: Stroke, radius: CornerRadius) -> WidgetVisuals {
    WidgetVisuals {
        bg_fill: fill,
        weak_bg_fill: fill,
        bg_stroke: stroke,
        fg_stroke: Stroke::new(1.0, text),
        corner_radius: radius,
        expansion: 0.0,
    }
}

fn install_visuals(style: &mut egui::Style, states: [WidgetVisuals; 4]) {
    style.visuals.widgets.inactive = states[0];
    style.visuals.widgets.hovered = states[1];
    style.visuals.widgets.active = states[2];
    style.visuals.widgets.open = states[1];
    // Disabled widgets keep the disabled look even if egui still reports hover.
    style.visuals.widgets.noninteractive = WidgetVisuals {
        bg_fill: states[3].bg_fill,
        weak_bg_fill: states[3].weak_bg_fill,
        bg_stroke: states[3].bg_stroke,
        fg_stroke: states[3].fg_stroke,
        corner_radius: states[3].corner_radius,
        expansion: 0.0,
    };
}

fn with_style<R>(ui: &mut Ui, style: egui::Style, add: impl FnOnce(&mut Ui) -> R) -> R {
    let original = ui.style().clone();
    ui.set_style(style);
    let result = add(ui);
    ui.set_style(original);
    result
}

fn label_font(variant: ButtonVariant, small: bool) -> egui::FontId {
    match (variant, small) {
        (ButtonVariant::Ghost, _) => theme::regular(if small { 12.5 } else { 13.5 }),
        (_, true) => theme::semibold(12.5),
        (_, false) => theme::semibold(13.5),
    }
}

/// Standard button (`34 px` min height) with real hover/pressed feedback.
pub fn button(ui: &mut Ui, label: &str, variant: ButtonVariant, enabled: bool) -> Response {
    styled_button(ui, label, variant, enabled, false)
}

/// Compact button (`28 px` min height) for row actions and secondary controls.
pub fn small_button(ui: &mut Ui, label: &str, variant: ButtonVariant, enabled: bool) -> Response {
    styled_button(ui, label, variant, enabled, true)
}

fn styled_button(
    ui: &mut Ui,
    label: &str,
    variant: ButtonVariant,
    enabled: bool,
    small: bool,
) -> Response {
    let states = variant.visuals(enabled);
    let font = label_font(variant, small);
    let text = RichText::new(label.to_owned()).font(font);
    let mut style = ui.style().as_ref().clone();
    install_visuals(&mut style, states);
    if !enabled {
        // Disabled controls never advertise pointer interactivity.
        style.visuals.interact_cursor = None;
    }
    if small {
        style.spacing.button_padding = egui::vec2(10.0, 5.0);
    }
    let min_height = if small { 28.0 } else { 34.0 };
    let response = with_style(ui, style, |ui| {
        let button = egui::Button::new(text)
            .corner_radius(CornerRadius::same(theme::RADIUS_MD))
            .min_size(egui::vec2(0.0, min_height))
            // Keep the whole label on one line so `horizontal_wrapped`
            // moves the entire button to the next row instead of squeezing
            // its text into one-character columns.
            .wrap_mode(egui::TextWrapMode::Extend);
        ui.add_enabled(enabled, button)
    });
    if enabled {
        pointer_on_hover(ui, &response);
    }
    focus_ring(ui, &response, response.rect, theme::RADIUS_MD);
    response
}

/// Tab/pill toggle used by Search, Library, artist tabs and the right panel.
/// The selected tab uses a tinted accent surface and accent text; unselected
/// tabs stay quiet until hovered.
pub fn tab_button(ui: &mut Ui, label: &str, selected: bool) -> Response {
    let radius = CornerRadius::same(theme::RADIUS_MD);
    let states = if selected {
        [
            widget(
                theme::ACCENT_SOFT,
                theme::ACCENT,
                Stroke::new(1.0, theme::accent_outline()),
                radius,
            ),
            widget(
                theme::ACTIVE_FILL,
                theme::ACCENT_HOVER,
                Stroke::new(1.0, theme::ACCENT),
                radius,
            ),
            widget(
                theme::ACTIVE_FILL,
                theme::ACCENT_HOVER,
                Stroke::new(1.5, theme::ACCENT),
                radius,
            ),
            widget(
                theme::SURFACE,
                theme::TEXT_MUTED,
                Stroke::new(1.0, theme::BORDER),
                radius,
            ),
        ]
    } else {
        [
            widget(
                Color32::TRANSPARENT,
                theme::TEXT_SECONDARY,
                Stroke::NONE,
                radius,
            ),
            widget(
                theme::SURFACE_ELEVATED,
                theme::TEXT,
                Stroke::new(1.0, theme::BORDER),
                radius,
            ),
            widget(
                theme::SURFACE_HOVER,
                theme::TEXT,
                Stroke::new(1.0, theme::BORDER_STRONG),
                radius,
            ),
            widget(
                theme::SURFACE,
                theme::TEXT_MUTED,
                Stroke::new(1.0, theme::BORDER),
                radius,
            ),
        ]
    };
    let mut style = ui.style().as_ref().clone();
    install_visuals(&mut style, states);
    style.spacing.button_padding = egui::vec2(12.0, 6.0);
    let response = with_style(ui, style, |ui| {
        ui.add(
            egui::Button::new(RichText::new(label.to_owned()).font(if selected {
                theme::semibold(13.5)
            } else {
                theme::regular(13.5)
            }))
            .corner_radius(radius)
            .min_size(egui::vec2(0.0, 30.0)),
        )
    });
    pointer_on_hover(ui, &response);
    focus_ring(ui, &response, response.rect, theme::RADIUS_MD);
    response
}

/// Radio option with pointer cursor and visible keyboard focus.
pub fn radio_value<Value: PartialEq>(
    ui: &mut Ui,
    current: &mut Value,
    selected: Value,
    label: impl Into<egui::WidgetText>,
) -> Response {
    let response = ui.radio_value(current, selected, label);
    pointer_on_hover(ui, &response);
    focus_ring(ui, &response, response.rect, theme::RADIUS_SM);
    response
}

/// Checkbox with pointer cursor and visible keyboard focus.
pub fn checkbox(ui: &mut Ui, checked: &mut bool, label: impl Into<egui::WidgetText>) -> Response {
    let response = ui.checkbox(checked, label);
    pointer_on_hover(ui, &response);
    focus_ring(ui, &response, response.rect, theme::RADIUS_SM);
    response
}

/// Slider with a slim groove, cyan fill, visible handle and pointer cursor.
/// Keeps `egui::Slider` keyboard/accessibility behavior intact.
pub fn slider(
    ui: &mut Ui,
    value: &mut f64,
    range: std::ops::RangeInclusive<f64>,
    enabled: bool,
) -> Response {
    let mut style = ui.style().as_ref().clone();
    style.spacing.interact_size.y = 22.0;
    style.spacing.slider_rail_height = 4.0;
    style.visuals.selection.bg_fill = if enabled {
        theme::ACCENT
    } else {
        theme::TEXT_MUTED.gamma_multiply(0.4)
    };
    style.visuals.selection.stroke = Stroke::new(1.0, theme::ACCENT_HOVER);
    style.visuals.handle_shape = egui::style::HandleShape::Circle;
    style.visuals.widgets.inactive = WidgetVisuals {
        bg_fill: theme::groove(),
        weak_bg_fill: theme::groove(),
        bg_stroke: Stroke::NONE,
        fg_stroke: Stroke::new(
            1.5,
            if enabled {
                theme::TEXT
            } else {
                theme::TEXT_MUTED
            },
        ),
        corner_radius: CornerRadius::same(3),
        expansion: 0.0,
    };
    style.visuals.widgets.hovered = WidgetVisuals {
        bg_fill: theme::TEXT,
        weak_bg_fill: theme::TEXT,
        bg_stroke: Stroke::NONE,
        fg_stroke: Stroke::new(2.0, theme::ACCENT),
        corner_radius: CornerRadius::same(3),
        expansion: 1.0,
    };
    style.visuals.widgets.active = WidgetVisuals {
        bg_fill: theme::ACCENT_HOVER,
        weak_bg_fill: theme::ACCENT_HOVER,
        bg_stroke: Stroke::NONE,
        fg_stroke: Stroke::new(2.0, theme::BG),
        corner_radius: CornerRadius::same(3),
        expansion: 1.0,
    };
    if !enabled {
        style.visuals.interact_cursor = None;
    }
    let response = with_style(ui, style, |ui| {
        ui.add_enabled(enabled, egui::Slider::new(value, range).show_value(false))
    });
    if enabled {
        pointer_on_hover(ui, &response);
    }
    response
}

/// Accent text link (e.g. "Show more") with pointer cursor and hover color.
pub fn link(ui: &mut Ui, label: &str) -> Response {
    let radius = CornerRadius::same(theme::RADIUS_SM);
    let states = [
        widget(Color32::TRANSPARENT, theme::ACCENT, Stroke::NONE, radius),
        widget(
            theme::ACCENT_SOFT,
            theme::ACCENT_HOVER,
            Stroke::NONE,
            radius,
        ),
        widget(
            theme::ACTIVE_FILL,
            theme::ACCENT_HOVER,
            Stroke::NONE,
            radius,
        ),
        widget(
            Color32::TRANSPARENT,
            theme::TEXT_MUTED,
            Stroke::NONE,
            radius,
        ),
    ];
    let mut style = ui.style().as_ref().clone();
    install_visuals(&mut style, states);
    style.spacing.button_padding = egui::vec2(3.0, 1.0);
    let response = with_style(ui, style, |ui| {
        ui.add(
            egui::Button::new(RichText::new(label.to_owned()).font(theme::semibold(12.5)))
                .frame(false)
                .corner_radius(radius),
        )
    });
    pointer_on_hover(ui, &response);
    focus_ring(ui, &response, response.rect, theme::RADIUS_SM);
    response
}

/// Frameless text link with custom typography/colors (used by dock metadata
/// and inline entity links). Keeps button semantics (focus, Enter/Space) and
/// truncates to the available width.
pub fn text_link(
    ui: &mut Ui,
    label: &str,
    font: egui::FontId,
    color: Color32,
    hover_color: Color32,
) -> Response {
    let radius = CornerRadius::same(4);
    let states = [
        widget(Color32::TRANSPARENT, color, Stroke::NONE, radius),
        widget(Color32::TRANSPARENT, hover_color, Stroke::NONE, radius),
        widget(Color32::TRANSPARENT, hover_color, Stroke::NONE, radius),
        widget(
            Color32::TRANSPARENT,
            theme::TEXT_MUTED,
            Stroke::NONE,
            radius,
        ),
    ];
    let mut style = ui.style().as_ref().clone();
    install_visuals(&mut style, states);
    style.spacing.button_padding = egui::vec2(0.0, 0.0);
    // Size the link to its text (the dock places it in a compact slot); the
    // default 40x34 interact size would overflow those text-height rows.
    style.spacing.interact_size = egui::vec2(0.0, 0.0);
    let response = with_style(ui, style, |ui| {
        ui.add(
            egui::Button::new(RichText::new(label.to_owned()).font(font))
                .frame(false)
                .truncate()
                .corner_radius(radius),
        )
    });
    pointer_on_hover(ui, &response);
    focus_ring(ui, &response, response.rect, 4);
    response
}

/// Small square glyph button (overflow `⋯`, row controls `↑ ↓ ✕`) with real
/// hover/pressed/focus states and keyboard activation inherited from egui's
/// `Button`.
pub fn icon_glyph_button(ui: &mut Ui, glyph: &str, size: f32, enabled: bool) -> Response {
    let radius = CornerRadius::same(theme::RADIUS_SM);
    let disabled = widget(
        Color32::TRANSPARENT,
        theme::TEXT_MUTED,
        Stroke::NONE,
        radius,
    );
    let states = if enabled {
        [
            widget(
                Color32::TRANSPARENT,
                theme::TEXT_SECONDARY,
                Stroke::NONE,
                radius,
            ),
            widget(
                theme::SURFACE_HOVER,
                theme::TEXT,
                Stroke::new(1.0, theme::BORDER),
                radius,
            ),
            widget(
                theme::ACTIVE_FILL,
                theme::TEXT,
                Stroke::new(1.0, theme::BORDER_STRONG),
                radius,
            ),
            disabled,
        ]
    } else {
        [disabled; 4]
    };
    let mut style = ui.style().as_ref().clone();
    install_visuals(&mut style, states);
    style.spacing.button_padding = egui::vec2(2.0, 2.0);
    if !enabled {
        style.visuals.interact_cursor = None;
    }
    let response = with_style(ui, style, |ui| {
        ui.add_enabled(
            enabled,
            egui::Button::new(RichText::new(glyph.to_owned()).font(theme::regular(16.0)))
                .corner_radius(radius)
                .min_size(egui::vec2(size, size)),
        )
    });
    if enabled {
        pointer_on_hover(ui, &response);
    }
    focus_ring(ui, &response, response.rect, theme::RADIUS_SM);
    response
}

/// Sets the pointing-hand cursor while an enabled response is hovered.
pub fn pointer_on_hover(ui: &Ui, response: &Response) {
    if response.enabled() && response.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
    }
}

/// Paints a 1.5 px accent ring around a keyboard-focused control.
pub fn focus_ring(ui: &Ui, response: &Response, rect: egui::Rect, radius: u8) {
    if !response.has_focus() {
        return;
    }
    ui.painter().rect_stroke(
        rect.expand(1.5),
        CornerRadius::same(radius.saturating_add(2)),
        theme::focus_stroke(),
        StrokeKind::Inside,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input() -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(800.0, 600.0),
            )),
            ..Default::default()
        }
    }

    #[test]
    fn button_variants_have_distinct_hover_and_pressed_states() {
        for variant in [
            ButtonVariant::Primary,
            ButtonVariant::Secondary,
            ButtonVariant::Ghost,
            ButtonVariant::Danger,
        ] {
            let v = variant.visuals(true);
            assert_ne!(v[0].bg_fill, v[1].bg_fill, "{variant:?} hover must differ");
            assert_ne!(
                v[1].bg_fill, v[2].bg_fill,
                "{variant:?} pressed must differ"
            );
            let d = variant.visuals(false);
            assert_eq!(d[0], d[1], "disabled {variant:?} must not hover");
            assert_eq!(d[0], d[2], "disabled {variant:?} must not press");
        }
    }

    #[test]
    fn controls_render_in_all_variants_without_panicking() {
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        let output = ctx.run_ui(input(), |ui| {
            for (index, variant) in [
                ButtonVariant::Primary,
                ButtonVariant::Secondary,
                ButtonVariant::Ghost,
                ButtonVariant::Danger,
            ]
            .into_iter()
            .enumerate()
            {
                let label = format!("Button {index}");
                let _ = button(ui, &label, variant, true);
                let _ = small_button(ui, &label, variant, true);
                let _ = button(ui, &label, variant, false);
            }
            let _ = tab_button(ui, "Tracks", true);
            let _ = tab_button(ui, "Albums", false);
            let mut chosen = true;
            let _ = radio_value(ui, &mut chosen, true, "Radio");
            let _ = checkbox(ui, &mut true, "Checkbox");
            let mut value = 0.5;
            let _ = slider(ui, &mut value, 0.0..=1.0, true);
            let _ = link(ui, "Show more");
        });
        output.drop_without_applying_deltas();
    }

    #[test]
    fn pointer_on_hover_ignores_disabled_responses() {
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        let output = ctx.run_ui(input(), |ui| {
            let response = ui.add_enabled(
                false,
                egui::Label::new("Disabled").sense(egui::Sense::click()),
            );
            assert!(!response.enabled());
            pointer_on_hover(ui, &response);
        });
        output.drop_without_applying_deltas();
    }

    #[test]
    fn wrapped_action_row_breaks_between_whole_buttons() {
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        let mut rects = Vec::new();
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(360.0, 300.0),
            )),
            ..Default::default()
        };
        let output = ctx.run_ui(raw, |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                ui.set_max_width(340.0);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = egui::vec2(8.0, 8.0);
                    rects.push(button(ui, "Reproducir", ButtonVariant::Primary, true).rect);
                    rects.push(
                        button(
                            ui,
                            "Reproducir a continuación",
                            ButtonVariant::Secondary,
                            true,
                        )
                        .rect,
                    );
                    rects.push(button(ui, "Añadir a la cola", ButtonVariant::Secondary, true).rect);
                    rects.push(button(ui, "Descargar", ButtonVariant::Secondary, true).rect);
                });
            });
        });
        output.drop_without_applying_deltas();
        assert_eq!(rects.len(), 4);
        // Every button stays a single-line control (no vertical text column).
        for rect in &rects {
            assert!(
                rect.height() <= 36.0,
                "button must stay single-line, got {rect:?}"
            );
            assert!(rect.width() >= 70.0, "button must keep its width: {rect:?}");
        }
        // At least one pair must be on different rows because the labels cannot
        // all fit in 340 px, and wrapped rows start again at the left edge.
        assert!(
            rects.iter().any(|r| (r.top() - rects[0].top()).abs() > 1.0),
            "expected wrapped rows, got {rects:?}"
        );
        assert!(
            rects.windows(2).any(|pair| {
                pair[1].top() > pair[0].top() + 1.0
                    && (pair[1].left() - rects[0].left()).abs() < 1.0
            }),
            "wrapped button must start at the row's left edge: {rects:?}"
        );
    }
}
