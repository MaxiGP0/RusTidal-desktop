//! Shared UI widgets reused across views (cover art, placeholders).

use eframe::egui::{self, Align2, CornerRadius, Sense, Vec2};

use crate::app::App;
use crate::covers::{
    CoverSize, cache_file_name, cover_bytes_uri_for_name, cover_header_valid, read_cached_cover,
};
use crate::ui::theme;

/// `bytes://` URI under which a cached cover is registered with egui, so
/// different covers and sizes never share an entry in the texture cache.
pub(crate) fn cover_bytes_uri(cover: &str, size: CoverSize) -> String {
    cover_bytes_uri_for_name(&cache_file_name(cover, size))
}

/// First alphanumeric character of `cover` uppercased for placeholders, or a
/// music note when there is no identifier to derive an initial from.
fn placeholder_initial(cover: Option<&str>) -> String {
    cover
        .and_then(|cover| cover.trim().chars().find(|c| c.is_alphanumeric()))
        .map(|c| c.to_uppercase().collect())
        .unwrap_or_else(|| "♪".to_owned())
}

/// Loader errors that mean this egui context cannot decode images at all
/// (loaders not installed or scheme unsupported) rather than the cached bytes
/// being bad. They must never invalidate a disk entry.
fn loader_unavailable(err: &egui::load::LoadError) -> bool {
    matches!(
        err,
        egui::load::LoadError::NoImageLoaders
            | egui::load::LoadError::NotSupported
            | egui::load::LoadError::NoMatchingBytesLoader
            | egui::load::LoadError::NoMatchingImageLoader { .. }
            | egui::load::LoadError::NoMatchingTextureLoader
    )
}

/// Drops an unusable cached cover and its egui decode state, then queues a
/// fresh download so a later frame can recover. While that fetch is in flight
/// `get` stays deduplicated and returns `None` (placeholder).
fn discard_bad_cache_entry(
    app: &mut App,
    cover: &str,
    size: CoverSize,
    uri: &str,
    ctx: &egui::Context,
) {
    app.covers.invalidate(cover, size);
    // Clears the included bytes, the image loader's cached decode error and
    // any texture state for this URI so the refetched file is decoded afresh.
    ctx.forget_image(uri);
    let _ = app.covers.get(cover, size);
}

/// Paints a `px`×`px` cover with corner `rounding`:
///
/// - On a usable disk-cache hit the image bytes are read (bounded by
///   [`crate::covers::MAX_COVER_BYTES`]), validated cheaply, and rendered with
///   `egui::Image::from_bytes` under a stable `bytes://<cache file name>` URI.
///   Later frames reuse egui's cached decode state through the same URI
///   (`egui::Image::from_uri`) without touching the disk again.
/// - If the cached entry is unreadable, oversized, not an image, or fails
///   egui decoding, the entry and its egui image URI are invalidated, a fresh
///   download is queued, and the themed placeholder is painted for this frame.
/// - Without a cached file (no cover, pending download) the rounded placeholder
///   in the theme surface color with an initial letter is drawn; the worker
///   requests a repaint when the download lands.
///
/// Per frame the cached file is bounded-read and only its header is parsed
/// (no full pixel decode on the UI thread); egui decodes the bytes once per
/// URI and `try_load_texture` reports cached/pending/failed decode state.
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
    if let Some(cover) = cover {
        let ctx = ui.ctx().clone();
        let uri = cover_bytes_uri(cover, size);
        // Fast path: egui already holds this cover (decoded or decoding) from
        // an earlier frame. Render straight from its cached state — no disk
        // read, header parse or bytes clone. Prune/clear/invalidation call
        // `forget_image`, which drops this state so the read-and-validate path
        // below runs again on the next frame.
        if ctx
            .try_load_texture(
                &uri,
                egui::TextureOptions::LINEAR,
                egui::load::SizeHint::default(),
            )
            .is_ok()
        {
            let image = egui::Image::from_uri(uri)
                .fit_to_exact_size(Vec2::splat(px))
                .corner_radius(radius);
            ui.put(rect, image);
            return;
        }
        if let Some(path) = app.covers.get(cover, size) {
            let usable = match read_cached_cover(&path) {
                Ok(bytes) if cover_header_valid(&bytes) => Some(bytes),
                _ => None,
            };
            match usable {
                Some(bytes) => {
                    // Mirror `Image::from_bytes` (include bytes + load texture)
                    // so a decode failure is observed here instead of being
                    // hidden inside the widget; once decoded, later frames take
                    // the fast path above.
                    ctx.include_bytes(uri.clone(), bytes.clone());
                    match ctx.try_load_texture(
                        &uri,
                        egui::TextureOptions::LINEAR,
                        egui::load::SizeHint::default(),
                    ) {
                        Ok(_) => {
                            let image = egui::Image::from_bytes(uri, bytes)
                                .fit_to_exact_size(Vec2::splat(px))
                                .corner_radius(radius);
                            ui.put(rect, image);
                            return;
                        }
                        Err(err) if loader_unavailable(&err) => {
                            // Environment without image loaders: keep the disk
                            // entry and fall through to the placeholder.
                        }
                        Err(_) => {
                            discard_bad_cache_entry(app, cover, size, &uri, &ctx);
                        }
                    }
                }
                None => discard_bad_cache_entry(app, cover, size, &uri, &ctx),
            }
        }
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
    use crate::covers::MAX_COVER_BYTES;
    use crate::covers::cache_file_name;
    use crate::covers::test_support::{Reply, TestServer, encode_jpeg, encode_png};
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
        // Loopback URL (never fetched: the file already exists) so even a
        // regression that requeues could not reach a real network host.
        let cover = "http://127.0.0.1:9/cache-hit.jpg";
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

    /// Renders one 64×64 `show_cover` frame; returns (allocated size, whether
    /// the themed surface placeholder was painted, whether an 8×8 cover
    /// texture was uploaded in this frame).
    fn run_cover_frame(ctx: &egui::Context, app: &mut App, cover: &str) -> (Vec2, bool, bool) {
        let mut used = Vec2::ZERO;
        let output = ctx.run_ui(raw_input(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                ui.vertical(|ui| {
                    show_cover(ui, app, Some(cover), CoverSize::Thumb, 64.0, 10.0);
                    used = ui.min_rect().size();
                });
            });
        });
        let placeholder = rect_shapes(&output)
            .iter()
            .any(|r| r.rect.size() == Vec2::splat(64.0) && r.fill == theme::SURFACE);
        let decoded = output
            .textures_delta
            .set
            .values()
            .flatten()
            .any(|delta| delta.image.resolution() == [8, 8]);
        output.drop_without_applying_deltas();
        (used, placeholder, decoded)
    }

    fn wait_for_recovered_cover(ctx: &egui::Context, app: &mut App, cover: &str) -> (bool, bool) {
        let mut saw_placeholder = false;
        let mut decoded = false;
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let (used, placeholder, frame_decoded) = run_cover_frame(ctx, app, cover);
            assert_eq!(used, Vec2::splat(64.0));
            saw_placeholder |= placeholder;
            decoded |= frame_decoded;
            if saw_placeholder && decoded {
                return (saw_placeholder, decoded);
            }
            assert!(
                Instant::now() < deadline,
                "corrupt cached cover did not recover: placeholder={saw_placeholder} decoded={decoded}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn show_cover_corrupt_cache_file_shows_placeholder_and_refetches_valid_cover() {
        let good = encode_jpeg(8, 8, 5);
        let server = TestServer::start({
            let good = good.clone();
            move |_| Reply::normal(200, good.clone())
        });
        let dir = tempfile::tempdir().unwrap();
        let mut app = test_app(&dir);
        let cover = server.url("/corrupt.jpg");
        let path = app.covers.cover_path(&cover, CoverSize::Thumb);
        std::fs::write(&path, b"not an image at all").unwrap();
        let ctx = egui::Context::default();
        egui_extras::install_image_loaders(&ctx);

        let (saw_placeholder, decoded) = wait_for_recovered_cover(&ctx, &mut app, &cover);
        assert!(saw_placeholder && decoded);
        assert_eq!(
            std::fs::read(&path).unwrap(),
            good,
            "the bad entry must be replaced by the refetched valid cover"
        );
        assert_eq!(server.request_count(), 1);
    }

    #[test]
    fn show_cover_forgets_failed_egui_decode_and_recovers() {
        let good = encode_jpeg(8, 8, 6);
        let server = TestServer::start({
            let good = good.clone();
            move |_| Reply::normal(200, good.clone())
        });
        let dir = tempfile::tempdir().unwrap();
        let mut app = test_app(&dir);
        let cover = server.url("/truncated-png.jpg");
        let path = app.covers.cover_path(&cover, CoverSize::Thumb);
        // PNG signature + complete IHDR (so header validation passes) followed
        // by a truncated IDAT payload: only the real decoder rejects it.
        let mut corrupt = encode_png(8, 8, 3);
        assert!(corrupt.len() > 40);
        corrupt.truncate(40);
        std::fs::write(&path, &corrupt).unwrap();
        let ctx = egui::Context::default();
        egui_extras::install_image_loaders(&ctx);

        let (saw_placeholder, decoded) = wait_for_recovered_cover(&ctx, &mut app, &cover);
        assert!(saw_placeholder && decoded);
        assert_eq!(
            std::fs::read(&path).unwrap(),
            good,
            "the undecodable entry must be forgotten and replaced after refetch"
        );
        assert_eq!(server.request_count(), 1);
    }

    #[test]
    fn show_cover_invalidates_oversized_cache_file() {
        let good = encode_jpeg(8, 8, 7);
        let server = TestServer::start({
            let good = good.clone();
            move |_| Reply::normal(200, good.clone())
        });
        let dir = tempfile::tempdir().unwrap();
        let mut app = test_app(&dir);
        let cover = server.url("/oversized.jpg");
        let path = app.covers.cover_path(&cover, CoverSize::Thumb);
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(MAX_COVER_BYTES + 1).unwrap();
        drop(file);
        let ctx = egui::Context::default();
        egui_extras::install_image_loaders(&ctx);

        let (saw_placeholder, decoded) = wait_for_recovered_cover(&ctx, &mut app, &cover);
        assert!(saw_placeholder && decoded);
        assert_eq!(
            std::fs::read(&path).unwrap(),
            good,
            "an oversized cached entry must be discarded and refetched"
        );
        assert_eq!(server.request_count(), 1);
    }

    #[test]
    fn show_cover_reuses_egui_image_without_rereading_disk_on_later_frames() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = test_app(&dir);
        let cover = "http://127.0.0.1:9/reuse-in-memory.jpg";
        let path = app.covers.cover_path(cover, CoverSize::Thumb);
        std::fs::write(&path, encode_jpeg(8, 8, 9)).unwrap();
        let ctx = egui::Context::default();
        egui_extras::install_image_loaders(&ctx);

        // First frame: cache hit reads + validates + includes the bytes once.
        let (used, placeholder, decoded_first) = run_cover_frame(&ctx, &mut app, cover);
        assert_eq!(used, Vec2::splat(64.0));
        assert!(!placeholder);
        let mut decoded = decoded_first;

        // Remove the disk file: later frames must be served from egui's state
        // (no re-read, no refetch, no placeholder).
        std::fs::remove_file(&path).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        while !decoded {
            let (used, placeholder, frame_decoded) = run_cover_frame(&ctx, &mut app, cover);
            assert_eq!(used, Vec2::splat(64.0));
            assert!(
                !placeholder,
                "later frames must render from egui state, not the placeholder"
            );
            decoded = frame_decoded;
            assert!(
                Instant::now() < deadline,
                "cached cover was not decoded from egui state"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            !path.exists(),
            "no refetch should have recreated the deleted file"
        );
        assert_eq!(app.covers.cache_size_bytes(), 0);

        // If egui loses the image state while the file is back on disk, the
        // read-and-validate path runs again and re-decodes the cover.
        std::fs::write(&path, encode_jpeg(8, 8, 9)).unwrap();
        let uri = cover_bytes_uri(cover, CoverSize::Thumb);
        ctx.forget_image(&uri);
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let (_, placeholder, frame_decoded) = run_cover_frame(&ctx, &mut app, cover);
            assert!(
                !placeholder,
                "re-read path should decode the cached file without placeholder"
            );
            if frame_decoded {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "cover was not re-decoded after egui forgot it"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}
