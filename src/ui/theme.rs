//! Dark theme tokens, typography and [`apply`] for Tidal Desktop.
//!
//! All colors and radii used by the UI are centralized here.

use std::collections::BTreeMap;
use std::sync::Arc;

use eframe::egui::style::WidgetVisuals;
use eframe::egui::{
    self, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Margin, Spacing,
    Stroke, TextStyle, Theme, ThemePreference, Vec2, Visuals,
};

// --- Design tokens (exact values from the design spec) ----------------------

/// App background. `#0A0A0C`
pub const BG: Color32 = Color32::from_rgb(0x0A, 0x0A, 0x0C);
/// Panels and cards. `#141418`
pub const SURFACE: Color32 = Color32::from_rgb(0x14, 0x14, 0x18);
/// Raised surfaces: now-playing bar, hover states, inputs. `#1C1C22`
pub const SURFACE_ELEVATED: Color32 = Color32::from_rgb(0x1C, 0x1C, 0x22);
/// Primary text. `#F2F2F5`
pub const TEXT: Color32 = Color32::from_rgb(0xF2, 0xF2, 0xF5);
/// Secondary text and icons. `#9A9AA8`
pub const TEXT_SECONDARY: Color32 = Color32::from_rgb(0x9A, 0x9A, 0xA8);
/// Accent / brand cyan. `#3DD6F5`
pub const ACCENT: Color32 = Color32::from_rgb(0x3D, 0xD6, 0xF5);
/// Error red. `#FF5C6C`
pub const ERROR: Color32 = Color32::from_rgb(0xFF, 0x5C, 0x6C);
/// Success green. `#4ADE80`
pub const SUCCESS: Color32 = Color32::from_rgb(0x4A, 0xDE, 0x80);

// --- Derived tones (built from the tokens above) ----------------------------

const HOVER_FILL: Color32 = Color32::from_rgb(0x26, 0x26, 0x2F);
const ACTIVE_FILL: Color32 = Color32::from_rgb(0x2E, 0x2E, 0x3A);
/// Skeleton placeholder bars.
const SKELETON: Color32 = Color32::from_rgb(0x2A, 0x2A, 0x35);
/// Progress/volume grooves.
const GROOVE: Color32 = Color32::from_rgb(0x2E, 0x2E, 0x3A);
/// Translucent accent for text selection: [`ACCENT`] at 25% alpha (premultiplied).
const SELECTION_FILL: Color32 = Color32::from_rgba_premultiplied(0x0F, 0x35, 0x3D, 0x40);

// --- Radii (8–12 px) and metrics --------------------------------------------

pub const RADIUS_SM: u8 = 8;
pub const RADIUS_MD: u8 = 10;
pub const RADIUS_LG: u8 = 12;

// --- Typography --------------------------------------------------------------

const FONT_REGULAR: &str = "Inter";
const FONT_SEMIBOLD: &str = "Inter-SemiBold";

const INTER_REGULAR: &[u8] = include_bytes!("../../assets/fonts/Inter-Regular.ttf");
const INTER_SEMIBOLD: &[u8] = include_bytes!("../../assets/fonts/Inter-SemiBold.ttf");

/// Font family backed by the bundled Inter SemiBold face (for headings, logo
/// and emphasized labels). Use [`semibold`] to build a [`FontId`] directly.
pub fn semibold_family() -> FontFamily {
    FontFamily::Name(FONT_SEMIBOLD.into())
}

/// Inter Regular at `size` px.
pub fn regular(size: f32) -> FontId {
    FontId::new(size, FontFamily::Proportional)
}

/// Inter SemiBold at `size` px.
pub fn semibold(size: f32) -> FontId {
    FontId::new(size, semibold_family())
}

/// Skeleton bar color for placeholders.
pub(crate) const fn skeleton() -> Color32 {
    SKELETON
}

/// Groove color for progress/volume tracks.
pub(crate) const fn groove() -> Color32 {
    GROOVE
}

fn install_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();

    fonts.font_data.insert(
        FONT_REGULAR.to_owned(),
        Arc::new(FontData::from_static(INTER_REGULAR)),
    );
    fonts.font_data.insert(
        FONT_SEMIBOLD.to_owned(),
        Arc::new(FontData::from_static(INTER_SEMIBOLD)),
    );

    // Inter becomes the primary proportional face; egui's bundled fonts stay
    // behind it as fallbacks for glyphs Inter does not cover.
    fonts
        .families
        .entry(FontFamily::Proportional)
        .or_default()
        .insert(0, FONT_REGULAR.to_owned());
    fonts.families.insert(
        semibold_family(),
        vec![FONT_SEMIBOLD.to_owned(), FONT_REGULAR.to_owned()],
    );

    ctx.set_fonts(fonts);
}

fn text_styles() -> BTreeMap<TextStyle, FontId> {
    let mut styles = egui::style::default_text_styles();
    styles.insert(TextStyle::Small, regular(11.0));
    styles.insert(TextStyle::Body, regular(14.0));
    styles.insert(TextStyle::Button, regular(14.0));
    styles.insert(TextStyle::Heading, semibold(22.0));
    styles
}

fn spacing() -> Spacing {
    let mut spacing = Spacing {
        item_spacing: Vec2::new(8.0, 8.0),
        button_padding: Vec2::new(14.0, 8.0),
        window_margin: Margin::same(16),
        menu_margin: Margin::same(8),
        interact_size: Vec2::new(40.0, 34.0),
        indent: 18.0,
        ..Default::default()
    };
    spacing.scroll.bar_width = 8.0;
    spacing
}

fn dark_visuals() -> Visuals {
    let mut v = Visuals::dark();
    v.dark_mode = true;
    v.override_text_color = None;
    v.weak_text_color = Some(TEXT_SECONDARY);

    v.panel_fill = BG;
    v.window_fill = SURFACE;
    v.window_stroke = Stroke::new(1.0, SURFACE_ELEVATED);
    v.window_corner_radius = CornerRadius::same(RADIUS_LG);
    v.menu_corner_radius = CornerRadius::same(RADIUS_MD);

    v.faint_bg_color = SURFACE;
    v.extreme_bg_color = SURFACE_ELEVATED;
    v.text_edit_bg_color = Some(SURFACE);
    v.hyperlink_color = ACCENT;
    v.error_fg_color = ERROR;
    v.selection.bg_fill = SELECTION_FILL;
    v.selection.stroke = Stroke::new(1.0, ACCENT);

    v.widgets.noninteractive = WidgetVisuals {
        bg_fill: SURFACE,
        weak_bg_fill: SURFACE,
        bg_stroke: Stroke::new(1.0, SURFACE_ELEVATED),
        fg_stroke: Stroke::new(1.0, TEXT),
        corner_radius: CornerRadius::same(RADIUS_MD),
        expansion: 0.0,
    };
    v.widgets.inactive = WidgetVisuals {
        bg_fill: SURFACE_ELEVATED,
        weak_bg_fill: SURFACE_ELEVATED,
        bg_stroke: Stroke::NONE,
        fg_stroke: Stroke::new(1.0, TEXT),
        corner_radius: CornerRadius::same(RADIUS_SM),
        expansion: 0.0,
    };
    v.widgets.hovered = WidgetVisuals {
        bg_fill: HOVER_FILL,
        weak_bg_fill: HOVER_FILL,
        bg_stroke: Stroke::new(1.0, ACCENT.gamma_multiply(0.5)),
        fg_stroke: Stroke::new(1.0, TEXT),
        corner_radius: CornerRadius::same(RADIUS_SM),
        expansion: 0.0,
    };
    v.widgets.active = WidgetVisuals {
        bg_fill: ACTIVE_FILL,
        weak_bg_fill: ACTIVE_FILL,
        bg_stroke: Stroke::new(1.0, ACCENT),
        fg_stroke: Stroke::new(1.0, TEXT),
        corner_radius: CornerRadius::same(RADIUS_SM),
        expansion: 0.0,
    };
    v.widgets.open = WidgetVisuals {
        bg_fill: SURFACE_ELEVATED,
        weak_bg_fill: SURFACE_ELEVATED,
        bg_stroke: Stroke::new(1.0, ACCENT.gamma_multiply(0.5)),
        fg_stroke: Stroke::new(1.0, TEXT),
        corner_radius: CornerRadius::same(RADIUS_SM),
        expansion: 0.0,
    };
    v.slider_trailing_fill = true;
    v
}

/// Applies the Tidal Desktop dark theme (Inter fonts, colors, radii, spacing)
/// to `ctx`. Safe to call once at startup from [`eframe::CreationContext`].
pub fn apply(ctx: &egui::Context) {
    install_fonts(ctx);
    ctx.set_theme(ThemePreference::Dark);

    let mut style = (*ctx.style_of(Theme::Dark)).clone();
    style.visuals = dark_visuals();
    style.spacing = spacing();
    style.text_styles = text_styles();
    style.animation_time = 0.15;

    // v1 ships a single dark theme: keep both theme slots dark so popups never
    // flicker to egui's default light palette.
    ctx.set_style_of(Theme::Dark, style.clone());
    ctx.set_style_of(Theme::Light, style);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colors_match_design_tokens() {
        assert_eq!(BG.to_array(), [0x0A, 0x0A, 0x0C, 0xFF]);
        assert_eq!(SURFACE.to_array(), [0x14, 0x14, 0x18, 0xFF]);
        assert_eq!(SURFACE_ELEVATED.to_array(), [0x1C, 0x1C, 0x22, 0xFF]);
        assert_eq!(TEXT.to_array(), [0xF2, 0xF2, 0xF5, 0xFF]);
        assert_eq!(TEXT_SECONDARY.to_array(), [0x9A, 0x9A, 0xA8, 0xFF]);
        assert_eq!(ACCENT.to_array(), [0x3D, 0xD6, 0xF5, 0xFF]);
        assert_eq!(ERROR.to_array(), [0xFF, 0x5C, 0x6C, 0xFF]);
        assert_eq!(SUCCESS.to_array(), [0x4A, 0xDE, 0x80, 0xFF]);
    }

    #[test]
    fn apply_sets_dark_visuals_inter_fonts_and_radii() {
        let ctx = egui::Context::default();
        apply(&ctx);

        assert_eq!(ctx.theme(), Theme::Dark);
        let style = ctx.style_of(Theme::Dark);
        assert!(style.visuals.dark_mode);
        assert_eq!(style.visuals.panel_fill, BG);
        assert_eq!(style.visuals.window_fill, SURFACE);
        assert_eq!(style.visuals.faint_bg_color, SURFACE);
        assert_eq!(style.visuals.extreme_bg_color, SURFACE_ELEVATED);
        assert_eq!(style.visuals.widgets.noninteractive.fg_stroke.color, TEXT);
        assert_eq!(
            style.visuals.widgets.noninteractive.corner_radius.nw,
            RADIUS_MD
        );
        assert_eq!(style.visuals.widgets.inactive.corner_radius.nw, RADIUS_SM);
        assert_eq!(style.visuals.window_corner_radius.nw, RADIUS_LG);
        assert!((8..=12).contains(&RADIUS_SM) && (8..=12).contains(&RADIUS_LG));

        assert_eq!(
            style.text_styles[&TextStyle::Body].family,
            FontFamily::Proportional
        );
        assert_eq!(
            style.text_styles[&TextStyle::Heading].family,
            semibold_family()
        );
    }
}
