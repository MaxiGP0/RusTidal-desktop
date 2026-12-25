//! Downloads view: folder actions, active download jobs and the downloaded
//! tracks list (offline-capable, reachable without a session).
//!
//! Every visible label comes from [`crate::i18n::strings`]; this module never
//! hardcodes user-facing copy.

use std::path::{Path, PathBuf};

use eframe::egui::{self, Align, CornerRadius, Layout, Margin, Pos2, Rect, RichText, Sense, Vec2};

use crate::api::models::StreamCodec;
use crate::app::App;
use crate::covers::CoverSize;
use crate::downloads::store::{DownloadEntry, DownloadIndex};
use crate::downloads::worker::DownloadJobState;
use crate::i18n::{self, Strings};
use crate::ui::controls::{self, ButtonVariant};
use crate::ui::theme;
use crate::ui::toast::ToastLevel;
use crate::ui::widgets;

const ENTRY_ROW_HEIGHT: f32 = 64.0;
const ENTRY_COVER_PX: f32 = 48.0;

/// Formats a byte count with binary units (1024-based), e.g. `0 B`, `1023 B`,
/// `1.5 KB`, `2.0 MB`, `1.0 GB`. Byte values are shown as integers; larger
/// units always carry one decimal so the output is deterministic.
pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64;
    let mut unit = 0usize;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

/// Returns the entries of `index` whose title, artists or album contain
/// `filter` (trimmed, case-insensitive substring). An empty/blank filter
/// returns every entry. Ordering is deterministic: newest `downloaded_at`
/// first, then case-insensitive title, then track id ascending.
pub fn filter_entries<'a>(index: &'a DownloadIndex, filter: &str) -> Vec<&'a DownloadEntry> {
    let needle = filter.trim().to_lowercase();
    let mut entries: Vec<&DownloadEntry> = index
        .entries
        .values()
        .filter(|entry| {
            needle.is_empty()
                || entry.title.to_lowercase().contains(&needle)
                || entry.artists.to_lowercase().contains(&needle)
                || entry.album.to_lowercase().contains(&needle)
        })
        .collect();
    entries.sort_by(|a, b| {
        b.downloaded_at
            .cmp(&a.downloaded_at)
            .then_with(|| a.title.to_lowercase().cmp(&b.title.to_lowercase()))
            .then_with(|| a.track_id.cmp(&b.track_id))
    });
    entries
}

/// Localized codec/quality label for a downloaded entry (FLAC bit depth/kHz
/// when known, otherwise the bare codec name; AAC 320 for AAC entries).
pub fn download_quality_text(entry: &DownloadEntry, s: &Strings) -> String {
    match entry.codec {
        StreamCodec::Flac => match (entry.bit_depth, entry.sample_rate) {
            (Some(bits), Some(rate)) => {
                let khz = rate as f64 / 1000.0;
                let khz = if (khz - khz.round()).abs() < 0.001 {
                    format!("{khz:.0}")
                } else {
                    format!("{khz:.1}")
                };
                s.quality_flac
                    .replace("{bit_depth}", &bits.to_string())
                    .replace("{khz}", &khz)
            }
            _ => s.downloads_codec_flac.to_owned(),
        },
        StreamCodec::Aac => s.quality_aac.replace("{kbps}", "320"),
    }
}

/// Detail line shown under a downloaded row: quality/codec + formatted size.
pub fn download_detail_text(entry: &DownloadEntry, s: &Strings) -> String {
    format!(
        "{} · {}",
        download_quality_text(entry, s),
        format_bytes(entry.bytes)
    )
}

/// Resolves the folder `Abrir carpeta` should open: the downloads folder when
/// it exists, otherwise the nearest existing ancestor directory (a freshly
/// configured or removed folder tree may leave a chain of missing components).
/// Returns `None` only when no ancestor exists (e.g. an unresolvable relative
/// path).
pub fn resolve_folder_to_open(dir: &Path) -> Option<PathBuf> {
    dir.ancestors()
        .filter(|candidate| !candidate.as_os_str().is_empty())
        .find(|candidate| candidate.is_dir())
        .map(Path::to_path_buf)
}

/// Runs `opener` on the resolved folder and reports whether it succeeded.
pub(crate) fn open_folder_with(
    dir: &Path,
    opener: impl FnOnce(&Path) -> std::io::Result<()>,
) -> bool {
    match resolve_folder_to_open(dir) {
        Some(path) => opener(&path).is_ok(),
        None => false,
    }
}

/// «Abrir carpeta» action: opens the configured downloads folder (or its
/// parent when it does not exist yet) with the OS file manager, surfacing a
/// localized error toast on failure.
pub(crate) fn open_downloads_folder_with(
    app: &mut App,
    opener: impl FnOnce(&Path) -> std::io::Result<()>,
) {
    let dir = app.config.prefs.download_dir_or_default();
    if !open_folder_with(&dir, opener) {
        let message = i18n::strings(app.lang)
            .downloads_open_folder_failed
            .to_owned();
        app.toast(ToastLevel::Error, message);
    }
}

/// Applies the result of the native folder picker (`None` = cancelled).
/// Returns true when a folder was selected and applied.
pub(crate) fn apply_picked_download_dir(app: &mut App, picked: Option<PathBuf>) -> bool {
    match picked {
        Some(dir) => {
            app.set_download_dir(dir);
            true
        }
        None => false,
    }
}

/// Opens the native folder picker and applies the selected directory. Only
/// called from button clicks (never from headless tests).
pub(crate) fn pick_download_dir(app: &mut App) {
    let picked = rfd::FileDialog::new().pick_folder();
    apply_picked_download_dir(app, picked);
}

/// Paints the Descargas view. Reachable signed in and signed out; the list is
/// backed by the offline download index and playback never needs the network.
pub fn show(ui: &mut egui::Ui, app: &mut App) {
    let s = i18n::strings(app.lang);
    header(ui, app, s);
    ui.add_space(12.0);

    if app.downloads.unavailable || app.downloads.error.is_some() {
        let message = if app.downloads.unavailable {
            s.downloads_unavailable
        } else {
            app.downloads
                .error
                .as_deref()
                .unwrap_or(s.downloads_unavailable)
        };
        egui::Frame::new()
            .fill(theme::ERROR_SOFT)
            .stroke(egui::Stroke::new(1.0, theme::ERROR.gamma_multiply(0.55)))
            .corner_radius(CornerRadius::same(theme::RADIUS_MD))
            .inner_margin(Margin::symmetric(12, 9))
            .show(ui, |ui| {
                ui.add(
                    egui::Label::new(
                        RichText::new(message)
                            .font(theme::regular(13.0))
                            .color(theme::ERROR),
                    )
                    .wrap(),
                );
            });
        ui.add_space(10.0);
    }

    // Snapshot the borrowed collections so row widgets can mutably use `App`.
    let jobs: Vec<(u64, String, DownloadJobState)> = app
        .downloads
        .jobs
        .iter()
        .map(|(track_id, (title, state))| (*track_id, title.clone(), state.clone()))
        .collect();
    let entries: Vec<DownloadEntry> = filter_entries(&app.downloads.index, &app.downloads.filter)
        .into_iter()
        .cloned()
        .collect();
    let has_index_entries = !app.downloads.index.entries.is_empty();

    egui::ScrollArea::vertical()
        .id_salt("downloads_scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            if !jobs.is_empty() {
                widgets::section_header(ui, s.downloads_in_progress);
                ui.add_space(6.0);
                for (track_id, title, state) in &jobs {
                    job_row(ui, app, *track_id, title, state, s);
                }
                ui.add_space(14.0);
            }
            widgets::section_header(ui, s.downloads_done);
            ui.add_space(6.0);
            if !has_index_entries {
                widgets::empty_state(ui, widgets::EmptyIcon::Download, s.downloads_empty);
            } else if entries.is_empty() {
                widgets::empty_state(
                    ui,
                    widgets::EmptyIcon::Search,
                    s.downloads_no_filter_results,
                );
            } else {
                for entry in &entries {
                    entry_row(ui, app, entry, s);
                }
            }
        });
}

fn header(ui: &mut egui::Ui, app: &mut App, s: &'static Strings) {
    ui.horizontal(|ui| {
        widgets::page_title(ui, s.nav_downloads);
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            if controls::button(ui, s.downloads_choose_folder, ButtonVariant::Primary, true)
                .clicked()
            {
                pick_download_dir(app);
            }
            if controls::button(ui, s.downloads_open_folder, ButtonVariant::Secondary, true)
                .clicked()
            {
                open_downloads_folder_with(app, |path| open::that(path));
            }
        });
    });
    ui.add_space(6.0);
    ui.add(
        egui::Label::new(
            RichText::new(s.downloads_folder_note)
                .font(theme::regular(12.5))
                .color(theme::TEXT_SECONDARY),
        )
        .wrap(),
    );
    ui.add(
        egui::Label::new(
            RichText::new(
                app.config
                    .prefs
                    .download_dir_or_default()
                    .display()
                    .to_string(),
            )
            .font(theme::regular(12.5))
            .color(theme::TEXT_MUTED),
        )
        .truncate(),
    );
    ui.add_space(12.0);
    let filter_id = egui::Id::unique("downloads_filter");
    let filter_focused = ui.memory(|memory| memory.has_focus(filter_id));
    widgets::input_frame(filter_focused).show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            let (icon_rect, _) = ui.allocate_exact_size(Vec2::splat(18.0), Sense::hover());
            paint_filter_icon(ui.painter(), icon_rect, theme::TEXT_MUTED);
            ui.add(
                egui::TextEdit::singleline(&mut app.downloads.filter)
                    .id(filter_id)
                    .hint_text(s.downloads_filter_placeholder)
                    .desired_width(340.0)
                    .font(theme::regular(14.0))
                    .frame(egui::Frame::NONE)
                    .margin(Margin::symmetric(0, 4)),
            );
        });
    });
    ui.add_space(8.0);
}

fn paint_filter_icon(painter: &egui::Painter, rect: Rect, color: eframe::egui::Color32) {
    let c = rect.center();
    let stroke = egui::Stroke::new(1.6, color);
    painter.circle_stroke(c + Vec2::new(-2.0, -2.0), 5.2, stroke);
    painter.line_segment(
        [c + Vec2::new(1.8, 1.8), c + Vec2::new(6.0, 6.0)],
        egui::Stroke::new(1.8, color),
    );
}

fn state_label(ui: &mut egui::Ui, label: &str) {
    ui.label(
        RichText::new(label)
            .font(theme::regular(12.5))
            .color(theme::TEXT_SECONDARY),
    );
}

fn job_row(
    ui: &mut egui::Ui,
    app: &mut App,
    track_id: u64,
    title: &str,
    state: &DownloadJobState,
    s: &'static Strings,
) {
    egui::Frame::new()
        .fill(theme::SURFACE)
        .stroke(egui::Stroke::new(1.0, theme::BORDER))
        .corner_radius(CornerRadius::same(theme::RADIUS_LG))
        .inner_margin(Margin::symmetric(14, 10))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.add(
                        egui::Label::new(
                            RichText::new(title)
                                .font(theme::semibold(13.5))
                                .color(theme::TEXT),
                        )
                        .truncate(),
                    );
                    match state {
                        DownloadJobState::Queued => state_label(ui, s.downloads_state_queued),
                        DownloadJobState::Resolving => state_label(ui, s.downloads_state_resolving),
                        DownloadJobState::Downloading { received, total } => {
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 8.0;
                                state_label(ui, s.downloads_state_downloading);
                                match total {
                                    Some(total) if *total > 0 => {
                                        let fraction =
                                            (*received as f32 / *total as f32).clamp(0.0, 1.0);
                                        ui.add(
                                            egui::ProgressBar::new(fraction).desired_width(180.0),
                                        );
                                        let text = s
                                            .downloads_progress_of
                                            .replace("{received}", &format_bytes(*received))
                                            .replace("{total}", &format_bytes(*total));
                                        ui.label(
                                            RichText::new(text)
                                                .font(theme::regular(12.0))
                                                .color(theme::TEXT_SECONDARY),
                                        );
                                    }
                                    _ => {
                                        ui.spinner();
                                        let text = s
                                            .downloads_progress_received
                                            .replace("{received}", &format_bytes(*received));
                                        ui.label(
                                            RichText::new(text)
                                                .font(theme::regular(12.0))
                                                .color(theme::TEXT_SECONDARY),
                                        );
                                    }
                                }
                            });
                        }
                        DownloadJobState::Tagging => state_label(ui, s.downloads_state_tagging),
                        DownloadJobState::Failed(message) => {
                            let message = message.trim();
                            let text = if message.is_empty() {
                                s.downloads_state_failed.to_owned()
                            } else {
                                format!("{}: {message}", s.downloads_state_failed)
                            };
                            ui.label(
                                RichText::new(text)
                                    .font(theme::regular(12.5))
                                    .color(theme::ERROR),
                            );
                        }
                        DownloadJobState::Cancelled => {
                            ui.label(
                                RichText::new(s.downloads_state_cancelled)
                                    .font(theme::regular(12.5))
                                    .color(theme::TEXT_SECONDARY),
                            );
                        }
                    }
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let active = matches!(
                        state,
                        DownloadJobState::Queued
                            | DownloadJobState::Resolving
                            | DownloadJobState::Downloading { .. }
                            | DownloadJobState::Tagging
                    );
                    if active
                        && controls::small_button(
                            ui,
                            s.common_cancel,
                            ButtonVariant::Secondary,
                            true,
                        )
                        .on_hover_text(s.downloads_cancel)
                        .clicked()
                    {
                        app.cancel_download(track_id);
                    }
                });
            });
        });
    ui.add_space(6.0);
}

fn entry_subtitle(entry: &DownloadEntry) -> String {
    let artists = entry.artists.trim();
    let album = entry.album.trim();
    match (artists.is_empty(), album.is_empty()) {
        (false, false) => format!("{artists} · {album}"),
        (false, true) => artists.to_owned(),
        (true, false) => album.to_owned(),
        (true, true) => String::new(),
    }
}

fn entry_row(ui: &mut egui::Ui, app: &mut App, entry: &DownloadEntry, s: &'static Strings) {
    let width = ui.available_width();
    let (rect, response) =
        ui.allocate_exact_size(Vec2::new(width, ENTRY_ROW_HEIGHT), Sense::click());
    let pill = rect.shrink2(Vec2::new(0.0, 2.0));
    let radius = CornerRadius::same(theme::RADIUS_LG);
    if response.is_pointer_button_down_on() {
        ui.painter().rect_filled(pill, radius, theme::ACTIVE_FILL);
    } else if response.hovered() {
        ui.painter()
            .rect_filled(pill, radius, theme::SURFACE_ELEVATED);
        ui.painter().rect_stroke(
            pill,
            radius,
            egui::Stroke::new(1.0, theme::BORDER),
            egui::StrokeKind::Inside,
        );
    }
    controls::focus_ring(ui, &response, pill, theme::RADIUS_LG);
    controls::pointer_on_hover(ui, &response);
    let content_rect = Rect::from_min_max(
        Pos2::new(rect.left() + 10.0, rect.top() + 4.0),
        Pos2::new(rect.right() - 10.0, rect.bottom() - 4.0),
    );
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .max_rect(content_rect)
            .layout(Layout::left_to_right(Align::Center))
            .id_salt(("download_row", entry.track_id)),
    );
    child.spacing_mut().item_spacing.x = 10.0;
    let total = child.available_width();
    // cover + play/remove buttons + gaps
    let fixed = ENTRY_COVER_PX + 190.0 + 4.0 * 10.0;
    let text_w = (total - fixed).max(100.0);
    // The signed-out/offline Downloads view is cached-only: browsing saved
    // rows must never queue cover-art fetches or contact TIDAL. Signed-in
    // online rows keep the normal fetch-on-miss behavior.
    if app.signed_in() && !app.offline {
        widgets::show_cover(
            &mut child,
            app,
            entry.cover.as_deref(),
            CoverSize::Thumb,
            ENTRY_COVER_PX,
            f32::from(theme::RADIUS_SM),
        );
    } else {
        widgets::show_cover_cached_only(
            &mut child,
            app,
            entry.cover.as_deref(),
            CoverSize::Thumb,
            ENTRY_COVER_PX,
            f32::from(theme::RADIUS_SM),
        );
    }
    child.allocate_ui_with_layout(
        Vec2::new(text_w, 48.0),
        Layout::top_down(Align::Min),
        |ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            ui.add(
                egui::Label::new(
                    RichText::new(&entry.title)
                        .font(theme::semibold(13.5))
                        .color(theme::TEXT),
                )
                .truncate(),
            );
            let subtitle = entry_subtitle(entry);
            if !subtitle.is_empty() {
                ui.add(
                    egui::Label::new(
                        RichText::new(subtitle)
                            .font(theme::regular(12.0))
                            .color(theme::TEXT_SECONDARY),
                    )
                    .truncate(),
                );
            }
            ui.add(
                egui::Label::new(
                    RichText::new(download_detail_text(entry, s))
                        .font(theme::regular(11.5))
                        .color(theme::TEXT_SECONDARY),
                )
                .truncate(),
            );
        },
    );
    let mut play_clicked = false;
    let mut remove_clicked = false;
    child.with_layout(Layout::right_to_left(Align::Center), |ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        if controls::small_button(ui, s.remove_download, ButtonVariant::Secondary, true)
            .on_hover_text(s.remove_download)
            .clicked()
        {
            remove_clicked = true;
        }
        if controls::small_button(ui, s.play, ButtonVariant::Primary, true)
            .on_hover_text(s.play)
            .clicked()
        {
            play_clicked = true;
        }
    });
    let activated = response.double_clicked()
        || (response.has_focus()
            && ui.input(|input| {
                input.key_pressed(egui::Key::Enter) || input.key_pressed(egui::Key::Space)
            }));
    if play_clicked || activated {
        app.play_download_entry(entry);
    } else if remove_clicked {
        app.request_remove_download(entry.track_id, entry.title.clone());
    }
    ui.add_space(2.0);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::models::StreamCodec;
    use crate::downloads::store::DownloadEntry;
    use crate::i18n::{Language, strings};

    fn entry(
        track_id: u64,
        title: &str,
        artists: &str,
        album: &str,
        downloaded_at: &str,
    ) -> DownloadEntry {
        DownloadEntry {
            track_id,
            root: PathBuf::from(r"C:\music"),
            rel_path: PathBuf::from(format!("{title}.flac")),
            title: title.to_owned(),
            artists: artists.to_owned(),
            album: album.to_owned(),
            album_id: Some(1),
            cover: None,
            duration: 180,
            codec: StreamCodec::Flac,
            bit_depth: Some(16),
            sample_rate: Some(44_100),
            bytes: 1024,
            downloaded_at: downloaded_at.to_owned(),
            file_identity: None,
        }
    }

    #[test]
    fn format_bytes_formats_units() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(1), "1 B");
        assert_eq!(format_bytes(1023), "1023 B");
        assert_eq!(format_bytes(1024), "1.0 KB");
        assert_eq!(format_bytes(1536), "1.5 KB");
        assert_eq!(format_bytes(1_048_576), "1.0 MB");
        assert_eq!(format_bytes(1_572_864), "1.5 MB");
        assert_eq!(format_bytes(1_073_741_824), "1.0 GB");
        assert_eq!(format_bytes(2_500_000_000), "2.3 GB");
    }

    #[test]
    fn filter_entries_matches_title_artist_album_case_insensitive() {
        let mut index = DownloadIndex::default();
        index.insert(entry(
            1,
            "Alpha Song",
            "Band One",
            "Record A",
            "2026-01-01T00:00:00+00:00",
        ));
        index.insert(entry(
            2,
            "Beta Tune",
            "The Other",
            "Night Album",
            "2026-01-03T00:00:00+00:00",
        ));
        index.insert(entry(
            3,
            "Gamma",
            "Solo Act",
            "Record B",
            "2026-01-02T00:00:00+00:00",
        ));

        let ids = |filter: &str| -> Vec<u64> {
            filter_entries(&index, filter)
                .iter()
                .map(|entry| entry.track_id)
                .collect()
        };
        // Empty/blank filter returns everything, newest downloaded_at first.
        assert_eq!(ids(""), vec![2, 3, 1]);
        assert_eq!(ids("   "), vec![2, 3, 1]);
        // Title, case-insensitive.
        assert_eq!(ids("ALPHA"), vec![1]);
        // Artist, case-insensitive.
        assert_eq!(ids("band one"), vec![1]);
        // Album, case-insensitive.
        assert_eq!(ids("NIGHT"), vec![2]);
        // Substring across multiple entries keeps deterministic ordering.
        assert_eq!(ids("record"), vec![3, 1]);
        assert!(ids("no such thing").is_empty());
    }

    #[test]
    fn filter_entries_tie_breaks_by_title_then_track_id() {
        let mut index = DownloadIndex::default();
        index.insert(entry(
            9,
            "Same Title",
            "A",
            "X",
            "2026-01-01T00:00:00+00:00",
        ));
        index.insert(entry(
            4,
            "same title",
            "B",
            "Y",
            "2026-01-01T00:00:00+00:00",
        ));
        index.insert(entry(7, "Another", "C", "Z", "2026-01-01T00:00:00+00:00"));
        let ids: Vec<u64> = filter_entries(&index, "")
            .iter()
            .map(|entry| entry.track_id)
            .collect();
        assert_eq!(ids, vec![7, 4, 9]);
    }

    #[test]
    fn download_quality_and_detail_text_localized() {
        let es = strings(Language::Es);
        let en = strings(Language::En);
        let flac = entry(1, "Song", "Band", "Record", "2026-01-01T00:00:00+00:00");
        assert_eq!(download_quality_text(&flac, en), "FLAC 16-bit · 44.1 kHz");
        assert_eq!(
            download_detail_text(&flac, es),
            "FLAC 16-bit · 44.1 kHz · 1.0 KB"
        );

        let mut bare = flac.clone();
        bare.bit_depth = None;
        bare.sample_rate = None;
        assert_eq!(download_quality_text(&bare, en), "FLAC");

        let mut aac = flac.clone();
        aac.codec = StreamCodec::Aac;
        aac.bit_depth = None;
        aac.bytes = 2048;
        assert_eq!(download_detail_text(&aac, en), "AAC 320 · 2.0 KB");
    }

    #[test]
    fn resolve_folder_to_open_prefers_existing_dir_then_parent() {
        let dir = tempfile::tempdir().unwrap();
        let existing = dir.path().join("music");
        std::fs::create_dir_all(&existing).unwrap();
        assert_eq!(resolve_folder_to_open(&existing), Some(existing.clone()));

        let missing_child = existing.join("not-created-yet");
        assert_eq!(
            resolve_folder_to_open(&missing_child),
            Some(existing.clone())
        );

        // A whole missing chain resolves to the nearest existing ancestor.
        let deep_missing = dir.path().join("a").join("b").join("c");
        assert_eq!(
            resolve_folder_to_open(&deep_missing),
            Some(dir.path().to_path_buf())
        );
        let partial = dir.path().join("a");
        std::fs::create_dir_all(&partial).unwrap();
        assert_eq!(resolve_folder_to_open(&deep_missing), Some(partial));

        // Relative path with a non-existing parent has nothing to open.
        assert_eq!(
            resolve_folder_to_open(Path::new("no-such-parent/child")),
            None
        );
    }

    // ---------------------------------------------------------------------
    // Headless UI tests (Task 20)
    // ---------------------------------------------------------------------

    use crate::api::worker::WorkerCmd;
    use crate::api::{ApiEvent, ApiHandle};
    use crate::app::{LoginUiState, View};
    use crate::config::{APP_DIR, Config, ConfigWriter, Paths};
    use crate::downloads::store::file_identity;
    use crate::downloads::worker::{DownloadCmd, DownloadEvent, DownloadHandle};
    use crate::player::{PlaySource, PlayerCmd};
    use crate::ui::toast::ToastLevel;
    use eframe::egui::{Event, Modifiers, PointerButton, Pos2, RawInput, Rect, Shape};
    use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

    fn test_app(
        dir: &tempfile::TempDir,
        signed_in: bool,
    ) -> (App, UnboundedReceiver<WorkerCmd>, UnboundedSender<ApiEvent>) {
        let paths = Paths::at(
            dir.path().join("roaming").join(APP_DIR),
            dir.path().join("local").join(APP_DIR),
        );
        let config = if signed_in {
            Config {
                access_token: Some("access".to_owned()),
                refresh_token: Some("refresh".to_owned()),
                expires_at: Some("2030-01-01T00:00:00Z".to_owned()),
                user_id: Some(1),
                country_code: "US".to_owned(),
                ..Config::default()
            }
        } else {
            Config::default()
        };
        let (cmds, cmd_rx) = unbounded_channel();
        let (event_tx, api_rx) = unbounded_channel();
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
        (app, cmd_rx, event_tx)
    }

    fn install_fake_download_worker(
        app: &mut App,
    ) -> (
        UnboundedReceiver<DownloadCmd>,
        UnboundedSender<DownloadEvent>,
    ) {
        let (cmd_tx, cmd_rx) = unbounded_channel();
        let (ev_tx, ev_rx) = unbounded_channel();
        app.downloads.handle = Some(DownloadHandle::new(cmd_tx));
        app.downloads.rx = Some(ev_rx);
        (cmd_rx, ev_tx)
    }

    fn sample_entry(
        root: &Path,
        track_id: u64,
        title: &str,
        artists: &str,
        album: &str,
        codec: StreamCodec,
        bytes: u64,
        downloaded_at: &str,
    ) -> DownloadEntry {
        let rel = PathBuf::from(format!(
            "{artists}/{album}/{track_id:02} - {title}.{}",
            codec.ext()
        ));
        let path = root.join(&rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, vec![0u8; bytes as usize]).unwrap();
        let identity = file_identity(&path).ok().flatten();
        DownloadEntry {
            track_id,
            root: root.to_path_buf(),
            rel_path: rel,
            title: title.to_owned(),
            artists: artists.to_owned(),
            album: album.to_owned(),
            album_id: Some(77),
            cover: None,
            duration: 180,
            codec,
            bit_depth: match codec {
                StreamCodec::Flac => Some(16),
                StreamCodec::Aac => None,
            },
            sample_rate: Some(44_100),
            bytes,
            downloaded_at: downloaded_at.to_owned(),
            file_identity: identity,
        }
    }

    fn screen_input(w: f32, h: f32) -> RawInput {
        RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(w, h))),
            ..Default::default()
        }
    }

    fn run_input(
        ctx: &egui::Context,
        app: &mut App,
        input: RawInput,
        modal: bool,
    ) -> egui::FullOutput {
        ctx.run_ui(input, |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                show(ui, app);
                if modal {
                    crate::ui::menus::show_remove_download_confirm(ui.ctx(), app);
                }
            });
        })
    }

    fn render(ctx: &egui::Context, app: &mut App, w: f32, h: f32, modal: bool) -> egui::FullOutput {
        run_input(ctx, app, screen_input(w, h), modal).drop_without_applying_deltas();
        run_input(ctx, app, screen_input(w, h), modal)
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

    fn text_positions(output: &egui::FullOutput, needle: &str) -> Vec<Pos2> {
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
        out
    }

    fn click_at(ctx: &egui::Context, app: &mut App, pos: Pos2, w: f32, h: f32, modal: bool) {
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
            ..screen_input(w, h)
        };
        run_input(ctx, app, press, modal).drop_without_applying_deltas();
        let release = RawInput {
            events: vec![Event::PointerButton {
                pos,
                button: PointerButton::Primary,
                pressed: false,
                modifiers: Modifiers::default(),
            }],
            ..screen_input(w, h)
        };
        run_input(ctx, app, release, modal).drop_without_applying_deltas();
    }

    fn has_containing(texts: &[String], needle: &str) -> bool {
        texts.iter().any(|text| text.contains(needle))
    }

    #[test]
    fn downloads_view_shows_active_jobs_progress_cancel_and_unavailable_error() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _api_cmds, _api_tx) = test_app(&dir, false);
        let (mut dl_cmds, _dl_events) = install_fake_download_worker(&mut app);
        app.downloads
            .jobs
            .insert(1, ("Queued Song".to_owned(), DownloadJobState::Queued));
        app.downloads.jobs.insert(
            2,
            ("Resolving Song".to_owned(), DownloadJobState::Resolving),
        );
        app.downloads.jobs.insert(
            3,
            (
                "Progress Song".to_owned(),
                DownloadJobState::Downloading {
                    received: 512,
                    total: Some(1024),
                },
            ),
        );
        app.downloads.jobs.insert(
            4,
            (
                "Unknown Total".to_owned(),
                DownloadJobState::Downloading {
                    received: 256,
                    total: None,
                },
            ),
        );
        app.downloads
            .jobs
            .insert(5, ("Tagging Song".to_owned(), DownloadJobState::Tagging));
        app.downloads.jobs.insert(
            6,
            (
                "Failed Song".to_owned(),
                DownloadJobState::Failed("sesión expirada".to_owned()),
            ),
        );
        app.downloads.jobs.insert(
            7,
            ("Cancelled Song".to_owned(), DownloadJobState::Cancelled),
        );

        let ctx = egui::Context::default();
        let output = render(&ctx, &mut app, 1280.0, 900.0, false);
        let texts = rendered_texts(&output);
        for expected in [
            "In progress",
            "Queued Song",
            "Queued",
            "Resolving Song",
            "Resolving",
            "Progress Song",
            "Downloading",
            "512 B of 1.0 KB",
            "Unknown Total",
            "256 B downloaded",
            "Tagging Song",
            "Tagging",
            "Failed: sesión expirada",
            "Cancelled Song",
            "Cancelled",
            "Downloaded",
            "No downloads yet.",
        ] {
            assert!(
                texts.iter().any(|text| text == expected),
                "missing {expected:?} in {texts:?}"
            );
        }
        // Cancel exists only for queued/resolving/downloading/tagging jobs.
        let cancels = text_positions(&output, "Cancel");
        assert_eq!(cancels.len(), 5, "cancel buttons for active jobs only");
        output.drop_without_applying_deltas();

        // Clicking Cancel on the first job (track 1) sends DownloadCmd::Cancel.
        click_at(&ctx, &mut app, cancels[0], 1280.0, 900.0, false);
        assert!(matches!(
            dl_cmds.try_recv(),
            Ok(DownloadCmd::Cancel { track_id: 1 })
        ));

        // Spanish labels update live for jobs and the unavailable banner.
        app.lang = Language::Es;
        app.downloads.unavailable = true;
        let output = render(&ctx, &mut app, 1280.0, 900.0, false);
        let texts = rendered_texts(&output);
        for expected in [
            "En curso",
            "En cola",
            "Resolviendo",
            "Descargando",
            "512 B de 1.0 KB",
            "256 B descargados",
            "Etiquetando",
            "Error: sesión expirada",
            "Cancelado",
            "Descargadas",
            strings(Language::Es).downloads_unavailable,
        ] {
            assert!(
                texts.iter().any(|text| text == expected),
                "missing {expected:?} in {texts:?}"
            );
        }
    }

    #[test]
    fn downloads_view_lists_filters_plays_offline_and_confirms_delete() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut api_cmds, _api_tx) = test_app(&dir, false);
        let (mut player_cmds, _player_tx) = app.install_test_player();
        let (mut dl_cmds, _dl_events) = install_fake_download_worker(&mut app);
        let root = dir.path().join("music");
        let alpha = sample_entry(
            &root,
            1,
            "Alpha Song",
            "Band One",
            "Record A",
            StreamCodec::Flac,
            1024,
            "2026-01-01T00:00:00+00:00",
        );
        let beta = sample_entry(
            &root,
            2,
            "Beta Tune",
            "The Other",
            "Night Album",
            StreamCodec::Aac,
            2048,
            "2026-02-01T00:00:00+00:00",
        );
        app.downloads.index.insert(alpha.clone());
        app.downloads.index.insert(beta.clone());

        let ctx = egui::Context::default();
        let output = render(&ctx, &mut app, 1280.0, 900.0, false);
        let texts = rendered_texts(&output);
        for expected in [
            "Downloaded",
            "Beta Tune",
            "The Other · Night Album",
            "AAC 320 · 2.0 KB",
            "Alpha Song",
            "Band One · Record A",
            "FLAC 16-bit · 44.1 kHz · 1.0 KB",
        ] {
            assert!(
                texts.iter().any(|text| text == expected),
                "missing {expected:?} in {texts:?}"
            );
        }
        assert_eq!(text_positions(&output, "Play").len(), 2);
        assert_eq!(text_positions(&output, "Remove download").len(), 2);
        output.drop_without_applying_deltas();

        // Case-insensitive album filter; deterministic newest-first order.
        app.downloads.filter = "NIGHT".to_owned();
        let output = render(&ctx, &mut app, 1280.0, 900.0, false);
        let texts = rendered_texts(&output);
        assert!(texts.iter().any(|text| text == "Beta Tune"));
        assert!(!texts.iter().any(|text| text == "Alpha Song"));
        output.drop_without_applying_deltas();

        // No-results filter state.
        app.downloads.filter = "zzz".to_owned();
        let output = render(&ctx, &mut app, 1280.0, 900.0, false);
        let texts = rendered_texts(&output);
        assert!(
            texts
                .iter()
                .any(|text| text == "No downloads match the filter."),
            "missing no-results state: {texts:?}"
        );
        output.drop_without_applying_deltas();
        app.downloads.filter.clear();

        // Play the first row (Beta, newest) via its Play button: works signed
        // out, offline, with no API request and no lyrics request.
        let output = render(&ctx, &mut app, 1280.0, 900.0, false);
        let play_pos = text_positions(&output, "Play")[0];
        output.drop_without_applying_deltas();
        click_at(&ctx, &mut app, play_pos, 1280.0, 900.0, false);
        assert_eq!(app.queue.current().map(|t| t.id), Some(2));
        assert_eq!(app.playback.track.as_ref().map(|t| t.id), Some(2));
        assert_eq!(
            app.playback.current_source,
            Some(PlaySource::Local(beta.absolute_path()))
        );
        let cmds: Vec<PlayerCmd> = std::iter::from_fn(|| player_cmds.try_recv().ok()).collect();
        assert!(
            cmds.iter().any(|cmd| matches!(
                cmd,
                PlayerCmd::Play {
                    track_id: 2,
                    source: PlaySource::Local(path),
                    ..
                } if *path == beta.absolute_path()
            )),
            "local Play must be dispatched: {cmds:?}"
        );
        assert!(
            api_cmds.try_recv().is_err(),
            "offline play must not ask the API"
        );
        assert!(app.pending.is_empty());
        assert!(matches!(
            app.lyrics,
            crate::app::LyricsState::NotFound { track_id: 2 }
        ));

        // Delete opens the shared confirmation modal; nothing is dispatched yet.
        let output = render(&ctx, &mut app, 1280.0, 900.0, false);
        let remove_pos = text_positions(&output, "Remove download")[0];
        output.drop_without_applying_deltas();
        click_at(&ctx, &mut app, remove_pos, 1280.0, 900.0, false);
        let pending = app
            .downloads
            .pending_removal
            .clone()
            .expect("delete asks for confirmation");
        assert_eq!(pending.track_id, 2);
        assert_eq!(pending.title, "Beta Tune");
        assert!(dl_cmds.try_recv().is_err(), "no Remove before confirming");

        // Shared modal: Cancel dismisses without dispatching.
        let output = render(&ctx, &mut app, 1280.0, 900.0, true);
        let texts = rendered_texts(&output);
        assert!(
            has_containing(&texts, "Beta Tune") && has_containing(&texts, "Remove the download"),
            "confirmation copy expected: {texts:?}"
        );
        let cancel_pos = text_positions(&output, "Cancel")[0];
        output.drop_without_applying_deltas();
        click_at(&ctx, &mut app, cancel_pos, 1280.0, 900.0, true);
        assert!(app.downloads.pending_removal.is_none());
        assert!(
            dl_cmds.try_recv().is_err(),
            "Cancel must not dispatch Remove"
        );

        // Confirm dispatches exactly one Remove command.
        let output = render(&ctx, &mut app, 1280.0, 900.0, false);
        let remove_pos = text_positions(&output, "Remove download")[0];
        output.drop_without_applying_deltas();
        click_at(&ctx, &mut app, remove_pos, 1280.0, 900.0, false);
        assert!(app.downloads.pending_removal.is_some());
        let output = render(&ctx, &mut app, 1280.0, 900.0, true);
        let removes = text_positions(&output, "Remove download");
        let confirm_pos = *removes.last().expect("modal confirm button rendered");
        output.drop_without_applying_deltas();
        click_at(&ctx, &mut app, confirm_pos, 1280.0, 900.0, true);
        assert!(app.downloads.pending_removal.is_none());
        assert!(matches!(
            dl_cmds.try_recv(),
            Ok(DownloadCmd::Remove { track_id: 2 })
        ));
        assert!(dl_cmds.try_recv().is_err());
    }

    #[test]
    fn downloads_view_empty_state_and_folder_actions() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _api_cmds, _api_tx) = test_app(&dir, false);
        let (mut dl_cmds, _dl_events) = install_fake_download_worker(&mut app);
        let ctx = egui::Context::default();
        let output = render(&ctx, &mut app, 1280.0, 900.0, false);
        let texts = rendered_texts(&output);
        for expected in [
            "Downloads",
            "Choose folder",
            "Open folder",
            "Filter by title, artist or album…",
            "Downloaded",
            "No downloads yet.",
        ] {
            assert!(
                texts.iter().any(|text| text == expected),
                "missing {expected:?} in {texts:?}"
            );
        }
        output.drop_without_applying_deltas();

        // Open folder: existing dir opens itself; missing child opens parent.
        let root = dir.path().join("music");
        std::fs::create_dir_all(&root).unwrap();
        app.config.prefs.download_dir = Some(root.clone());
        let mut opened: Option<PathBuf> = None;
        open_downloads_folder_with(&mut app, |path| {
            opened = Some(path.to_path_buf());
            Ok(())
        });
        assert_eq!(opened.as_deref(), Some(root.as_path()));
        assert!(app.toasts.items.is_empty());

        let missing_child = root.join("not-yet-created");
        app.config.prefs.download_dir = Some(missing_child);
        let mut opened: Option<PathBuf> = None;
        open_downloads_folder_with(&mut app, |path| {
            opened = Some(path.to_path_buf());
            Ok(())
        });
        assert_eq!(opened.as_deref(), Some(root.as_path()));

        // Opener failure surfaces the localized error toast.
        let en = strings(Language::En);
        app.config.prefs.download_dir = Some(root.clone());
        open_downloads_folder_with(&mut app, |_| {
            Err(std::io::Error::new(std::io::ErrorKind::Other, "no opener"))
        });
        assert_eq!(
            app.toasts.items.last().map(|t| (t.level, t.text.as_str())),
            Some((ToastLevel::Error, en.downloads_open_folder_failed))
        );

        // Unresolvable folder (no existing parent) fails without calling opener.
        app.config.prefs.download_dir = Some(PathBuf::from("no-such-parent/child"));
        let mut called = false;
        open_downloads_folder_with(&mut app, |_| {
            called = true;
            Ok(())
        });
        assert!(!called);
        assert_eq!(
            app.toasts.items.last().map(|t| t.text.as_str()),
            Some(en.downloads_open_folder_failed)
        );

        // Picked folder: cancelled pick is a no-op; Some applies set_download_dir.
        assert!(!apply_picked_download_dir(&mut app, None));
        assert_eq!(
            app.config.prefs.download_dir,
            Some(PathBuf::from("no-such-parent/child"))
        );
        assert!(dl_cmds.try_recv().is_err());

        let picked = dir.path().join("picked-folder");
        assert!(apply_picked_download_dir(&mut app, Some(picked.clone())));
        assert_eq!(app.config.prefs.download_dir, Some(picked.clone()));
        match dl_cmds.try_recv().expect("SetDownloadDir") {
            DownloadCmd::SetDownloadDir(got) => assert_eq!(got, picked),
            other => panic!("expected SetDownloadDir, got {other:?}"),
        }
        assert_eq!(
            app.toasts.items.last().map(|t| (t.level, t.text.as_str())),
            Some((ToastLevel::Info, en.download_dir_changed))
        );
    }

    #[test]
    fn downloads_view_signed_out_missing_file_toasts_and_does_not_play() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut api_cmds, _api_tx) = test_app(&dir, false);
        let (mut player_cmds, _player_tx) = app.install_test_player();
        let (mut dl_cmds, _dl_events) = install_fake_download_worker(&mut app);
        let root = dir.path().join("music");
        let entry = sample_entry(
            &root,
            8,
            "Vanished Song",
            "Band One",
            "Record A",
            StreamCodec::Flac,
            1024,
            "2026-01-01T00:00:00+00:00",
        );
        // The indexed file disappears after publication (identity recorded).
        std::fs::remove_file(entry.absolute_path()).unwrap();
        app.downloads.index.insert(entry.clone());

        let ctx = egui::Context::default();
        let output = render(&ctx, &mut app, 1280.0, 900.0, false);
        let play_pos = text_positions(&output, "Play")[0];
        output.drop_without_applying_deltas();
        click_at(&ctx, &mut app, play_pos, 1280.0, 900.0, false);

        let en = strings(Language::En);
        assert_eq!(
            app.toasts.items.last().map(|t| (t.level, t.text.as_str())),
            Some((ToastLevel::Error, en.download_file_missing))
        );
        assert!(app.queue.is_empty());
        assert_eq!(app.queue.current(), None);
        assert_eq!(app.playback.track, None);
        assert!(app.playback.current_source.is_none());
        assert!(app.pending.is_empty());
        let cmds: Vec<PlayerCmd> = std::iter::from_fn(|| player_cmds.try_recv().ok()).collect();
        assert!(
            cmds.iter()
                .all(|cmd| !matches!(cmd, PlayerCmd::Play { .. }))
        );
        let requests: Vec<WorkerCmd> = std::iter::from_fn(|| api_cmds.try_recv().ok()).collect();
        assert!(
            !requests
                .iter()
                .any(|cmd| matches!(cmd, WorkerCmd::Request { .. }))
        );
        assert!(dl_cmds.try_recv().is_err());
    }

    #[test]
    fn downloads_view_cover_is_cached_only_signed_out_or_offline_and_fetches_signed_in() {
        use crate::covers::CoverSize;
        use crate::covers::test_support::{Reply, TestServer, encode_jpeg};

        let good = encode_jpeg(8, 8, 21);
        let server = TestServer::start({
            let good = good.clone();
            move |_| Reply::normal(200, good.clone())
        });
        let ctx = egui::Context::default();
        egui_extras::install_image_loaders(&ctx);

        // Signed out, uncached cover: placeholder only, no fetch is queued.
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _api_cmds, _api_tx) = test_app(&dir, false);
        let url = server.url("/signed-out-uncached.jpg");
        let mut entry = sample_entry(
            &dir.path().join("music"),
            11,
            "Uncached Row",
            "Band",
            "Record",
            StreamCodec::Flac,
            1024,
            "2026-01-01T00:00:00+00:00",
        );
        entry.cover = Some(url.clone());
        app.downloads.index.insert(entry);
        let cached_path = app.covers.cover_path(&url, CoverSize::Thumb);
        let _ = render(&ctx, &mut app, 1280.0, 900.0, false).drop_without_applying_deltas();
        std::thread::sleep(std::time::Duration::from_millis(150));
        let _ = render(&ctx, &mut app, 1280.0, 900.0, false).drop_without_applying_deltas();
        assert_eq!(
            server.request_count(),
            0,
            "signed-out Downloads must not fetch uncached cover art"
        );
        assert!(!cached_path.exists());

        // Signed out, cached cover: renders from disk with no network request.
        std::fs::create_dir_all(app.paths.covers_dir()).unwrap();
        std::fs::write(&cached_path, &good).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let mut decoded = false;
        loop {
            // Inspect each single frame: the texture upload delta only appears
            // once, so use the raw frame output instead of the two-frame render
            // helper (which drops the first frame's deltas).
            let output = run_input(&ctx, &mut app, screen_input(1280.0, 900.0), false);
            if output
                .textures_delta
                .set
                .values()
                .flatten()
                .any(|delta| delta.image.resolution() == [8, 8])
            {
                decoded = true;
            }
            output.drop_without_applying_deltas();
            if decoded || std::time::Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(
            decoded,
            "cached cover must render in the signed-out Downloads view"
        );
        assert_eq!(
            server.request_count(),
            0,
            "rendering a cached cover must not fetch"
        );

        // Signed in and online: an uncached cover queues a normal fetch.
        let dir2 = tempfile::tempdir().unwrap();
        let (mut app2, _api2, _tx2) = test_app(&dir2, true);
        let url2 = server.url("/signed-in-fetch.jpg");
        let mut entry2 = sample_entry(
            &dir2.path().join("music"),
            12,
            "Online Row",
            "Band",
            "Record",
            StreamCodec::Flac,
            1024,
            "2026-01-01T00:00:00+00:00",
        );
        entry2.cover = Some(url2.clone());
        app2.downloads.index.insert(entry2);
        let target = app2.covers.cover_path(&url2, CoverSize::Thumb);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            let _ = render(&ctx, &mut app2, 1280.0, 900.0, false).drop_without_applying_deltas();
            if target.is_file() || std::time::Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        assert!(
            target.is_file(),
            "signed-in Downloads row must still fetch uncached covers"
        );
        assert_eq!(server.request_count(), 1);

        // Signed in but offline: cached-only again (no new request).
        app2.offline = true;
        let url3 = server.url("/offline-uncached.jpg");
        let mut entry3 = sample_entry(
            &dir2.path().join("music"),
            13,
            "Offline Row",
            "Band",
            "Record",
            StreamCodec::Flac,
            1024,
            "2026-01-01T00:00:00+00:00",
        );
        entry3.cover = Some(url3.clone());
        app2.downloads.index.insert(entry3);
        let _ = render(&ctx, &mut app2, 1280.0, 900.0, false).drop_without_applying_deltas();
        std::thread::sleep(std::time::Duration::from_millis(150));
        let _ = render(&ctx, &mut app2, 1280.0, 900.0, false).drop_without_applying_deltas();
        assert_eq!(
            server.request_count(),
            1,
            "offline Downloads must not fetch uncached cover art"
        );
        assert!(!app2.covers.cover_path(&url3, CoverSize::Thumb).exists());
    }
}
