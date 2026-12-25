//! Dark theme tokens, typography and [`apply`] for Tidal Desktop.
//!
//! All colors, radii and shared visual helpers used by the UI are centralized
//! here. The palette follows the "Midnight Deck" direction: deep blue-black
//! canvas, layered slate surfaces, hairline borders and a luminous cyan accent.

use std::collections::BTreeMap;
use std::sync::Arc;

use eframe::egui::epaint::{Mesh, Shadow};
use eframe::egui::style::WidgetVisuals;
use eframe::egui::{
    self, Color32, CornerRadius, CursorIcon, FontData, FontDefinitions, FontFamily, FontId, Margin,
    Pos2, Rect, Shape, Spacing, Stroke, TextStyle, Theme, ThemePreference, Vec2, Visuals,
};

use crate::covers::ArtworkPalette;

// --- Design tokens ---------------------------------------------------------

/// App background canvas. `#070B12`
pub const BG: Color32 = Color32::from_rgb(0x07, 0x0B, 0x12);
/// Panels and cards. `#0F1520`
pub const SURFACE: Color32 = Color32::from_rgb(0x0F, 0x15, 0x20);
/// Raised surfaces: now-playing dock, hover cards, inputs. `#161F2E`
pub const SURFACE_ELEVATED: Color32 = Color32::from_rgb(0x16, 0x1F, 0x2E);
/// Hovered interactive surface. `#1C2738`
pub const SURFACE_HOVER: Color32 = Color32::from_rgb(0x1C, 0x27, 0x38);
/// Pressed/active surface. `#223149`
pub const ACTIVE_FILL: Color32 = Color32::from_rgb(0x22, 0x31, 0x49);
/// Hairline borders and dividers. `#223047`
pub const BORDER: Color32 = Color32::from_rgb(0x22, 0x30, 0x47);
/// Stronger borders (hover, menus, heroes). `#2E405B`
pub const BORDER_STRONG: Color32 = Color32::from_rgb(0x2E, 0x40, 0x5B);
/// Primary text. `#F5F8FC`
pub const TEXT: Color32 = Color32::from_rgb(0xF5, 0xF8, 0xFC);
/// Secondary text and inactive icons. `#9AA9BF`
pub const TEXT_SECONDARY: Color32 = Color32::from_rgb(0x9A, 0xA9, 0xBF);
/// Tertiary captions and metadata. `#74849B`
pub const TEXT_MUTED: Color32 = Color32::from_rgb(0x74, 0x84, 0x9B);
/// Accent / brand cyan. `#3DD6F5`
pub const ACCENT: Color32 = Color32::from_rgb(0x3D, 0xD6, 0xF5);
/// Lighter cyan for hovered accent controls. `#6BE2FA`
pub const ACCENT_HOVER: Color32 = Color32::from_rgb(0x6B, 0xE2, 0xFA);
/// Pressed accent. `#22B8DB`
pub const ACCENT_PRESSED: Color32 = Color32::from_rgb(0x22, 0xB8, 0xDB);
/// Translucent accent surface (~16% cyan, premultiplied).
pub const ACCENT_SOFT: Color32 = Color32::from_rgba_premultiplied(0x0A, 0x22, 0x27, 0x29);
/// Error red. `#FF6B7A`
pub const ERROR: Color32 = Color32::from_rgb(0xFF, 0x6B, 0x7A);
/// Translucent error surface (~16% red, premultiplied).
pub const ERROR_SOFT: Color32 = Color32::from_rgba_premultiplied(0x29, 0x11, 0x14, 0x29);
/// Success green. `#4ADE80`
pub const SUCCESS: Color32 = Color32::from_rgb(0x4A, 0xDE, 0x80);

/// Skeleton placeholder bars.
const SKELETON: Color32 = Color32::from_rgb(0x1E, 0x2A, 0x3C);
/// Progress/volume grooves. `#243248`
pub const GROOVE: Color32 = Color32::from_rgb(0x24, 0x32, 0x48);
/// Translucent accent for text selection (~40% cyan, premultiplied).
const SELECTION_FILL: Color32 = Color32::from_rgba_premultiplied(0x18, 0x55, 0x62, 0x66);
/// Backdrop scrim for modals.
pub const SCRIM: Color32 = Color32::from_rgba_premultiplied(0x03, 0x05, 0x09, 0xB8);

// --- Radii and metrics ------------------------------------------------------

pub const RADIUS_SM: u8 = 8;
pub const RADIUS_MD: u8 = 10;
pub const RADIUS_LG: u8 = 12;
pub const RADIUS_XL: u8 = 16;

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

/// Soft cyan outline used around selected/hovered accented surfaces.
pub fn accent_outline() -> Color32 {
    ACCENT.gamma_multiply(0.55)
}

/// Focus ring stroke for keyboard navigation.
pub fn focus_stroke() -> Stroke {
    Stroke::new(1.5, ACCENT_HOVER)
}

/// Subtle shadow shared by heroes, the now-playing dock and dialogs.
pub fn card_shadow() -> Shadow {
    Shadow {
        offset: [0, 10],
        blur: 28,
        spread: 0,
        color: Color32::from_black_alpha(96),
    }
}

/// Smaller shadow for popups and menus.
pub fn popup_shadow() -> Shadow {
    Shadow {
        offset: [0, 8],
        blur: 24,
        spread: 0,
        color: Color32::from_black_alpha(120),
    }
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
    styles.insert(TextStyle::Small, regular(11.5));
    styles.insert(TextStyle::Body, regular(14.0));
    styles.insert(TextStyle::Button, regular(14.0));
    styles.insert(TextStyle::Heading, semibold(22.0));
    styles
}

fn spacing() -> Spacing {
    let mut spacing = Spacing {
        item_spacing: Vec2::new(8.0, 8.0),
        button_padding: Vec2::new(14.0, 9.0),
        window_margin: Margin::same(16),
        menu_margin: Margin::same(8),
        interact_size: Vec2::new(40.0, 34.0),
        indent: 18.0,
        ..Default::default()
    };
    spacing.scroll.floating = true;
    spacing.scroll.bar_width = 10.0;
    spacing.scroll.floating_width = 4.0;
    spacing.scroll.foreground_color = true;
    spacing.scroll.bar_inner_margin = 4.0;
    spacing
}

fn dark_visuals() -> Visuals {
    let mut v = Visuals::dark();
    v.dark_mode = true;
    v.override_text_color = None;
    v.weak_text_color = Some(TEXT_SECONDARY);
    v.interact_cursor = Some(CursorIcon::PointingHand);

    v.panel_fill = BG;
    v.window_fill = SURFACE_ELEVATED;
    v.window_stroke = Stroke::new(1.0, BORDER_STRONG);
    v.window_corner_radius = CornerRadius::same(RADIUS_XL);
    v.menu_corner_radius = CornerRadius::same(RADIUS_MD);
    v.window_shadow = card_shadow();
    v.popup_shadow = popup_shadow();

    v.faint_bg_color = SURFACE;
    v.extreme_bg_color = SURFACE;
    v.text_edit_bg_color = Some(SURFACE);
    v.hyperlink_color = ACCENT;
    v.error_fg_color = ERROR;
    v.selection.bg_fill = SELECTION_FILL;
    v.selection.stroke = Stroke::new(1.0, ACCENT);
    v.slider_trailing_fill = true;

    v.widgets.noninteractive = WidgetVisuals {
        bg_fill: SURFACE,
        weak_bg_fill: SURFACE,
        bg_stroke: Stroke::new(1.0, BORDER),
        fg_stroke: Stroke::new(1.0, TEXT),
        corner_radius: CornerRadius::same(RADIUS_MD),
        expansion: 0.0,
    };
    v.widgets.inactive = WidgetVisuals {
        bg_fill: SURFACE_ELEVATED,
        weak_bg_fill: SURFACE_ELEVATED,
        bg_stroke: Stroke::new(1.0, BORDER),
        fg_stroke: Stroke::new(1.0, TEXT),
        corner_radius: CornerRadius::same(RADIUS_SM),
        expansion: 0.0,
    };
    v.widgets.hovered = WidgetVisuals {
        bg_fill: SURFACE_HOVER,
        weak_bg_fill: SURFACE_HOVER,
        bg_stroke: Stroke::new(1.0, BORDER_STRONG),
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
        bg_stroke: Stroke::new(1.0, accent_outline()),
        fg_stroke: Stroke::new(1.0, TEXT),
        corner_radius: CornerRadius::same(RADIUS_SM),
        expansion: 0.0,
    };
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
    style.animation_time = 0.12;

    // v1 ships a single dark theme: keep both theme slots dark so popups never
    // flicker to egui's default light palette.
    ctx.set_style_of(Theme::Dark, style.clone());
    ctx.set_style_of(Theme::Light, style);
}

// ---------------------------------------------------------------------------
// Adaptive artwork palette helpers (Phase B)
// ---------------------------------------------------------------------------

/// Scales a raw palette color so its brightest channel never exceeds
/// `max_channel`. Keeping tints in a controlled low range means even a white
/// or neon cover produces only a subtle dark wash behind text.
fn palette_tone(rgb: [u8; 3], max_channel: f32) -> [f32; 3] {
    let max = rgb.iter().copied().max().unwrap_or(0) as f32;
    let scale = if max > max_channel && max > 0.0 {
        max_channel / max
    } else {
        1.0
    };
    [
        f32::from(rgb[0]) * scale,
        f32::from(rgb[1]) * scale,
        f32::from(rgb[2]) * scale,
    ]
}

fn mix_rgb(base: Color32, tint: [f32; 3], ratio: f32) -> Color32 {
    let [br, bg, bb, _] = base.to_array();
    let ratio = ratio.clamp(0.0, 1.0);
    let mix = |base: u8, tint: f32| -> u8 {
        ((f32::from(base) + (tint - f32::from(base)) * ratio)
            .round()
            .clamp(0.0, 255.0)) as u8
    };
    Color32::from_rgb(mix(br, tint[0]), mix(bg, tint[1]), mix(bb, tint[2]))
}

/// Top color of the adaptive central canvas (deep, cover-tinted wash).
pub fn adaptive_canvas_top(palette: &ArtworkPalette) -> Color32 {
    mix_rgb(BG, palette_tone(palette.dominant, 150.0), 0.20)
}

/// Bottom color of the adaptive central canvas (fades back to the base BG).
pub fn adaptive_canvas_bottom(palette: &ArtworkPalette) -> Color32 {
    mix_rgb(BG, palette_tone(palette.dominant, 120.0), 0.04)
}

/// Surface fill for detail heroes (album/artist/playlist/song).
pub fn hero_fill(palette: Option<&ArtworkPalette>) -> Color32 {
    match palette {
        Some(palette) => mix_rgb(SURFACE, palette_tone(palette.dominant, 150.0), 0.24),
        None => SURFACE,
    }
}

/// Hairline stroke for detail heroes.
pub fn hero_stroke(palette: Option<&ArtworkPalette>) -> Color32 {
    match palette {
        Some(palette) => mix_rgb(BORDER_STRONG, palette_tone(palette.accent, 160.0), 0.35),
        None => BORDER_STRONG,
    }
}

/// Elevated surface fill for the now-playing dock.
pub fn dock_fill(palette: Option<&ArtworkPalette>) -> Color32 {
    match palette {
        Some(palette) => mix_rgb(
            SURFACE_ELEVATED,
            palette_tone(palette.dominant, 150.0),
            0.20,
        ),
        None => SURFACE_ELEVATED,
    }
}

/// Hairline stroke for the now-playing dock.
pub fn dock_stroke(palette: Option<&ArtworkPalette>) -> Color32 {
    match palette {
        Some(palette) => mix_rgb(BORDER, palette_tone(palette.accent, 160.0), 0.30),
        None => BORDER,
    }
}

fn linear_gradient_mesh(rect: Rect, top: Color32, bottom: Color32) -> Mesh {
    let mut mesh = Mesh::default();
    mesh.colored_vertex(rect.left_top(), top);
    mesh.colored_vertex(rect.right_top(), top);
    mesh.colored_vertex(rect.left_bottom(), bottom);
    mesh.colored_vertex(rect.right_bottom(), bottom);
    mesh.add_triangle(0, 1, 2);
    mesh.add_triangle(2, 1, 3);
    mesh
}

fn radial_glow_mesh(center: Pos2, radius: f32, color: Color32) -> Mesh {
    const SEGMENTS: usize = 28;
    let [r, g, b, a] = color.to_array();
    let inner = Color32::from_rgba_unmultiplied(r, g, b, (f32::from(a) * 0.45).round() as u8);
    let outer = Color32::from_rgba_unmultiplied(r, g, b, 0);
    let mut mesh = Mesh::default();
    mesh.colored_vertex(center, color);
    for (ring_radius, ring_color) in [(radius * 0.45, inner), (radius, outer)] {
        for index in 0..SEGMENTS {
            let angle = std::f32::consts::TAU * index as f32 / SEGMENTS as f32;
            mesh.colored_vertex(
                Pos2::new(
                    center.x + angle.cos() * ring_radius,
                    center.y + angle.sin() * ring_radius,
                ),
                ring_color,
            );
        }
    }
    for index in 0..SEGMENTS {
        let next = (index + 1) % SEGMENTS;
        let inner_a = 1 + index as u32;
        let inner_b = 1 + next as u32;
        let outer_a = 1 + SEGMENTS as u32 + index as u32;
        let outer_b = 1 + SEGMENTS as u32 + next as u32;
        mesh.add_triangle(0, inner_a, inner_b);
        mesh.add_triangle(inner_a, outer_a, inner_b);
        mesh.add_triangle(inner_b, outer_a, outer_b);
    }
    mesh
}

/// Layered backdrop for the central content area: a dark cover-tinted vertical
/// gradient plus two soft radial glows (accent top-right, dominant bottom-left).
/// The shapes stay well below the text-contrast ceiling and never animate, so
/// they cost three static meshes per frame and trigger no extra repaints.
pub fn paint_adaptive_backdrop(painter: &egui::Painter, rect: Rect, palette: &ArtworkPalette) {
    if rect.width() <= 0.0 || rect.height() <= 0.0 {
        return;
    }
    let gradient = linear_gradient_mesh(
        rect,
        adaptive_canvas_top(palette),
        adaptive_canvas_bottom(palette),
    );
    painter.add(Shape::mesh(gradient));

    let accent = palette_tone(palette.accent, 160.0);
    let accent_glow = Color32::from_rgba_unmultiplied(
        accent[0].round() as u8,
        accent[1].round() as u8,
        accent[2].round() as u8,
        42,
    );
    let accent_radius = rect.width().max(rect.height()) * 0.55;
    let accent_center = Pos2::new(
        rect.right() - rect.width() * 0.16,
        rect.top() + rect.height() * 0.06,
    );
    painter.add(Shape::mesh(radial_glow_mesh(
        accent_center,
        accent_radius,
        accent_glow,
    )));

    let dominant = palette_tone(palette.dominant, 150.0);
    let dominant_glow = Color32::from_rgba_unmultiplied(
        dominant[0].round() as u8,
        dominant[1].round() as u8,
        dominant[2].round() as u8,
        28,
    );
    let dominant_radius = rect.width().max(rect.height()) * 0.48;
    let dominant_center = Pos2::new(
        rect.left() + rect.width() * 0.10,
        rect.bottom() - rect.height() * 0.04,
    );
    painter.add(Shape::mesh(radial_glow_mesh(
        dominant_center,
        dominant_radius,
        dominant_glow,
    )));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colors_match_design_tokens() {
        assert_eq!(BG.to_array(), [0x07, 0x0B, 0x12, 0xFF]);
        assert_eq!(SURFACE.to_array(), [0x0F, 0x15, 0x20, 0xFF]);
        assert_eq!(SURFACE_ELEVATED.to_array(), [0x16, 0x1F, 0x2E, 0xFF]);
        assert_eq!(SURFACE_HOVER.to_array(), [0x1C, 0x27, 0x38, 0xFF]);
        assert_eq!(BORDER.to_array(), [0x22, 0x30, 0x47, 0xFF]);
        assert_eq!(BORDER_STRONG.to_array(), [0x2E, 0x40, 0x5B, 0xFF]);
        assert_eq!(TEXT.to_array(), [0xF5, 0xF8, 0xFC, 0xFF]);
        assert_eq!(TEXT_SECONDARY.to_array(), [0x9A, 0xA9, 0xBF, 0xFF]);
        assert_eq!(TEXT_MUTED.to_array(), [0x74, 0x84, 0x9B, 0xFF]);
        assert_eq!(ACCENT.to_array(), [0x3D, 0xD6, 0xF5, 0xFF]);
        assert_eq!(ACCENT_HOVER.to_array(), [0x6B, 0xE2, 0xFA, 0xFF]);
        assert_eq!(ACCENT_PRESSED.to_array(), [0x22, 0xB8, 0xDB, 0xFF]);
        assert_eq!(ERROR.to_array(), [0xFF, 0x6B, 0x7A, 0xFF]);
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
        assert_eq!(style.visuals.window_fill, SURFACE_ELEVATED);
        assert_eq!(style.visuals.window_stroke.color, BORDER_STRONG);
        assert_eq!(style.visuals.faint_bg_color, SURFACE);
        assert_eq!(style.visuals.extreme_bg_color, SURFACE);
        assert_eq!(
            style.visuals.interact_cursor,
            Some(CursorIcon::PointingHand),
            "clickable widgets must show a pointing-hand cursor"
        );
        assert!(style.visuals.slider_trailing_fill);
        assert_eq!(style.visuals.widgets.noninteractive.fg_stroke.color, TEXT);
        assert_eq!(style.visuals.widgets.noninteractive.bg_stroke.color, BORDER);
        assert_eq!(
            style.visuals.widgets.noninteractive.corner_radius.nw,
            RADIUS_MD
        );
        assert_eq!(style.visuals.widgets.inactive.corner_radius.nw, RADIUS_SM);
        assert_eq!(style.visuals.window_corner_radius.nw, RADIUS_XL);
        assert!((8..=12).contains(&RADIUS_SM) && (8..=12).contains(&RADIUS_LG));
        assert!(style.spacing.scroll.floating);
        assert!(style.spacing.button_padding.y >= 8.0);

        assert_eq!(
            style.text_styles[&TextStyle::Body].family,
            FontFamily::Proportional
        );
        assert_eq!(
            style.text_styles[&TextStyle::Heading].family,
            semibold_family()
        );
    }

    fn relative_luminance(color: Color32) -> f32 {
        let [r, g, b, _] = color.to_array();
        let channel = |value: u8| {
            let s = f32::from(value) / 255.0;
            if s <= 0.03928 {
                s / 12.92
            } else {
                ((s + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * channel(r) + 0.7152 * channel(g) + 0.0722 * channel(b)
    }

    fn contrast_ratio(a: Color32, b: Color32) -> f32 {
        let (la, lb) = (relative_luminance(a), relative_luminance(b));
        (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
    }

    #[test]
    fn adaptive_palette_helpers_fall_back_to_static_tokens() {
        assert_eq!(hero_fill(None), SURFACE);
        assert_eq!(hero_stroke(None), BORDER_STRONG);
        assert_eq!(dock_fill(None), SURFACE_ELEVATED);
        assert_eq!(dock_stroke(None), BORDER);
    }

    #[test]
    fn adaptive_palette_tints_stay_dark_and_legible_for_any_cover() {
        let palettes = [
            ArtworkPalette {
                dominant: [255, 255, 255],
                accent: [255, 255, 255],
            },
            ArtworkPalette {
                dominant: [255, 240, 40],
                accent: [255, 60, 220],
            },
            ArtworkPalette {
                dominant: [230, 30, 40],
                accent: [30, 90, 230],
            },
            ArtworkPalette {
                dominant: [0, 0, 0],
                accent: [0, 0, 0],
            },
            ArtworkPalette {
                dominant: [120, 120, 120],
                accent: [90, 140, 110],
            },
        ];
        for palette in palettes {
            let top = adaptive_canvas_top(&palette);
            let hero = hero_fill(Some(&palette));
            let dock = dock_fill(Some(&palette));
            assert!(
                contrast_ratio(top, TEXT) >= 7.0,
                "canvas top {top:?} must keep primary text legible: {}",
                contrast_ratio(top, TEXT)
            );
            for (surface, name) in [(top, "canvas"), (hero, "hero"), (dock, "dock")] {
                assert!(
                    contrast_ratio(surface, TEXT_SECONDARY) >= 4.5,
                    "{name} {surface:?} must keep secondary text legible for {palette:?}: {}",
                    contrast_ratio(surface, TEXT_SECONDARY)
                );
            }
        }
        // Colorful covers actually tint the surfaces; a black cover is nearly
        // a no-op fallback rather than darkening the UI noticeably.
        let red = ArtworkPalette {
            dominant: [220, 40, 60],
            accent: [40, 120, 230],
        };
        assert_ne!(adaptive_canvas_top(&red), BG);
        assert_ne!(hero_fill(Some(&red)), SURFACE);
        assert_ne!(dock_fill(Some(&red)), SURFACE_ELEVATED);
        let black = ArtworkPalette {
            dominant: [0, 0, 0],
            accent: [0, 0, 0],
        };
        let black_top = adaptive_canvas_top(&black);
        assert!(black_top.to_array()[0] <= BG.to_array()[0] + 2);
    }

    #[test]
    fn adaptive_backdrop_paints_three_static_meshes() {
        let ctx = egui::Context::default();
        let palette = ArtworkPalette {
            dominant: [200, 40, 60],
            accent: [30, 120, 220],
        };
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(420.0, 320.0))),
            ..Default::default()
        };
        let output = ctx.run_ui(input, |ui| {
            paint_adaptive_backdrop(ui.painter(), ui.max_rect(), &palette);
        });
        let meshes = output
            .shapes
            .iter()
            .filter(|clipped| matches!(clipped.shape, Shape::Mesh(_)))
            .count();
        assert_eq!(meshes, 3, "expected gradient + two radial glow meshes");
        output.drop_without_applying_deltas();
    }
}
