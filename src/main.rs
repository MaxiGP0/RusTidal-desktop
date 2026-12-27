// Hide the console window in release builds on Windows; debug builds keep it for logs.
#![cfg_attr(
    all(not(debug_assertions), target_os = "windows"),
    windows_subsystem = "windows"
)]

mod api;
mod app;
mod auth;
mod config;
mod covers;
mod downloads;
mod i18n;
mod island;
mod island_native;
mod library;
mod lyrics;
mod media_controls;
mod player;
mod queue;
mod search;
mod session;
mod ui;
mod updater;

use std::path::Path;

use eframe::egui;
use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::EnvFilter;

/// Starts daily rolling file logging in `log_dir` (`tidal-desktop.log.<date>`),
/// filtered by `TIDAL_DESKTOP_LOG` (default `warn`). Keeps the non-blocking
/// worker guard alive by returning it to `main`; if the log directory cannot
/// be created, logging degrades to a sink so startup never fails.
fn init_logging(log_dir: &Path) -> Option<WorkerGuard> {
    let filter =
        EnvFilter::try_from_env("TIDAL_DESKTOP_LOG").unwrap_or_else(|_| EnvFilter::new("warn"));

    let appender = std::fs::create_dir_all(log_dir).ok().and_then(|()| {
        tracing_appender::rolling::Builder::new()
            .rotation(tracing_appender::rolling::Rotation::DAILY)
            .filename_prefix("tidal-desktop.log")
            .build(log_dir)
            .ok()
    });

    match appender {
        Some(appender) => {
            let (writer, guard) = tracing_appender::non_blocking(appender);
            let _ = tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_ansi(false)
                .with_writer(writer)
                .try_init();
            Some(guard)
        }
        None => {
            let _ = tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_ansi(false)
                .with_writer(std::io::sink)
                .try_init();
            None
        }
    }
}

/// Loads the bundled app mark and resizes it for the window/taskbar icon.
fn load_window_icon() -> Option<std::sync::Arc<egui::IconData>> {
    let decoded = image::load_from_memory(include_bytes!("../assets/icon.png")).ok()?;
    let resized = decoded
        .resize_exact(256, 256, image::imageops::FilterType::Lanczos3)
        .to_rgba8();
    let (width, height) = resized.dimensions();
    Some(std::sync::Arc::new(egui::IconData {
        rgba: resized.into_raw(),
        width,
        height,
    }))
}

fn main() -> eframe::Result {
    let paths = config::Paths::detect();
    let log_guard = init_logging(&paths.log_dir());
    tracing::info!("Tidal Desktop iniciando");

    // Restore the persisted window size before the native window is created:
    // eframe 0.38 builds the window from `NativeOptions`, so `App::new` alone
    // cannot change the initial viewport. `App::new` reads the same preference
    // again (clamped) and re-applies it once through `ViewportCommand::InnerSize`.
    let initial_size = config::load_config(&paths)
        .prefs
        .window_size
        .map(config::clamp_window_size)
        .unwrap_or(config::DEFAULT_WINDOW_SIZE);

    let mut viewport = egui::ViewportBuilder::default()
        .with_inner_size(initial_size)
        .with_min_inner_size(config::MIN_WINDOW_SIZE)
        .with_title("Tidal Desktop");
    if let Some(icon) = load_window_icon() {
        viewport = viewport.with_icon(icon);
    }
    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    let result = eframe::run_native(
        "Tidal Desktop",
        options,
        Box::new(|cc| Ok(Box::new(app::App::new(cc)))),
    );
    // Keep the non-blocking logging guard alive through the whole event loop
    // (including `App::on_exit`/Drop) and flush pending log lines at exit.
    drop(log_guard);
    result
}

#[cfg(test)]
mod tests {
    #[test]
    fn bundled_window_icon_decodes_to_256_rgba() {
        let icon = super::load_window_icon().expect("bundled window icon must decode");
        assert_eq!(icon.width, 256);
        assert_eq!(icon.height, 256);
        assert_eq!(icon.rgba.len(), 256 * 256 * 4);
        assert!(icon.rgba.iter().any(|&channel| channel != 0));
    }
}
