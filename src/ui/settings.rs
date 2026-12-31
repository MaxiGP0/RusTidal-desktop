//! Ajustes (Settings) view: account, playback quality and sleep timer, downloads folder and
//! concurrency, appearance/language, cover-cache storage, updater and about
//! sections, plus the sign-out confirmation modal.
//!
//! Every visible label comes from [`crate::i18n::strings`]; this module never
//! hardcodes user-facing copy.

use std::time::{Duration, Instant};

use eframe::egui::{self, CornerRadius, Margin, RichText, Sense, Vec2};

use crate::app::{App, SleepTimer, UpdaterStatus};
use crate::config::QualityPref;
use crate::i18n::{self, LanguagePref, Strings};
use crate::ui::controls::{self, ButtonVariant};
use crate::ui::downloads::format_bytes;
use crate::ui::{island_settings, now_playing, theme, widgets};

/// Preset durations (minutes) offered by the sleep timer row.
const SLEEP_TIMER_PRESETS: [u16; 3] = [15, 30, 60];

/// Localized label of a preferred-quality option.
pub fn quality_label(pref: QualityPref, s: &Strings) -> &'static str {
    match pref {
        QualityPref::LosslessPreferred => s.quality_lossless_pref,
        QualityPref::High => s.quality_high,
    }
}

/// Localized label of a language preference option.
pub fn language_pref_label(pref: LanguagePref, s: &Strings) -> &'static str {
    match pref {
        LanguagePref::System => s.language_system,
        LanguagePref::Es => s.language_es,
        LanguagePref::En => s.language_en,
    }
}

/// Localized cover-cache size line (`{size}` replaced with `format_bytes`).
pub fn cache_size_text(bytes: u64, s: &Strings) -> String {
    s.cache_size.replace("{size}", &format_bytes(bytes))
}

/// Paints the Ajustes view: header plus scrollable sections. Reachable signed
/// in and signed out.
pub fn show(ui: &mut egui::Ui, app: &mut App) {
    let s = i18n::strings(app.lang);
    widgets::page_title(ui, s.settings_title);
    ui.add_space(16.0);
    egui::ScrollArea::vertical()
        .id_salt("settings_scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.set_max_width(ui.available_width().min(780.0));
            account_section(ui, app, s);
            playback_section(ui, app, s);
            downloads_section(ui, app, s);
            appearance_section(ui, app, s);
            island_settings::show_section(ui, app, s);
            storage_section(ui, app, s);
            updates_section(ui, app, s);
            about_section(ui, app, s);
        });
}

pub(crate) fn section(ui: &mut egui::Ui, title: &str, add: impl FnOnce(&mut egui::Ui)) {
    let width = ui.available_width();
    widgets::card_frame()
        .inner_margin(Margin::same(18))
        .show(ui, |ui| {
            ui.set_width((width - 36.0).max(120.0));
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                let (marker, _) = ui.allocate_exact_size(Vec2::new(3.0, 16.0), Sense::hover());
                ui.painter()
                    .rect_filled(marker, CornerRadius::same(2), theme::ACCENT);
                ui.label(
                    RichText::new(title)
                        .font(theme::semibold(16.0))
                        .color(theme::TEXT),
                );
            });
            ui.add_space(10.0);
            add(ui);
        });
    ui.add_space(14.0);
}

fn info_row(ui: &mut egui::Ui, label: &str, value: &str) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        ui.label(
            RichText::new(label)
                .font(theme::regular(13.5))
                .color(theme::TEXT_SECONDARY),
        );
        ui.label(
            RichText::new(value)
                .font(theme::regular(13.5))
                .color(theme::TEXT),
        );
    });
}

fn note(ui: &mut egui::Ui, text: &str) {
    ui.add(
        egui::Label::new(
            RichText::new(text)
                .font(theme::regular(12.5))
                .color(theme::TEXT_SECONDARY),
        )
        .wrap(),
    );
}

fn account_section(ui: &mut egui::Ui, app: &mut App, s: &'static Strings) {
    section(ui, s.settings_account, |ui| {
        if app.signed_in() {
            let user_id = app
                .config
                .user_id
                .map(|id| id.to_string())
                .unwrap_or_else(|| s.settings_not_available.to_owned());
            let country = {
                let code = app.config.country_code.trim();
                if code.is_empty() {
                    s.settings_not_available.to_owned()
                } else {
                    code.to_owned()
                }
            };
            info_row(ui, s.settings_user_id, &user_id);
            info_row(ui, s.settings_country, &country);
            ui.add_space(6.0);
            note(ui, s.settings_plan_note);
            ui.add_space(10.0);
            if controls::button(ui, s.sign_out, ButtonVariant::Danger, true).clicked() {
                app.settings.confirm_sign_out = true;
            }
        } else {
            note(ui, s.settings_signed_out);
        }
    });
}

fn playback_section(ui: &mut egui::Ui, app: &mut App, s: &'static Strings) {
    section(ui, s.settings_playback, |ui| {
        ui.label(
            RichText::new(s.settings_quality)
                .font(theme::regular(13.5))
                .color(theme::TEXT),
        );
        ui.add_space(4.0);
        let mut selected = app.config.prefs.quality_pref;
        let before = selected;
        controls::radio_value(
            ui,
            &mut selected,
            QualityPref::LosslessPreferred,
            quality_label(QualityPref::LosslessPreferred, s),
        );
        controls::radio_value(
            ui,
            &mut selected,
            QualityPref::High,
            quality_label(QualityPref::High, s),
        );
        if selected != before {
            app.set_quality_pref(selected);
        }
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            ui.label(
                RichText::new(s.settings_gapless)
                    .font(theme::regular(13.5))
                    .color(theme::TEXT),
            );
            ui.label(
                RichText::new(s.settings_always_on)
                    .font(theme::regular(12.5))
                    .color(theme::TEXT_SECONDARY),
            );
        });
        sleep_timer_controls(ui, app, s);
    });
}

/// Sleep-timer block inside Playback: presets (15/30/60 min), end-of-track and
/// the active status line with its Cancel button. The timer is runtime-only.
fn sleep_timer_controls(ui: &mut egui::Ui, app: &mut App, s: &'static Strings) {
    ui.add_space(8.0);
    ui.label(
        RichText::new(s.settings_sleep_timer)
            .font(theme::regular(13.5))
            .color(theme::TEXT),
    );
    ui.add_space(4.0);
    note(ui, s.sleep_timer_note);
    ui.add_space(6.0);
    let active_minutes = match app.sleep_timer {
        SleepTimer::Countdown { minutes, .. } => Some(minutes),
        _ => None,
    };
    let end_of_track_active = app.sleep_timer == SleepTimer::EndOfTrack;
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        for minutes in SLEEP_TIMER_PRESETS {
            let label = s
                .sleep_timer_minutes
                .replace("{minutes}", &minutes.to_string());
            let variant = if active_minutes == Some(minutes) {
                ButtonVariant::Primary
            } else {
                ButtonVariant::Secondary
            };
            if controls::small_button(ui, &label, variant, true).clicked() {
                app.arm_sleep_countdown(minutes);
            }
        }
        let variant = if end_of_track_active {
            ButtonVariant::Primary
        } else {
            ButtonVariant::Secondary
        };
        if controls::small_button(ui, s.sleep_timer_end_of_track, variant, true).clicked() {
            app.set_sleep_timer(SleepTimer::EndOfTrack);
        }
    });
    match app.sleep_timer {
        SleepTimer::Countdown { deadline, .. } => {
            let remaining = deadline.saturating_duration_since(Instant::now());
            // Refresh the remaining time every second while the countdown shows.
            ui.ctx().request_repaint_after(
                remaining
                    .min(Duration::from_secs(1))
                    .max(Duration::from_millis(1)),
            );
            let status = s
                .sleep_timer_pause_in
                .replace("{time}", &now_playing::format_time(remaining.as_secs_f64()));
            sleep_timer_status_row(ui, app, &status, s);
        }
        SleepTimer::EndOfTrack => {
            sleep_timer_status_row(ui, app, s.sleep_timer_end_of_track_active, s);
        }
        SleepTimer::Off => {}
    }
}

/// Active-timer line: localized status text plus the shared Cancel button.
fn sleep_timer_status_row(ui: &mut egui::Ui, app: &mut App, status: &str, s: &'static Strings) {
    ui.add_space(6.0);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        ui.label(
            RichText::new(status)
                .font(theme::regular(12.5))
                .color(theme::TEXT_SECONDARY),
        );
        if controls::small_button(ui, s.common_cancel, ButtonVariant::Secondary, true).clicked() {
            app.cancel_sleep_timer();
        }
    });
}

fn downloads_section(ui: &mut egui::Ui, app: &mut App, s: &'static Strings) {
    section(ui, s.settings_downloads, |ui| {
        ui.label(
            RichText::new(s.settings_download_dir)
                .font(theme::regular(13.5))
                .color(theme::TEXT),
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
                .color(theme::TEXT_SECONDARY),
            )
            .truncate(),
        );
        ui.add_space(8.0);
        if controls::button(ui, s.settings_change_folder, ButtonVariant::Secondary, true).clicked()
        {
            crate::ui::downloads::pick_download_dir(app);
        }
        ui.add_space(6.0);
        note(ui, s.settings_folder_note);
        ui.add_space(10.0);
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            ui.label(
                RichText::new(s.settings_concurrency)
                    .font(theme::regular(13.5))
                    .color(theme::TEXT),
            );
            let current = app.config.prefs.concurrent_downloads.clamp(1, 4);
            for value in 1..=4u8 {
                let selected = value == current;
                let variant = if selected {
                    ButtonVariant::Primary
                } else {
                    ButtonVariant::Secondary
                };
                if controls::small_button(ui, &value.to_string(), variant, true).clicked()
                    && !selected
                {
                    app.set_concurrency(value);
                }
            }
        });
    });
}

fn appearance_section(ui: &mut egui::Ui, app: &mut App, s: &'static Strings) {
    section(ui, s.settings_appearance, |ui| {
        ui.label(
            RichText::new(s.settings_language)
                .font(theme::regular(13.5))
                .color(theme::TEXT),
        );
        ui.add_space(4.0);
        let mut selected = app.config.prefs.language;
        let before = selected;
        controls::radio_value(
            ui,
            &mut selected,
            LanguagePref::System,
            language_pref_label(LanguagePref::System, s),
        );
        controls::radio_value(
            ui,
            &mut selected,
            LanguagePref::Es,
            language_pref_label(LanguagePref::Es, s),
        );
        controls::radio_value(
            ui,
            &mut selected,
            LanguagePref::En,
            language_pref_label(LanguagePref::En, s),
        );
        if selected != before {
            app.set_language(selected);
        }
        ui.add_space(8.0);
        info_row(ui, s.settings_theme, s.settings_theme_dark);
        ui.add_space(10.0);
        let mut adaptive = app.config.prefs.adaptive_art_background;
        if controls::checkbox(ui, &mut adaptive, s.settings_adaptive_background).changed() {
            app.set_adaptive_art_background(adaptive);
        }
        ui.add_space(4.0);
        note(ui, s.settings_adaptive_background_note);
    });
}

fn storage_section(ui: &mut egui::Ui, app: &mut App, s: &'static Strings) {
    section(ui, s.settings_storage, |ui| {
        // Render only reads the cached size computed on Settings entry / after
        // a clear; no cache-directory walk happens on ordinary repaints.
        ui.label(
            RichText::new(cache_size_text(app.settings.cover_cache_bytes, s))
                .font(theme::regular(13.5))
                .color(theme::TEXT),
        );
        ui.add_space(8.0);
        if controls::button(ui, s.clear_cache, ButtonVariant::Secondary, true).clicked() {
            app.clear_cover_cache();
        }
    });
}

fn updates_section(ui: &mut egui::Ui, app: &mut App, s: &'static Strings) {
    section(ui, s.settings_updates, |ui| {
        let mut auto_update = app.config.prefs.auto_update;
        if controls::checkbox(ui, &mut auto_update, s.settings_auto_update).changed() {
            app.set_auto_update(auto_update);
        }
        ui.add_space(4.0);
        note(ui, s.settings_updates_note);
        ui.add_space(10.0);
        ui.label(
            RichText::new(app.updater_status(s))
                .font(theme::regular(13.5))
                .color(theme::TEXT),
        );
        ui.add_space(10.0);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 8.0;
            let busy = app.updater.is_busy();
            let check_enabled =
                !busy && (app.updater.handle.is_some() || app.updater.worker_config.is_some());
            if controls::button(ui, s.updater_check, ButtonVariant::Secondary, check_enabled)
                .clicked()
            {
                app.check_for_updates(ui.ctx());
            }
            let available_url = match &app.updater.status {
                UpdaterStatus::Available { releases_url, .. } => Some(releases_url.clone()),
                _ => None,
            };
            if let Some(url) = available_url
                && controls::button(ui, s.updater_open_releases, ButtonVariant::Secondary, true)
                    .clicked()
            {
                app.open_releases_page(&url);
            }
            let manual_ready = matches!(
                app.updater.status,
                UpdaterStatus::Ready {
                    auto_install: false,
                    ..
                }
            );
            if manual_ready
                && controls::button(ui, s.updater_restart_install, ButtonVariant::Primary, true)
                    .clicked()
            {
                app.restart_to_install_update(ui.ctx());
            }
        });
    });
}

fn about_section(ui: &mut egui::Ui, app: &mut App, s: &'static Strings) {
    section(ui, s.settings_about, |ui| {
        info_row(ui, s.settings_version, env!("CARGO_PKG_VERSION"));
        info_row(ui, s.settings_license, "GPL-3.0");
        ui.add_space(4.0);
        ui.label(
            RichText::new(s.settings_attribution)
                .font(theme::regular(13.5))
                .color(theme::TEXT),
        );
        ui.add_space(8.0);
        if controls::button(ui, s.shortcuts_help_button, ButtonVariant::Secondary, true).clicked() {
            app.settings.shortcuts_help_open = true;
        }
        ui.add_space(8.0);
        note(ui, s.about_unofficial);
        ui.add_space(4.0);
        note(ui, s.about_personal_use);
    });
}

/// Renders the sign-out confirmation modal when open. Called once per frame
/// from `ui::show`. Confirm clears the flag and calls [`App::sign_out`];
/// Cancel, Escape and outside clicks dismiss it without signing out.
pub fn show_sign_out_confirm(ctx: &egui::Context, app: &mut App) {
    if !app.settings.confirm_sign_out {
        return;
    }
    let s = i18n::strings(app.lang);
    let mut confirm = false;
    let mut cancel = false;
    let modal = egui::Modal::new(egui::Id::unique("settings_sign_out_confirm_modal"))
        .frame(widgets::modal_frame())
        .backdrop_color(theme::SCRIM)
        .show(ctx, |ui| {
            ui.set_width(380.0);
            ui.label(
                RichText::new(s.sign_out)
                    .font(theme::semibold(19.0))
                    .color(theme::TEXT),
            );
            ui.add_space(8.0);
            ui.add(
                egui::Label::new(
                    RichText::new(s.sign_out_confirm)
                        .font(theme::regular(13.5))
                        .color(theme::TEXT_SECONDARY),
                )
                .wrap(),
            );
            ui.add_space(14.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 8.0;
                if controls::button(ui, s.sign_out_confirm_yes, ButtonVariant::Danger, true)
                    .clicked()
                {
                    confirm = true;
                }
                if controls::button(ui, s.common_cancel, ButtonVariant::Secondary, true).clicked() {
                    cancel = true;
                }
            });
        });
    if confirm {
        app.settings.confirm_sign_out = false;
        app.sign_out();
    } else if cancel || modal.should_close() {
        app.settings.confirm_sign_out = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::{Language, strings};

    #[test]
    fn quality_language_and_cache_helpers_are_localized() {
        let es = strings(Language::Es);
        let en = strings(Language::En);
        assert_eq!(
            quality_label(QualityPref::LosslessPreferred, es),
            "Lossless preferido (FLAC)"
        );
        assert_eq!(
            quality_label(QualityPref::LosslessPreferred, en),
            "Lossless preferred (FLAC)"
        );
        assert_eq!(
            quality_label(QualityPref::High, en),
            "High efficiency (AAC 320)"
        );
        assert_eq!(language_pref_label(LanguagePref::System, es), "Sistema");
        assert_eq!(language_pref_label(LanguagePref::Es, en), "Spanish");
        assert_eq!(language_pref_label(LanguagePref::En, en), "English");
        assert_eq!(cache_size_text(1536, en), "Cover cache: 1.5 KB");
        assert_eq!(cache_size_text(0, es), "Caché de portadas: 0 B");
    }

    // ---------------------------------------------------------------------
    // Headless UI tests (Task 20)
    // ---------------------------------------------------------------------

    use crate::api::worker::WorkerCmd;
    use crate::api::{ApiEvent, ApiHandle};
    use crate::app::{LoginUiState, View};
    use crate::config::{self, APP_DIR, Config, ConfigWriter, Paths};
    use crate::downloads::worker::{DownloadCmd, DownloadEvent, DownloadHandle};
    use eframe::egui::{Event, Modifiers, PointerButton, Pos2, RawInput, Rect, Shape};
    use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

    fn test_app(
        dir: &tempfile::TempDir,
        signed_in: bool,
        lang: Language,
    ) -> (App, UnboundedReceiver<WorkerCmd>, UnboundedSender<ApiEvent>) {
        let paths = Paths::at(
            dir.path().join("roaming").join(APP_DIR),
            dir.path().join("local").join(APP_DIR),
        );
        let config = if signed_in {
            Config {
                access_token: Some("old-access".to_owned()),
                refresh_token: Some("old-refresh".to_owned()),
                expires_at: Some("2030-01-01T00:00:00Z".to_owned()),
                user_id: Some(4242),
                country_code: "AR".to_owned(),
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
            lang,
            ApiHandle { cmds },
            api_rx,
            writer,
            LoginUiState::Idle,
        );
        app.open_view(View::Settings);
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

    fn screen_input(w: f32, h: f32) -> RawInput {
        RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, egui::vec2(w, h))),
            ..Default::default()
        }
    }

    fn run_shell(ctx: &egui::Context, app: &mut App, input: RawInput) -> egui::FullOutput {
        ctx.run_ui(input, |ui| crate::ui::show(ui, app))
    }

    fn render(ctx: &egui::Context, app: &mut App, w: f32, h: f32) -> egui::FullOutput {
        run_shell(ctx, app, screen_input(w, h)).drop_without_applying_deltas();
        run_shell(ctx, app, screen_input(w, h))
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

    fn click_at(ctx: &egui::Context, app: &mut App, pos: Pos2, w: f32, h: f32) {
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
        run_shell(ctx, app, press).drop_without_applying_deltas();
        let release = RawInput {
            events: vec![Event::PointerButton {
                pos,
                button: PointerButton::Primary,
                pressed: false,
                modifiers: Modifiers::default(),
            }],
            ..screen_input(w, h)
        };
        run_shell(ctx, app, release).drop_without_applying_deltas();
    }

    fn click_text(
        ctx: &egui::Context,
        app: &mut App,
        w: f32,
        h: f32,
        needle: &str,
    ) -> egui::FullOutput {
        let output = render(ctx, app, w, h);
        let positions = text_positions(&output, needle);
        let pos = *positions
            .first()
            .unwrap_or_else(|| panic!("text {needle:?} not rendered"));
        output.drop_without_applying_deltas();
        click_at(ctx, app, pos, w, h);
        render(ctx, app, w, h)
    }

    /// Path of a real cache-owned cover file (matching the cache naming scheme)
    /// so cache-size/clear tests exercise owned-file accounting.
    fn owned_cover(dir: &std::path::Path, seed: &str) -> std::path::PathBuf {
        dir.join(crate::covers::cache_file_name(
            seed,
            crate::covers::CoverSize::Thumb,
        ))
    }

    #[test]
    fn settings_view_renders_all_sections_signed_in_and_signed_out() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _cmds, _tx) = test_app(&dir, true, Language::En);
        let custom_dir = dir.path().join("Mis Descargas");
        app.config.prefs.download_dir = Some(custom_dir.clone());
        let covers_dir = app.paths.covers_dir();
        std::fs::create_dir_all(&covers_dir).unwrap();
        std::fs::write(owned_cover(&covers_dir, "signed-in"), vec![1u8; 2048]).unwrap();
        // Entering Settings computes the cached cache size once.
        app.open_view(View::Settings);
        let en = strings(Language::En);
        let ctx = egui::Context::default();
        let output = render(&ctx, &mut app, 1280.0, 2800.0);
        let texts = rendered_texts(&output);
        for expected in [
            "Settings",
            "Account",
            "User ID",
            "4242",
            "Country",
            "AR",
            en.settings_plan_note,
            "Sign out",
            "Playback",
            "Preferred quality",
            "Lossless preferred (FLAC)",
            "High efficiency (AAC 320)",
            "Gapless playback",
            "Always on",
            "Sleep timer",
            en.sleep_timer_note,
            "15 min",
            "30 min",
            "60 min",
            "End of track",
            "Downloads",
            "Downloads folder",
            "Change folder…",
            en.settings_folder_note,
            "Simultaneous downloads",
            "1",
            "2",
            "3",
            "4",
            "Appearance",
            "Language",
            "System",
            "Spanish",
            "English",
            "Theme",
            "Dark",
            "Dynamic Island",
            en.island_enabled,
            "Storage",
            "Cover cache: 2.0 KB",
            "Clear cache",
            "Updates",
            en.settings_auto_update,
            en.settings_updates_note,
            en.updater_status_idle,
            en.updater_check,
            "About",
            "Version",
            env!("CARGO_PKG_VERSION"),
            "License",
            "GPL-3.0",
            "Based on Riptide",
            en.about_unofficial,
            en.about_personal_use,
        ] {
            assert!(
                texts.iter().any(|text| text == expected),
                "missing {expected:?} in {texts:?}"
            );
        }
        assert!(
            texts
                .iter()
                .any(|text| text == &custom_dir.display().to_string()),
            "configured folder path must render: {texts:?}"
        );
        output.drop_without_applying_deltas();

        // Signed out: no account details / sign-out button, short login hint.
        let dir2 = tempfile::tempdir().unwrap();
        let (mut app2, _cmds2, _tx2) = test_app(&dir2, false, Language::En);
        let ctx2 = egui::Context::default();
        let output = render(&ctx2, &mut app2, 1280.0, 2500.0);
        let texts = rendered_texts(&output);
        for expected in [
            "Settings",
            "Account",
            "Sign in to access your library.",
            "Playback",
            "Downloads",
            "Appearance",
            "Dynamic Island",
            "Storage",
            "Updates",
            "About",
        ] {
            assert!(
                texts.iter().any(|text| text == expected),
                "missing {expected:?} in {texts:?}"
            );
        }
        for absent in ["Sign out", "User ID", "Country"] {
            assert!(
                !texts.iter().any(|text| text == absent),
                "signed-out settings must not render {absent:?}: {texts:?}"
            );
        }

        // Spanish locale renders the section title «Isla dinámica».
        let dir3 = tempfile::tempdir().unwrap();
        let (mut app3, _cmds3, _tx3) = test_app(&dir3, false, Language::Es);
        let ctx3 = egui::Context::default();
        let output = render(&ctx3, &mut app3, 1280.0, 2600.0);
        let texts = rendered_texts(&output);
        for expected in ["Isla dinámica", "Mostrar isla", "Editar isla"] {
            assert!(
                texts.iter().any(|text| text == expected),
                "missing {expected:?} in Spanish settings: {texts:?}"
            );
        }
        output.drop_without_applying_deltas();
    }

    #[test]
    fn settings_language_switches_live_updates_labels_and_persists() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _cmds, _tx) = test_app(&dir, false, Language::En);
        config::save_config(&app.paths, &app.config).unwrap();
        app.settings.cover_cache_bytes = 1536;
        assert_eq!(app.lang, Language::En);
        let ctx = egui::Context::default();

        let output = click_text(&ctx, &mut app, 1280.0, 2500.0, "Spanish");
        assert_eq!(app.lang, Language::Es);
        assert_eq!(app.config.prefs.language, LanguagePref::Es);
        let texts = rendered_texts(&output);
        for expected in [
            "Ajustes",
            "Cuenta",
            "Reproducción",
            "Descargas",
            "Apariencia",
            "Almacenamiento",
            "Actualizaciones",
            "Acerca de",
            "Sistema",
            "Español",
            "Inglés",
            "Inicia sesión para acceder a tu biblioteca.",
            "Caché de portadas: 1.5 KB",
        ] {
            assert!(
                texts.iter().any(|text| text == expected),
                "missing {expected:?} in {texts:?}"
            );
        }
        assert!(
            !texts.iter().any(|text| text == "Settings"),
            "old language labels must be replaced: {texts:?}"
        );
        output.drop_without_applying_deltas();
        app.flush_config().unwrap();
        assert_eq!(
            config::load_config(&app.paths).prefs.language,
            LanguagePref::Es
        );

        // The Downloads view (reachable signed out) renders in Spanish too.
        app.open_view(View::Downloads);
        let output = render(&ctx, &mut app, 1280.0, 900.0);
        let texts = rendered_texts(&output);
        for expected in [
            "Descargas",
            "Elegir carpeta",
            "Abrir carpeta",
            "Descargadas",
            "Todavía no hay descargas.",
        ] {
            assert!(
                texts.iter().any(|text| text == expected),
                "missing {expected:?} in {texts:?}"
            );
        }
        output.drop_without_applying_deltas();

        // Back to Ajustes (still Spanish) and switch to English live. The
        // language change does not re-enter Settings, so the cached size stays.
        app.back();
        assert_eq!(app.view, View::Settings);
        app.settings.cover_cache_bytes = 1536;
        let output = click_text(&ctx, &mut app, 1280.0, 2300.0, "Inglés");
        assert_eq!(app.lang, Language::En);
        assert_eq!(app.config.prefs.language, LanguagePref::En);
        let texts = rendered_texts(&output);
        for expected in [
            "Settings",
            "Account",
            "Sign in to access your library.",
            "Cover cache: 1.5 KB",
        ] {
            assert!(
                texts.iter().any(|text| text == expected),
                "missing {expected:?} in {texts:?}"
            );
        }
        assert!(!texts.iter().any(|text| text == "Ajustes"));
        output.drop_without_applying_deltas();
        app.flush_config().unwrap();
        assert_eq!(
            config::load_config(&app.paths).prefs.language,
            LanguagePref::En
        );
    }

    #[test]
    fn settings_quality_and_concurrency_controls_call_handlers() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _cmds, _tx) = test_app(&dir, true, Language::En);
        config::save_config(&app.paths, &app.config).unwrap();
        let (mut dl_cmds, _dl_events) = install_fake_download_worker(&mut app);
        let ctx = egui::Context::default();

        let output = click_text(&ctx, &mut app, 1280.0, 2300.0, "High efficiency (AAC 320)");
        output.drop_without_applying_deltas();
        assert_eq!(app.config.prefs.quality_pref, QualityPref::High);
        app.flush_config().unwrap();
        let disk = config::load_config(&app.paths);
        assert_eq!(disk.prefs.quality_pref, QualityPref::High);
        assert_eq!(disk.access_token.as_deref(), Some("old-access"));

        let output = click_text(&ctx, &mut app, 1280.0, 2300.0, "Lossless preferred (FLAC)");
        output.drop_without_applying_deltas();
        assert_eq!(
            app.config.prefs.quality_pref,
            QualityPref::LosslessPreferred
        );

        // Concurrency stepper buttons 1..=4 call set_concurrency (clamped).
        let output = click_text(&ctx, &mut app, 1280.0, 2300.0, "4");
        output.drop_without_applying_deltas();
        assert_eq!(app.config.prefs.concurrent_downloads, 4);
        assert!(matches!(
            dl_cmds.try_recv(),
            Ok(DownloadCmd::SetConcurrency(4))
        ));

        let output = click_text(&ctx, &mut app, 1280.0, 2300.0, "1");
        output.drop_without_applying_deltas();
        assert_eq!(app.config.prefs.concurrent_downloads, 1);
        assert!(matches!(
            dl_cmds.try_recv(),
            Ok(DownloadCmd::SetConcurrency(1))
        ));
        app.flush_config().unwrap();
        let disk = config::load_config(&app.paths);
        assert_eq!(disk.prefs.concurrent_downloads, 1);
        assert_eq!(disk.prefs.quality_pref, QualityPref::LosslessPreferred);
        assert_eq!(disk.refresh_token.as_deref(), Some("old-refresh"));
    }

    #[test]
    fn settings_cache_clear_and_sign_out_confirmation() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, mut api_cmds, _tx) = test_app(&dir, true, Language::En);
        config::save_config(&app.paths, &app.config).unwrap();
        let (mut dl_cmds, _dl_events) = install_fake_download_worker(&mut app);
        let covers_dir = app.paths.covers_dir();
        std::fs::create_dir_all(&covers_dir).unwrap();
        std::fs::write(owned_cover(&covers_dir, "clear-me"), vec![1u8; 2048]).unwrap();
        // Re-enter Settings so the cached cache size reflects the new file.
        app.open_view(View::Settings);
        let ctx = egui::Context::default();

        let output = render(&ctx, &mut app, 1280.0, 2300.0);
        let texts = rendered_texts(&output);
        assert!(texts.iter().any(|text| text == "Cover cache: 2.0 KB"));
        let clear_pos = text_positions(&output, "Clear cache")[0];
        output.drop_without_applying_deltas();
        click_at(&ctx, &mut app, clear_pos, 1280.0, 2300.0);
        assert_eq!(app.covers.cache_size_bytes(), 0);
        assert_eq!(app.settings.cover_cache_bytes, 0);
        assert_eq!(
            app.toasts.items.last().map(|t| (t.level, t.text.as_str())),
            Some((
                crate::ui::toast::ToastLevel::Success,
                strings(Language::En).cache_cleared
            ))
        );
        let output = render(&ctx, &mut app, 1280.0, 2300.0);
        assert!(
            rendered_texts(&output)
                .iter()
                .any(|text| text == "Cover cache: 0 B")
        );
        output.drop_without_applying_deltas();

        // Sign out asks for confirmation first; Cancel keeps the session.
        let output = click_text(&ctx, &mut app, 1280.0, 2300.0, "Sign out");
        assert!(app.settings.confirm_sign_out);
        assert!(app.signed_in());
        let texts = rendered_texts(&output);
        for expected in [
            strings(Language::En).sign_out_confirm,
            "Yes, sign out",
            "Cancel",
        ] {
            assert!(
                texts.iter().any(|text| text == expected),
                "missing modal copy {expected:?} in {texts:?}"
            );
        }
        output.drop_without_applying_deltas();
        let output = click_text(&ctx, &mut app, 1280.0, 2300.0, "Cancel");
        assert!(!app.settings.confirm_sign_out);
        assert!(app.signed_in());
        assert!(
            !rendered_texts(&output)
                .iter()
                .any(|text| text == "Yes, sign out")
        );
        output.drop_without_applying_deltas();

        // Confirm signs out, keeps downloads, and returns to Home (Login shell).
        let output = click_text(&ctx, &mut app, 1280.0, 2300.0, "Sign out");
        assert!(app.settings.confirm_sign_out);
        let yes_pos = text_positions(&output, "Yes, sign out")[0];
        output.drop_without_applying_deltas();
        click_at(&ctx, &mut app, yes_pos, 1280.0, 2300.0);
        assert!(!app.settings.confirm_sign_out);
        assert!(!app.signed_in());
        assert!(app.config.access_token.is_none());
        assert!(app.config.refresh_token.is_none());
        assert_eq!(app.login, LoginUiState::Idle);
        assert_eq!(app.view, View::Home);
        assert!(app.downloads.handle.is_some());
        let api_cmds: Vec<WorkerCmd> = std::iter::from_fn(|| api_cmds.try_recv().ok()).collect();
        assert!(api_cmds.iter().any(|cmd| matches!(cmd, WorkerCmd::SignOut)));
        let dl_cmds: Vec<DownloadCmd> = std::iter::from_fn(|| dl_cmds.try_recv().ok()).collect();
        assert!(
            dl_cmds
                .iter()
                .any(|cmd| matches!(cmd, DownloadCmd::CancelAllPending)),
            "sign-out retires pending download jobs: {dl_cmds:?}"
        );
    }

    #[test]
    fn settings_cache_size_renders_cached_value_without_disk_walks_and_refreshes() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _cmds, _tx) = test_app(&dir, true, Language::En);
        let covers_dir = app.paths.covers_dir();
        std::fs::create_dir_all(&covers_dir).unwrap();
        let ctx = egui::Context::default();

        // Helper entered Settings while the cache was empty: cached value is 0.
        assert_eq!(app.settings.cover_cache_bytes, 0);
        let cover = owned_cover(&covers_dir, "cached-cover");
        std::fs::write(&cover, vec![1u8; 2048]).unwrap();
        // Rendering only reads the cached value; it must not re-walk the disk.
        let output = render(&ctx, &mut app, 1280.0, 2300.0);
        let texts = rendered_texts(&output);
        assert!(
            texts.iter().any(|text| text == "Cover cache: 0 B"),
            "render must use the cached size, not walk the cache dir: {texts:?}"
        );
        output.drop_without_applying_deltas();
        assert_eq!(app.settings.cover_cache_bytes, 0);

        // Re-entering Settings computes the new size once.
        app.open_view(View::Settings);
        assert_eq!(app.settings.cover_cache_bytes, 2048);
        let output = render(&ctx, &mut app, 1280.0, 2300.0);
        assert!(
            rendered_texts(&output)
                .iter()
                .any(|text| text == "Cover cache: 2.0 KB")
        );
        output.drop_without_applying_deltas();

        // Delete cache files behind the UI's back: several frames must keep
        // showing the cached value (a per-frame disk walk would show 0 B).
        std::fs::remove_file(&cover).unwrap();
        assert_eq!(app.covers.cache_size_bytes(), 0);
        for _ in 0..3 {
            let output = render(&ctx, &mut app, 1280.0, 2300.0);
            let texts = rendered_texts(&output);
            assert!(
                texts.iter().any(|text| text == "Cover cache: 2.0 KB"),
                "cached size must survive frames without disk access: {texts:?}"
            );
            assert!(!texts.iter().any(|text| text == "Cover cache: 0 B"));
            output.drop_without_applying_deltas();
        }

        // Sentinel: display is driven purely by the cached state.
        app.settings.cover_cache_bytes = 4096;
        let output = render(&ctx, &mut app, 1280.0, 2300.0);
        assert!(
            rendered_texts(&output)
                .iter()
                .any(|text| text == "Cover cache: 4.0 KB")
        );
        output.drop_without_applying_deltas();

        // Re-entering after the cache changed on disk refreshes the value.
        std::fs::write(owned_cover(&covers_dir, "refreshed-cover"), vec![2u8; 3072]).unwrap();
        app.open_view(View::Downloads);
        app.open_view(View::Settings);
        assert_eq!(app.settings.cover_cache_bytes, 3072);
        let output = render(&ctx, &mut app, 1280.0, 2300.0);
        let texts = rendered_texts(&output);
        assert!(texts.iter().any(|text| text == "Cover cache: 3.0 KB"));
        let clear_pos = text_positions(&output, "Clear cache")[0];
        output.drop_without_applying_deltas();

        // Clearing updates the cached size to the actual (0) value in the UI.
        click_at(&ctx, &mut app, clear_pos, 1280.0, 2300.0);
        assert_eq!(app.settings.cover_cache_bytes, 0);
        assert_eq!(app.covers.cache_size_bytes(), 0);
        let output = render(&ctx, &mut app, 1280.0, 2300.0);
        assert!(
            rendered_texts(&output)
                .iter()
                .any(|text| text == "Cover cache: 0 B")
        );
        output.drop_without_applying_deltas();
    }

    // ---------------------------------------------------------------------
    // Installer updater settings (injected fake worker, no network)
    // ---------------------------------------------------------------------

    use crate::updater::{UpdaterCommand, UpdaterEvent, UpdaterHandle};

    fn install_fake_updater_worker(
        app: &mut App,
    ) -> (
        UnboundedReceiver<UpdaterCommand>,
        UnboundedSender<UpdaterEvent>,
    ) {
        let (cmd_tx, cmd_rx) = unbounded_channel();
        let (ev_tx, ev_rx) = unbounded_channel();
        app.updater.handle = Some(UpdaterHandle { cmds: cmd_tx });
        app.updater.rx = Some(ev_rx);
        (cmd_rx, ev_tx)
    }

    fn run_shell_with_commands(
        ctx: &egui::Context,
        app: &mut App,
        input: RawInput,
    ) -> Vec<egui::ViewportCommand> {
        let output = ctx.run_ui(input, |ui| crate::ui::show(ui, app));
        let commands = output
            .viewport_output
            .get(&egui::ViewportId::ROOT)
            .map(|viewport| viewport.commands.clone())
            .unwrap_or_default();
        output.drop_without_applying_deltas();
        commands
    }

    #[test]
    fn settings_auto_update_toggle_persists_and_manual_check_uses_fake_worker() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _cmds, _tx) = test_app(&dir, false, Language::En);
        config::save_config(&app.paths, &app.config).unwrap();
        let (mut up_cmds, up_events) = install_fake_updater_worker(&mut app);
        let ctx = egui::Context::default();
        let en = strings(Language::En);

        let output = render(&ctx, &mut app, 1280.0, 2500.0);
        let texts = rendered_texts(&output);
        for expected in [
            "Updates",
            en.settings_auto_update,
            en.settings_updates_note,
            en.updater_status_idle,
            en.updater_check,
        ] {
            assert!(
                texts.iter().any(|text| text == expected),
                "missing {expected:?} in {texts:?}"
            );
        }
        output.drop_without_applying_deltas();
        assert!(app.config.prefs.auto_update);

        // Toggle off through the checkbox and persist.
        let output = click_text(&ctx, &mut app, 1280.0, 2500.0, en.settings_auto_update);
        assert!(!app.config.prefs.auto_update);
        app.flush_config().unwrap();
        assert!(!config::load_config(&app.paths).prefs.auto_update);
        output.drop_without_applying_deltas();

        // Toggle back on.
        let output = click_text(&ctx, &mut app, 1280.0, 2500.0, en.settings_auto_update);
        assert!(app.config.prefs.auto_update);
        app.flush_config().unwrap();
        assert!(config::load_config(&app.paths).prefs.auto_update);
        output.drop_without_applying_deltas();

        // Manual Check sends a non-auto command and disables the button.
        let output = click_text(&ctx, &mut app, 1280.0, 2500.0, en.updater_check);
        assert!(app.updater.manual_check_pending);
        assert_eq!(app.updater.status, UpdaterStatus::Checking);
        assert!(matches!(
            up_cmds.try_recv(),
            Ok(UpdaterCommand::Check { auto: false })
        ));
        assert!(
            rendered_texts(&output)
                .iter()
                .any(|text| text == en.updater_status_checking)
        );
        output.drop_without_applying_deltas();

        // The disabled Check button ignores clicks while a check is in flight.
        let output = click_text(&ctx, &mut app, 1280.0, 2500.0, en.updater_check);
        output.drop_without_applying_deltas();
        assert!(up_cmds.try_recv().is_err());

        // Worker reports up to date: status + info toast, manual flag consumed.
        up_events.send(UpdaterEvent::UpToDate).unwrap();
        app.poll_updater_events(&ctx);
        assert_eq!(app.updater.status, UpdaterStatus::UpToDate);
        assert!(!app.updater.manual_check_pending);
        assert_eq!(
            app.toasts.items.last().map(|t| t.text.as_str()),
            Some(en.updater_status_up_to_date)
        );
        let output = render(&ctx, &mut app, 1280.0, 2300.0);
        assert!(
            rendered_texts(&output)
                .iter()
                .any(|text| text == en.updater_status_up_to_date)
        );
        output.drop_without_applying_deltas();
    }

    #[test]
    fn settings_updater_status_and_actions_render_from_injected_events() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _cmds, _tx) = test_app(&dir, false, Language::En);
        let (_up_cmds, up_events) = install_fake_updater_worker(&mut app);
        let ctx = egui::Context::default();
        let en = strings(Language::En);
        let installer = dir.path().join("updates").join("RusTidal-Setup-0.2.0.exe");

        // Available: status + "Open releases page", no restart button.
        up_events
            .send(UpdaterEvent::Available {
                version: "0.2.0".to_owned(),
                releases_url: "https://example.invalid/releases/latest".to_owned(),
            })
            .unwrap();
        app.poll_updater_events(&ctx);
        let output = render(&ctx, &mut app, 1280.0, 2500.0);
        let texts = rendered_texts(&output);
        for expected in [
            "Update 0.2.0 available.",
            "Open releases page",
            "Check for updates",
        ] {
            assert!(
                texts.iter().any(|text| text == expected),
                "missing {expected:?} in {texts:?}"
            );
        }
        assert!(!texts.iter().any(|text| text == "Restart and install"));
        output.drop_without_applying_deltas();

        // Downloading: percentage status and disabled Check button.
        up_events.send(UpdaterEvent::Checking).unwrap();
        app.poll_updater_events(&ctx);
        up_events
            .send(UpdaterEvent::Downloading {
                version: "0.2.0".to_owned(),
                downloaded: 512,
                total: 1024,
            })
            .unwrap();
        app.poll_updater_events(&ctx);
        let output = render(&ctx, &mut app, 1280.0, 2500.0);
        assert!(
            rendered_texts(&output)
                .iter()
                .any(|text| text == "Downloading update 0.2.0… 50%")
        );
        output.drop_without_applying_deltas();
        assert!(app.updater.is_busy());
        let output = click_text(&ctx, &mut app, 1280.0, 2500.0, en.updater_check);
        output.drop_without_applying_deltas();
        assert!(!app.updater.manual_check_pending);
        assert_eq!(
            app.updater.status,
            UpdaterStatus::Downloading {
                version: "0.2.0".to_owned(),
                downloaded: 512,
                total: 1024,
            }
        );

        // Manual Ready: status + toast + "Restart and install" button.
        up_events
            .send(UpdaterEvent::Ready {
                version: "0.2.0".to_owned(),
                installer_path: installer.clone(),
                installer_size: 1,
                installer_sha256: "0".repeat(64),
                auto_install: false,
            })
            .unwrap();
        app.poll_updater_events(&ctx);
        assert!(!app.updater.launch_on_exit);
        assert_eq!(
            app.toasts.items.last().map(|t| t.text.as_str()),
            Some("Update 0.2.0 ready to install.")
        );
        let output = render(&ctx, &mut app, 1280.0, 2500.0);
        let texts = rendered_texts(&output);
        for expected in ["Update 0.2.0 ready to install.", "Restart and install"] {
            assert!(
                texts.iter().any(|text| text == expected),
                "missing {expected:?} in {texts:?}"
            );
        }
        let restart_pos = text_positions(&output, "Restart and install")[0];
        output.drop_without_applying_deltas();
        click_at(&ctx, &mut app, restart_pos, 1280.0, 2500.0);
        assert!(app.updater.launch_on_exit);
        assert_eq!(app.updater.take_installer_for_exit(), Some(installer));
        assert_eq!(app.updater.take_installer_for_exit(), None);
    }

    #[test]
    fn settings_updater_auto_ready_closes_without_manual_button_and_failures_localize() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _cmds, _tx) = test_app(&dir, false, Language::Es);
        let (_up_cmds, up_events) = install_fake_updater_worker(&mut app);
        let ctx = egui::Context::default();
        let es = strings(Language::Es);
        let installer = dir.path().join("updates").join("RusTidal-Setup-0.3.0.exe");

        let output = render(&ctx, &mut app, 1280.0, 2300.0);
        let texts = rendered_texts(&output);
        for expected in [
            "Actualizaciones",
            es.settings_auto_update,
            es.updater_status_idle,
            es.updater_check,
        ] {
            assert!(
                texts.iter().any(|text| text == expected),
                "missing {expected:?} in {texts:?}"
            );
        }
        output.drop_without_applying_deltas();

        // Automatic Ready arms the exit install, issues Close once and offers
        // no manual "Restart and install" button.
        up_events.send(UpdaterEvent::Checking).unwrap();
        app.poll_updater_events(&ctx);
        up_events
            .send(UpdaterEvent::Ready {
                version: "0.3.0".to_owned(),
                installer_path: installer.clone(),
                installer_size: 1,
                installer_sha256: "0".repeat(64),
                auto_install: true,
            })
            .unwrap();
        app.poll_updater_events(&ctx);
        assert!(app.updater.auto_close_issued);
        assert!(app.updater.launch_on_exit);
        assert!(app.updater.pending_auto_close);
        let output = ctx.run_ui(screen_input(1280.0, 2300.0), |ui| {
            crate::ui::show(ui, &mut app);
            app.flush_pending_auto_close(ui.ctx());
        });
        let commands = output
            .viewport_output
            .get(&egui::ViewportId::ROOT)
            .map(|viewport| viewport.commands.clone())
            .unwrap_or_default();
        let texts = rendered_texts(&output);
        assert!(
            commands.contains(&egui::ViewportCommand::Close),
            "expected Close viewport command, got {commands:?}"
        );
        assert!(
            texts
                .iter()
                .any(|text| text == "Actualización 0.3.0 lista para instalar.")
        );
        assert!(!texts.iter().any(|text| text == "Reiniciar e instalar"));
        output.drop_without_applying_deltas();

        // Automatic failures are silent; manual failures show localized copy.
        let dir2 = tempfile::tempdir().unwrap();
        let (mut app2, _cmds2, _tx2) = test_app(&dir2, false, Language::Es);
        let (_up_cmds2, up_events2) = install_fake_updater_worker(&mut app2);
        let ctx2 = egui::Context::default();
        up_events2
            .send(UpdaterEvent::Failed("signature".to_owned()))
            .unwrap();
        app2.poll_updater_events(&ctx2);
        assert_eq!(app2.updater.status, UpdaterStatus::Idle);
        assert!(app2.toasts.items.is_empty());

        let (manual_tx, mut manual_rx) = unbounded_channel();
        app2.updater.handle = Some(UpdaterHandle { cmds: manual_tx });
        app2.check_for_updates(&ctx2);
        assert!(matches!(
            manual_rx.try_recv(),
            Ok(UpdaterCommand::Check { auto: false })
        ));
        up_events2
            .send(UpdaterEvent::Failed("signature".to_owned()))
            .unwrap();
        app2.poll_updater_events(&ctx2);
        assert_eq!(
            app2.updater.status,
            UpdaterStatus::Failed("signature".to_owned())
        );
        assert_eq!(
            app2.toasts.items.last().map(|t| t.text.as_str()),
            Some(es.updater_error_signature)
        );
        let output = render(&ctx2, &mut app2, 1280.0, 2300.0);
        assert!(
            rendered_texts(&output)
                .iter()
                .any(|text| text == es.updater_error_signature)
        );
        output.drop_without_applying_deltas();
    }

    #[test]
    fn settings_adaptive_background_toggle_persists() {
        let dir = tempfile::tempdir().unwrap();
        let (mut app, _cmds, _tx) = test_app(&dir, false, Language::En);
        config::save_config(&app.paths, &app.config).unwrap();
        let ctx = egui::Context::default();
        let en = strings(Language::En);

        let output = render(&ctx, &mut app, 1280.0, 2300.0);
        let texts = rendered_texts(&output);
        for expected in [
            en.settings_adaptive_background,
            en.settings_adaptive_background_note,
        ] {
            assert!(
                texts.iter().any(|text| text == expected),
                "missing {expected:?} in {texts:?}"
            );
        }
        output.drop_without_applying_deltas();
        assert!(app.config.prefs.adaptive_art_background);

        let output = click_text(
            &ctx,
            &mut app,
            1280.0,
            2300.0,
            en.settings_adaptive_background,
        );
        output.drop_without_applying_deltas();
        assert!(!app.config.prefs.adaptive_art_background);
        app.flush_config().unwrap();
        assert!(
            !config::load_config(&app.paths)
                .prefs
                .adaptive_art_background
        );

        let output = click_text(
            &ctx,
            &mut app,
            1280.0,
            2300.0,
            en.settings_adaptive_background,
        );
        output.drop_without_applying_deltas();
        assert!(app.config.prefs.adaptive_art_background);
        app.flush_config().unwrap();
        assert!(
            config::load_config(&app.paths)
                .prefs
                .adaptive_art_background
        );
    }

    #[test]
    fn sleep_timer_section_arms_replaces_and_cancels() {
        use crate::app::SleepTimer;
        use std::time::Instant;

        let dir = tempfile::tempdir().unwrap();
        let (mut app, _cmds, _tx) = test_app(&dir, true, Language::Es);
        config::save_config(&app.paths, &app.config).unwrap();
        let ctx = egui::Context::default();
        let es = strings(Language::Es);
        let (w, h) = (1280.0, 2300.0);
        let pause_in_prefix = es
            .sleep_timer_pause_in
            .split("{time}")
            .next()
            .expect("pause-in template has a prefix");

        // Idle: title, note and the four preset buttons render; no status line.
        let output = render(&ctx, &mut app, w, h);
        let texts = rendered_texts(&output);
        for expected in [
            es.settings_sleep_timer,
            es.sleep_timer_note,
            "15 min",
            "30 min",
            "60 min",
            es.sleep_timer_end_of_track,
        ] {
            assert!(
                texts.iter().any(|text| text == expected),
                "missing {expected:?} in {texts:?}"
            );
        }
        assert!(
            !texts.iter().any(|text| text.starts_with(pause_in_prefix)),
            "idle timer must not show a countdown status: {texts:?}"
        );
        assert!(
            !texts
                .iter()
                .any(|t| t == es.sleep_timer_end_of_track_active)
        );
        output.drop_without_applying_deltas();
        assert_eq!(app.sleep_timer, SleepTimer::Off);

        // Clicking "15 min" arms a 15-minute countdown and shows the remaining time.
        let output = click_text(&ctx, &mut app, w, h, "15 min");
        match app.sleep_timer {
            SleepTimer::Countdown { deadline, minutes } => {
                assert_eq!(minutes, 15);
                assert!(deadline > Instant::now(), "deadline must be in the future");
            }
            other => panic!("expected a 15-minute countdown, got {other:?}"),
        }
        let texts = rendered_texts(&output);
        let status = texts
            .iter()
            .find(|text| text.starts_with(pause_in_prefix))
            .unwrap_or_else(|| panic!("missing countdown status in {texts:?}"));
        let rest = status
            .strip_prefix(pause_in_prefix)
            .expect("status starts with the pause-in prefix");
        let (mins, secs) = rest
            .rsplit_once(':')
            .unwrap_or_else(|| panic!("remaining time must be m:ss, got {rest:?}"));
        assert!(
            mins == "14" || mins == "15",
            "15-minute countdown must show ~15:00 remaining, got {rest:?}"
        );
        assert_eq!(secs.len(), 2, "seconds must be zero-padded: {rest:?}");
        assert!(secs.chars().all(|c| c.is_ascii_digit()));
        assert!(
            !texts
                .iter()
                .any(|t| t == es.sleep_timer_end_of_track_active),
            "countdown must not show the end-of-track status: {texts:?}"
        );
        output.drop_without_applying_deltas();

        // The timer is runtime-only: flushing an armed timer must not persist it
        // (Task 4 covers the config round-trip); flush still succeeds cleanly.
        app.flush_config().unwrap();

        // Choosing "60 min" replaces the running countdown.
        let output = click_text(&ctx, &mut app, w, h, "60 min");
        match app.sleep_timer {
            SleepTimer::Countdown { minutes, .. } => assert_eq!(minutes, 60),
            other => panic!("expected a 60-minute countdown, got {other:?}"),
        }
        let texts = rendered_texts(&output);
        assert!(
            texts.iter().any(|text| text.starts_with(pause_in_prefix)),
            "replaced countdown must still show status: {texts:?}"
        );
        output.drop_without_applying_deltas();

        // Cancel clears the countdown and its status line.
        let output = click_text(&ctx, &mut app, w, h, es.common_cancel);
        assert_eq!(app.sleep_timer, SleepTimer::Off);
        let texts = rendered_texts(&output);
        assert!(
            !texts.iter().any(|text| text.starts_with(pause_in_prefix)),
            "cancelled timer must hide the countdown status: {texts:?}"
        );
        output.drop_without_applying_deltas();

        // End of track arms the stop-at-EOF mode and shows its own status line.
        let output = click_text(&ctx, &mut app, w, h, es.sleep_timer_end_of_track);
        assert_eq!(app.sleep_timer, SleepTimer::EndOfTrack);
        let texts = rendered_texts(&output);
        assert!(
            texts
                .iter()
                .any(|t| t == es.sleep_timer_end_of_track_active),
            "missing end-of-track status in {texts:?}"
        );
        assert!(!texts.iter().any(|text| text.starts_with(pause_in_prefix)));
        output.drop_without_applying_deltas();

        // Cancel clears end-of-track mode too.
        let output = click_text(&ctx, &mut app, w, h, es.common_cancel);
        assert_eq!(app.sleep_timer, SleepTimer::Off);
        let texts = rendered_texts(&output);
        assert!(
            !texts
                .iter()
                .any(|t| t == es.sleep_timer_end_of_track_active),
            "cancelled end-of-track timer must hide its status: {texts:?}"
        );
        output.drop_without_applying_deltas();
    }
}
