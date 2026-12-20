//! Shared UI widgets reused across views (cover art, placeholders).

use eframe::egui::{self, Align2, CornerRadius, Sense, Vec2};

use crate::app::App;
use crate::covers::{CoverSize, cache_file_name};
use crate::ui::theme;

/// `bytes://` URI under which a cached cover is registered with egui, so
/// different covers and sizes never share an entry in the texture cache.
pub(crate) fn cover_bytes_uri(cover: &str, size: CoverSize) -> String {
    format!("bytes://{}", cache_file_name(cover, size))
}

/// First alphanumeric character of `cover` uppercased for placeholders, or a
/// music note when there is no identifier to derive an initial from.
fn placeholder_initial(cover: Option<&str>) -> String {
    cover
        .and_then(|cover| cover.trim().chars().find(|c| c.is_alphanumeric()))
        .map(|c| c.to_uppercase().collect())
        .unwrap_or_else(|| "♪".to_owned())
}

/// Paints a `px`×`px` cover with corner `rounding`:
///
/// - On a disk-cache hit the image bytes are read and rendered with
///   `egui::Image::from_bytes` under a stable `bytes://<cache file name>` URI.
/// - Otherwise (no cover, pending download, unreadable file) a rounded
///   placeholder in the theme surface color with an initial letter is drawn.
///   A queued download makes the cover cache request a repaint when it lands.
///
/// Bytes are only read from disk on a cache hit, never while loading.
pub fn show_cover(
    ui: &mut egui::Ui,
    app: &mut App,
    cover: Option<&str>,
    size: CoverSize,
    px: f32,
    rounding: f32,
) {
    let px = px.max(0.0);
    let radius = CornerRadius::same(rounding.round().clamp(0.0, 255.0) as u8);
    let cover = cover.map(str::trim).filter(|cover| !cover.is_empty());
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(px), Sense::hover());
    if let Some(cover) = cover
        && let Some(path) = app.covers.get(cover, size)
        && let Ok(bytes) = std::fs::read(&path)
    {
        let image = egui::Image::from_bytes(cover_bytes_uri(cover, size), bytes)
            .fit_to_exact_size(Vec2::splat(px))
            .corner_radius(radius);
        ui.put(rect, image);
        return;
    }
    let painter = ui.painter();
    painter.rect_filled(rect, radius, theme::SURFACE);
    if px >= 12.0 {
        // Matches the historical 64 px bar placeholder (24 pt semibold) and
        // scales down/up for smaller rows and larger detail headers.
        let font_px = (px * 0.375).clamp(10.0, 64.0);
        painter.text(
            rect.center(),
            Align2::CENTER_CENTER,
            placeholder_initial(cover),
            theme::semibold(font_px),
            theme::ACCENT,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    use eframe::egui::{self, CornerRadius, Pos2, Rect, Shape, Vec2};

    use crate::app::{App, LoginUiState};
    use crate::config::{APP_DIR, Config, ConfigWriter, Paths};
    use crate::covers::cache_file_name;
    use crate::i18n::Language;
    use crate::ui::theme;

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

    fn raw_input() -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(320.0, 240.0))),
            ..Default::default()
        }
    }

    /// A tiny real JPEG so the egui image loader can decode it.
    fn tiny_jpeg() -> Vec<u8> {
        let image = image::RgbaImage::from_pixel(8, 8, image::Rgba([0x3D, 0xD6, 0xF5, 0xFF]));
        let mut bytes = Vec::new();
        image::DynamicImage::ImageRgba8(image)
            .write_to(
                &mut std::io::Cursor::new(&mut bytes),
                image::ImageFormat::Jpeg,
            )
            .unwrap();
        bytes
    }

    fn rect_shapes(output: &egui::FullOutput) -> Vec<&egui::epaint::RectShape> {
        output
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                Shape::Rect(rect) => Some(rect),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn cover_bytes_uri_is_stable_distinct_and_derived_from_cache_file_name() {
        let thumb = cover_bytes_uri("abc-def-123", CoverSize::Thumb);
        let large = cover_bytes_uri("abc-def-123", CoverSize::Large);
        let other = cover_bytes_uri("other-cover", CoverSize::Thumb);
        assert_eq!(thumb, cover_bytes_uri("abc-def-123", CoverSize::Thumb));
        assert_eq!(
            thumb,
            format!(
                "bytes://{}",
                cache_file_name("abc-def-123", CoverSize::Thumb)
            )
        );
        assert_eq!(
            cover_bytes_uri("  abc-def-123  ", CoverSize::Thumb),
            thumb,
            "surrounding whitespace must not create a second texture entry"
        );
        assert!(thumb.starts_with("bytes://") && thumb.ends_with(".jpg"));
        assert_ne!(thumb, large);
        assert_ne!(thumb, other);
        assert_ne!(large, other);
    }

    #[test]
    fn placeholder_initial_is_first_alphanumeric_or_note() {
        assert_eq!(placeholder_initial(None), "♪");
        assert_eq!(placeholder_initial(Some("   ")), "♪");
        assert_eq!(placeholder_initial(Some("  blue-monday")), "B");
        assert_eq!(placeholder_initial(Some("-123-abc")), "1");
        assert_eq!(placeholder_initial(Some("álbum")), "Á");
    }

    #[test]
    fn show_cover_placeholder_allocates_exact_size_with_surface_rounding() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = test_app(&dir);
        let ctx = egui::Context::default();

        // No cover at all: placeholder 64x64, surface fill, requested rounding.
        let mut used = Vec2::ZERO;
        let output = ctx.run_ui(raw_input(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                ui.vertical(|ui| {
                    show_cover(ui, &mut app, None, CoverSize::Thumb, 64.0, 10.0);
                    used = ui.min_rect().size();
                });
            });
        });
        assert_eq!(used, Vec2::splat(64.0));
        let rects = rect_shapes(&output);
        assert!(
            rects.iter().any(|r| {
                r.rect.size() == Vec2::splat(64.0)
                    && r.fill == theme::SURFACE
                    && r.corner_radius == CornerRadius::same(10)
            }),
            "expected a rounded 64x64 surface placeholder, got {:?}",
            rects
                .iter()
                .map(|r| (r.rect, r.fill, r.corner_radius))
                .collect::<Vec<_>>()
        );
        output.drop_without_applying_deltas();

        // Blank covers count as absent: placeholder again, nothing queued.
        let mut used = Vec2::ZERO;
        let output = ctx.run_ui(raw_input(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                ui.vertical(|ui| {
                    show_cover(ui, &mut app, Some("   "), CoverSize::Large, 36.0, 6.0);
                    used = ui.min_rect().size();
                });
            });
        });
        assert_eq!(used, Vec2::splat(36.0));
        let rects = rect_shapes(&output);
        assert!(
            rects.iter().any(|r| {
                r.rect.size() == Vec2::splat(36.0)
                    && r.fill == theme::SURFACE
                    && r.corner_radius == CornerRadius::same(6)
            }),
            "expected a rounded 36x36 surface placeholder"
        );
        assert_eq!(app.covers.cache_size_bytes(), 0);
        output.drop_without_applying_deltas();
    }

    #[test]
    fn show_cover_cache_hit_renders_decoded_image_without_placeholder() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = test_app(&dir);
        let cover = "abc-def-123";
        let path = app.covers.cover_path(cover, CoverSize::Thumb);
        std::fs::write(&path, tiny_jpeg()).unwrap();

        let ctx = egui::Context::default();
        egui_extras::install_image_loaders(&ctx);
        let mut first_size = None;
        let mut saw_placeholder = false;
        let mut decoded = false;
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let mut used = Vec2::ZERO;
            let output = ctx.run_ui(raw_input(), |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    ui.vertical(|ui| {
                        show_cover(ui, &mut app, Some(cover), CoverSize::Thumb, 64.0, 10.0);
                        used = ui.min_rect().size();
                    });
                });
            });
            first_size.get_or_insert(used);
            if rect_shapes(&output)
                .iter()
                .any(|r| r.rect.size() == Vec2::splat(64.0) && r.fill == theme::SURFACE)
            {
                saw_placeholder = true;
            }
            if output
                .textures_delta
                .set
                .values()
                .flatten()
                .any(|delta| delta.image.resolution() == [8, 8])
            {
                decoded = true;
            }
            let done = decoded;
            output.drop_without_applying_deltas();
            if done {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "cached cover was not decoded within 3 s (placeholder={saw_placeholder})"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(first_size, Some(Vec2::splat(64.0)));
        assert!(
            !saw_placeholder,
            "a cache hit must render the image instead of the placeholder"
        );
        assert!(decoded);
    }
}
