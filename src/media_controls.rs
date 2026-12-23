//! Windows System Media Transport Controls (SMTC) and OS media-key bridge.
//!
//! Production spawns one dedicated thread that owns `souvlaki::MediaControls`
//! (created for the main window HWND), applies [`MediaCmd`] updates on a std
//! channel and forwards OS media events back to the egui app through a tokio
//! unbounded channel. Unit tests exercise the pure mapping and the command
//! loop with an in-memory fake backend; no real OS media controls are created.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::time::Duration;

use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

/// Display name shown by the OS media controls.
pub const MEDIA_DISPLAY_NAME: &str = "Tidal Desktop";
/// MPRIS bus name (Linux only; kept valid for the shared souvlaki config).
pub const MEDIA_DBUS_NAME: &str = "tidal_desktop";
/// Fixed seek step used for OS events that carry no offset (Windows
/// fast-forward / rewind buttons arrive as `Seek(Forward/Backward)`).
pub const DEFAULT_SEEK_STEP_SECS: i64 = 10;
/// Largest absolute seek offset accepted from the OS, in seconds (24 h).
pub const MAX_SEEK_OFFSET_SECS: i64 = 86_400;
/// File name of the neutral placeholder artwork written once to the app cache.
pub const NEUTRAL_ARTWORK_FILE_NAME: &str = "media-placeholder.png";
/// Bundled neutral artwork (small dark disc, no text/branding). souvlaki 0.9.3
/// cannot clear the Windows SMTC thumbnail (`cover_url: None` skips
/// `SetThumbnail`), so missing/untrusted artwork and `Clear` send this local
/// image through a `file://` URL to replace any previous thumbnail.
const NEUTRAL_ARTWORK_BYTES: &[u8] = include_bytes!("../assets/media_placeholder.png");
/// Bounded interval between best-effort retries of a failed [`MediaCmd::Clear`].
const CLEAR_RETRY_INTERVAL: Duration = Duration::from_secs(2);

/// Egui temporary-data key under which [`register_window_handle`] stores the
/// main window's native handle for the next [`spawn_media_controls`] call.
const MEDIA_HWND_KEY: &str = "tidal_desktop_main_window_hwnd";

/// Commands sent from the app to the OS media-controls thread.
#[derive(Clone, Debug)]
pub enum MediaCmd {
    NowPlaying {
        title: Option<String>,
        artist: Option<String>,
        album: Option<String>,
        cover_url: Option<String>,
        duration: Option<Duration>,
    },
    Playback(MediaPlaybackState),
    Clear,
    Shutdown,
}

/// Playback state mirrored to the OS media controls.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaPlaybackState {
    Playing,
    Paused,
    Stopped,
}

/// OS media-control events relevant to playback (mapped from souvlaki).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaControlEvent {
    Play,
    Pause,
    Toggle,
    Next,
    Previous,
    Stop,
    /// Seek by a signed number of seconds relative to the current position.
    SeekBy(i64),
}

/// Registers the main window's native handle (HWND on Windows) in `ctx` so the
/// next [`spawn_media_controls`] call can create SMTC controls for that window.
/// Windows requires an HWND; `souvlaki::MediaControls::new` panics without one,
/// so the handle is passed explicitly instead of letting the media thread
/// create controls for no window.
pub fn register_window_handle(ctx: &egui::Context, hwnd: isize) {
    ctx.data_mut(|data| data.insert_temp(egui::Id::unique(MEDIA_HWND_KEY), hwnd));
}

/// Spawns the dedicated OS media-controls thread and returns the command
/// sender for the app plus the receiver of mapped OS media events.
///
/// If the main window handle was registered with [`register_window_handle`]
/// the thread creates `souvlaki::MediaControls` for it and attaches the event
/// callback (which maps events, forwards them on the tokio channel and calls
/// `ctx.request_repaint()`). Any failure to create or attach the platform
/// controls is logged as a warning and ends the thread gracefully; the
/// returned sender stays usable (sends fail and are ignored by the app) and
/// the event receiver closes.
pub fn spawn_media_controls(
    ctx: egui::Context,
) -> (Sender<MediaCmd>, UnboundedReceiver<MediaControlEvent>) {
    let hwnd = ctx.data(|data| data.get_temp::<isize>(egui::Id::unique(MEDIA_HWND_KEY)));
    spawn_media_controls_with_hwnd(ctx, hwnd)
}

fn spawn_media_controls_with_hwnd(
    ctx: egui::Context,
    hwnd: Option<isize>,
) -> (Sender<MediaCmd>, UnboundedReceiver<MediaControlEvent>) {
    let (cmd_tx, cmd_rx) = std::sync::mpsc::channel();
    let (event_tx, event_rx) = unbounded_channel();
    let spawn_result = std::thread::Builder::new()
        .name("tidal-media-controls".to_owned())
        .spawn(move || run_media_thread(ctx, hwnd, cmd_rx, event_tx));
    if let Err(err) = spawn_result {
        tracing::warn!(
            reason = %err,
            "no se pudo iniciar el hilo de controles multimedia del sistema"
        );
    }
    (cmd_tx, event_rx)
}

fn run_media_thread(
    ctx: egui::Context,
    hwnd: Option<isize>,
    cmd_rx: Receiver<MediaCmd>,
    event_tx: UnboundedSender<MediaControlEvent>,
) {
    // COM/WinRT must be initialized on this thread before souvlaki asks for
    // the SMTC interop factory. The guard balances CoUninitialize on exit.
    #[cfg(target_os = "windows")]
    let _com = com::ComInit::acquire();

    let mut controls = match create_platform_controls(hwnd) {
        Ok(controls) => controls,
        Err(reason) => {
            tracing::warn!(reason = %reason, "controles multimedia del sistema no disponibles");
            return;
        }
    };

    let callback_ctx = ctx;
    let callback_tx = event_tx;
    if let Err(err) = controls.attach(move |event: souvlaki::MediaControlEvent| {
        let Some(mapped) = map_souvlaki_event(event) else {
            return;
        };
        let _ = callback_tx.send(mapped);
        callback_ctx.request_repaint();
    }) {
        tracing::warn!(
            reason = %err,
            "no se pudieron adjuntar los controles multimedia del sistema"
        );
        // Best-effort rollback: attach enables buttons/properties before it
        // can fail, so detach (and the Drop impl) to leave the window's SMTC
        // in a clean disabled state.
        if let Err(detach_err) = controls.detach() {
            tracing::debug!(
                reason = %detach_err,
                "no se pudieron desadjuntar los controles multimedia tras fallar la suscripción"
            );
        }
        return;
    }

    // Prepare the neutral placeholder artwork before any command can arrive;
    // if the cache directory is unusable, continue with `None` (no panic) and
    // log a sanitized warning.
    let neutral_artwork = match prepare_neutral_artwork() {
        Ok(url) => Some(url),
        Err(err) => {
            tracing::warn!(
                reason = %err,
                "no se pudo preparar la portada neutra de los controles multimedia; se continuará sin miniatura de reemplazo"
            );
            None
        }
    };

    tracing::info!("controles multimedia del sistema iniciados");
    let mut backend = SouvlakiBackend { controls };
    run_command_loop(
        &mut backend,
        cmd_rx,
        neutral_artwork.as_deref(),
        CLEAR_RETRY_INTERVAL,
    );
    if let Err(err) = backend.controls.detach() {
        tracing::debug!(
            reason = %err,
            "no se pudieron desadjuntar los controles multimedia del sistema"
        );
    }
    tracing::info!("controles multimedia del sistema detenidos");
}

fn create_platform_controls(hwnd: Option<isize>) -> Result<souvlaki::MediaControls, String> {
    #[cfg(target_os = "windows")]
    if hwnd.is_none() {
        return Err("no se recibió el HWND de la ventana principal".to_owned());
    }
    let config = souvlaki::PlatformConfig {
        display_name: MEDIA_DISPLAY_NAME,
        dbus_name: MEDIA_DBUS_NAME,
        hwnd: hwnd.map(|raw| raw as *mut std::ffi::c_void),
    };
    souvlaki::MediaControls::new(config)
        .map_err(|err| format!("no se pudieron crear los controles multimedia: {err}"))
}

/// Maps OS media-control events onto the app's playback events. Unsupported
/// events (`SetPosition`, `SetVolume`, `SetShuffle`, `OpenUri`, `Raise`,
/// `Quit`) return `None` and are ignored.
pub fn map_souvlaki_event(event: souvlaki::MediaControlEvent) -> Option<MediaControlEvent> {
    use souvlaki::MediaControlEvent as S;
    match event {
        S::Play => Some(MediaControlEvent::Play),
        S::Pause => Some(MediaControlEvent::Pause),
        S::Toggle => Some(MediaControlEvent::Toggle),
        S::Next => Some(MediaControlEvent::Next),
        S::Previous => Some(MediaControlEvent::Previous),
        S::Stop => Some(MediaControlEvent::Stop),
        S::Seek(souvlaki::SeekDirection::Forward) => {
            Some(MediaControlEvent::SeekBy(DEFAULT_SEEK_STEP_SECS))
        }
        S::Seek(souvlaki::SeekDirection::Backward) => {
            Some(MediaControlEvent::SeekBy(-DEFAULT_SEEK_STEP_SECS))
        }
        S::SeekBy(direction, offset) => Some(MediaControlEvent::SeekBy(seek_offset_seconds(
            direction, offset,
        ))),
        _ => None,
    }
}

/// Converts an OS seek offset to signed whole seconds: rounds to the nearest
/// second, saturates before casting (never overflows for huge durations) and
/// clamps the magnitude to [`MAX_SEEK_OFFSET_SECS`].
fn seek_offset_seconds(direction: souvlaki::SeekDirection, offset: Duration) -> i64 {
    let rounded = offset.as_millis().saturating_add(500) / 1_000;
    let magnitude = rounded.min(MAX_SEEK_OFFSET_SECS as u128) as i64;
    match direction {
        souvlaki::SeekDirection::Forward => magnitude,
        souvlaki::SeekDirection::Backward => -magnitude,
    }
}

fn map_playback(state: MediaPlaybackState) -> souvlaki::MediaPlayback {
    match state {
        MediaPlaybackState::Playing => souvlaki::MediaPlayback::Playing { progress: None },
        MediaPlaybackState::Paused => souvlaki::MediaPlayback::Paused { progress: None },
        MediaPlaybackState::Stopped => souvlaki::MediaPlayback::Stopped,
    }
}

/// Resolves the artwork URL handed to the OS media controls for a track:
/// - a trusted TIDAL HTTPS URL (`covers::is_trusted_cover_url`: `tidal.com`
///   or `*.tidal.com`, no userinfo, no non-default port) is passed unchanged;
/// - missing or untrusted artwork (`http://`, foreign hosts, userinfo hijacks,
///   non-default ports, local files, garbage) is never handed to souvlaki and
///   falls back to the prepared neutral `file://` thumbnail so Windows replaces
///   the previous track's image;
/// - when no neutral file could be prepared, missing/untrusted artwork becomes
///   `None` (souvlaki then skips `SetThumbnail`).
fn resolve_cover_url(cover_url: Option<&str>, neutral_cover_url: Option<&str>) -> Option<String> {
    match cover_url {
        Some(url) if crate::covers::is_trusted_cover_url(url) => Some(url.to_owned()),
        _ => neutral_cover_url.map(str::to_owned),
    }
}

/// `file://` URL for a local path. souvlaki's Windows backend strips the
/// literal `file://` prefix and passes the remainder to `StorageFile`; the
/// rest of the platforms use the same URI form for local artwork.
fn file_url_for_path(path: &Path) -> String {
    format!("file://{}", path.display())
}

/// Writes the bundled neutral artwork into `dir` (creating it if needed,
/// refreshing a missing/corrupt copy atomically) and returns its `file://` URL.
fn prepare_neutral_artwork_in(dir: &Path) -> std::io::Result<String> {
    let path = dir.join(NEUTRAL_ARTWORK_FILE_NAME);
    let needs_write = match std::fs::read(&path) {
        Ok(existing) => existing != NEUTRAL_ARTWORK_BYTES,
        Err(_) => true,
    };
    if needs_write {
        std::fs::create_dir_all(dir)?;
        crate::config::atomic_write(&path, NEUTRAL_ARTWORK_BYTES)
            .map_err(|err| std::io::Error::other(format!("{err:#}")))?;
    }
    Ok(file_url_for_path(&path))
}

/// Prepares the neutral artwork in the app cache directory (`Paths::cache_dir`).
fn prepare_neutral_artwork() -> std::io::Result<String> {
    let dir: PathBuf = crate::config::Paths::detect().cache_dir;
    prepare_neutral_artwork_in(&dir)
}

/// Metadata used by [`MediaCmd::Clear`]: souvlaki 0.9 has no `clear` and skips
/// `None` fields on Windows (leaving old title/artist/album in the SMTC
/// overlay), so empty strings and the neutral `file://` thumbnail are sent
/// explicitly together with `Stopped`.
fn blank_metadata<'a>(neutral_cover_url: Option<&'a str>) -> souvlaki::MediaMetadata<'a> {
    souvlaki::MediaMetadata {
        title: Some(""),
        artist: Some(""),
        album: Some(""),
        cover_url: neutral_cover_url,
        duration: Some(Duration::ZERO),
    }
}

/// Backend abstraction over `souvlaki::MediaControls` so the command loop can
/// be unit-tested without touching real OS media controls.
trait MediaControlsBackend {
    fn set_metadata(&mut self, metadata: souvlaki::MediaMetadata<'_>) -> Result<(), String>;
    fn set_playback(&mut self, playback: souvlaki::MediaPlayback) -> Result<(), String>;
}

struct SouvlakiBackend {
    controls: souvlaki::MediaControls,
}

impl MediaControlsBackend for SouvlakiBackend {
    fn set_metadata(&mut self, metadata: souvlaki::MediaMetadata<'_>) -> Result<(), String> {
        self.controls
            .set_metadata(metadata)
            .map_err(|err| err.to_string())
    }

    fn set_playback(&mut self, playback: souvlaki::MediaPlayback) -> Result<(), String> {
        self.controls
            .set_playback(playback)
            .map_err(|err| err.to_string())
    }
}

/// Attempts both halves of a system-overlay withdrawal: stop playback and
/// clear the track details (empty title/artist/album + neutral thumbnail).
/// Both calls are always attempted even if the first fails, because a stop
/// error must not leave the old title/artist/album visible. Returns true only
/// when both succeeded. Errors are logged with their sanitized reason only.
fn clear_overlay<B: MediaControlsBackend>(
    backend: &mut B,
    neutral_cover_url: Option<&str>,
) -> bool {
    let stopped = match backend.set_playback(souvlaki::MediaPlayback::Stopped) {
        Ok(()) => true,
        Err(err) => {
            tracing::warn!(
                reason = %err,
                "no se pudo detener la reproducción en los controles multimedia del sistema"
            );
            false
        }
    };
    let cleared = match backend.set_metadata(blank_metadata(neutral_cover_url)) {
        Ok(()) => true,
        Err(err) => {
            tracing::warn!(
                reason = %err,
                "no se pudieron limpiar los detalles de la pista en los controles multimedia del sistema"
            );
            false
        }
    };
    stopped && cleared
}

/// Applies [`MediaCmd`]s in order until `Shutdown` arrives or the command
/// channel closes. Backend errors are logged (without metadata values) and
/// never panic or stop the loop.
///
/// Withdrawal reliability: `Clear` is not considered complete when queued. If
/// either the stop or the metadata clear is rejected by the platform, the
/// withdrawal stays pending and is retried every `clear_retry_interval` using
/// `recv_timeout` (so new commands and `Shutdown` are still handled promptly
/// and permanent failures never busy-spin). A successful `NowPlaying` replaces
/// the overlay contents and drops the pending withdrawal; a new failed
/// `NowPlaying` leaves it pending. On `Shutdown`/channel close a pending
/// withdrawal gets one final best-effort attempt before the thread exits.
fn run_command_loop<B: MediaControlsBackend>(
    backend: &mut B,
    cmd_rx: Receiver<MediaCmd>,
    neutral_cover_url: Option<&str>,
    clear_retry_interval: Duration,
) {
    let mut pending_clear = false;
    loop {
        let next = if pending_clear {
            cmd_rx.recv_timeout(clear_retry_interval)
        } else {
            cmd_rx.recv().map_err(|_| RecvTimeoutError::Disconnected)
        };
        let cmd = match next {
            Ok(cmd) => cmd,
            Err(RecvTimeoutError::Timeout) => {
                if clear_overlay(backend, neutral_cover_url) {
                    pending_clear = false;
                }
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => break,
        };
        match cmd {
            MediaCmd::NowPlaying {
                title,
                artist,
                album,
                cover_url,
                duration,
            } => {
                let resolved_cover = resolve_cover_url(cover_url.as_deref(), neutral_cover_url);
                let metadata = souvlaki::MediaMetadata {
                    // None text fields are sent as empty strings so a track
                    // without a title/artist/album never keeps stale SMTC text.
                    title: Some(title.as_deref().unwrap_or("")),
                    artist: Some(artist.as_deref().unwrap_or("")),
                    album: Some(album.as_deref().unwrap_or("")),
                    cover_url: resolved_cover.as_deref(),
                    duration,
                };
                match backend.set_metadata(metadata) {
                    Ok(()) => {
                        // A new valid track replaces the overlay contents, so a
                        // pending withdrawal no longer needs to blank them.
                        pending_clear = false;
                    }
                    Err(err) => {
                        tracing::warn!(
                            reason = %err,
                            "no se pudo actualizar la metadata de los controles multimedia del sistema"
                        );
                    }
                }
            }
            MediaCmd::Playback(state) => {
                if let Err(err) = backend.set_playback(map_playback(state)) {
                    tracing::warn!(
                        reason = %err,
                        "no se pudo actualizar el estado de reproducción en los controles multimedia del sistema"
                    );
                }
            }
            MediaCmd::Clear => {
                pending_clear = true;
                if clear_overlay(backend, neutral_cover_url) {
                    pending_clear = false;
                }
            }
            MediaCmd::Shutdown => break,
        }
    }
    if pending_clear {
        // Teardown: one last best-effort attempt even if the platform kept
        // rejecting the withdrawal while the channel was alive.
        let _ = clear_overlay(backend, neutral_cover_url);
    }
}

/// Minimal COM/WinRT initialization for the dedicated media thread.
///
/// `souvlaki::MediaControls::new` activates the SMTC interop factory through
/// WinRT, which requires the calling thread to be in a COM apartment. eframe's
/// UI thread is initialized by winit, but a freshly spawned `std::thread` is
/// not, so the media thread calls `CoInitializeEx(COINIT_MULTITHREADED)`
/// before creating controls and `CoUninitialize` when the thread exits.
#[cfg(target_os = "windows")]
mod com {
    use core::ffi::c_void;

    #[link(name = "ole32")]
    unsafe extern "system" {
        fn CoInitializeEx(pv_reserved: *mut c_void, co_init: u32) -> i32;
        fn CoUninitialize();
    }

    const COINIT_MULTITHREADED: u32 = 0x0;
    const S_OK: i32 = 0;
    const S_FALSE: i32 = 1;

    pub(super) struct ComInit {
        uninitialize: bool,
    }

    impl ComInit {
        pub(super) fn acquire() -> Self {
            // SAFETY: plain Win32 COM initialization on the current thread.
            let hr = unsafe { CoInitializeEx(core::ptr::null_mut(), COINIT_MULTITHREADED) };
            Self {
                // RPC_E_CHANGED_MODE (already initialized differently) must
                // NOT be balanced with CoUninitialize; S_OK/S_FALSE must.
                uninitialize: hr == S_OK || hr == S_FALSE,
            }
        }
    }

    impl Drop for ComInit {
        fn drop(&mut self) {
            if self.uninitialize {
                // SAFETY: balances the successful CoInitializeEx above.
                unsafe { CoUninitialize() };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    use souvlaki::{
        MediaControlEvent as SouvlakiEvent, MediaMetadata, MediaPosition, SeekDirection,
    };

    #[test]
    fn media_event_mapping_maps_souvlaki_variants() {
        assert_eq!(
            map_souvlaki_event(SouvlakiEvent::Play),
            Some(MediaControlEvent::Play)
        );
        assert_eq!(
            map_souvlaki_event(SouvlakiEvent::Pause),
            Some(MediaControlEvent::Pause)
        );
        assert_eq!(
            map_souvlaki_event(SouvlakiEvent::Toggle),
            Some(MediaControlEvent::Toggle)
        );
        assert_eq!(
            map_souvlaki_event(SouvlakiEvent::Next),
            Some(MediaControlEvent::Next)
        );
        assert_eq!(
            map_souvlaki_event(SouvlakiEvent::Previous),
            Some(MediaControlEvent::Previous)
        );
        assert_eq!(
            map_souvlaki_event(SouvlakiEvent::Stop),
            Some(MediaControlEvent::Stop)
        );

        // SeekBy: signed seconds, rounded to the nearest second and clamped.
        assert_eq!(
            map_souvlaki_event(SouvlakiEvent::SeekBy(
                SeekDirection::Forward,
                Duration::from_secs(15)
            )),
            Some(MediaControlEvent::SeekBy(15))
        );
        assert_eq!(
            map_souvlaki_event(SouvlakiEvent::SeekBy(
                SeekDirection::Backward,
                Duration::from_secs(15)
            )),
            Some(MediaControlEvent::SeekBy(-15))
        );
        assert_eq!(
            map_souvlaki_event(SouvlakiEvent::SeekBy(
                SeekDirection::Forward,
                Duration::from_millis(2500)
            )),
            Some(MediaControlEvent::SeekBy(3))
        );
        assert_eq!(
            map_souvlaki_event(SouvlakiEvent::SeekBy(
                SeekDirection::Backward,
                Duration::from_millis(400)
            )),
            Some(MediaControlEvent::SeekBy(0))
        );
        assert_eq!(
            map_souvlaki_event(SouvlakiEvent::SeekBy(SeekDirection::Forward, Duration::MAX)),
            Some(MediaControlEvent::SeekBy(MAX_SEEK_OFFSET_SECS))
        );
        assert_eq!(
            map_souvlaki_event(SouvlakiEvent::SeekBy(
                SeekDirection::Backward,
                Duration::MAX
            )),
            Some(MediaControlEvent::SeekBy(-MAX_SEEK_OFFSET_SECS))
        );

        // Windows FastForward/Rewind buttons arrive as `Seek` without an
        // offset: use a fixed 10 s step.
        assert_eq!(
            map_souvlaki_event(SouvlakiEvent::Seek(SeekDirection::Forward)),
            Some(MediaControlEvent::SeekBy(10))
        );
        assert_eq!(
            map_souvlaki_event(SouvlakiEvent::Seek(SeekDirection::Backward)),
            Some(MediaControlEvent::SeekBy(-10))
        );

        // Unsupported OS events are ignored.
        assert_eq!(
            map_souvlaki_event(SouvlakiEvent::SetPosition(MediaPosition(
                Duration::from_secs(5)
            ))),
            None
        );
        assert_eq!(map_souvlaki_event(SouvlakiEvent::SetVolume(0.5)), None);
        assert_eq!(map_souvlaki_event(SouvlakiEvent::SetShuffle(true)), None);
        assert_eq!(
            map_souvlaki_event(SouvlakiEvent::OpenUri(
                "https://example.test/track".to_owned()
            )),
            None
        );
        assert_eq!(map_souvlaki_event(SouvlakiEvent::Raise), None);
        assert_eq!(map_souvlaki_event(SouvlakiEvent::Quit), None);
    }

    const TEST_NEUTRAL: &str = "file://C:/tidal-desktop/media-placeholder.png";
    const TEST_TRUSTED_COVER: &str = "https://resources.tidal.com/images/ab/cd/ef/640x640.jpg";
    const FAST_RETRY: Duration = Duration::from_millis(10);

    #[derive(Debug, PartialEq)]
    enum FakeCall {
        Metadata {
            title: Option<String>,
            artist: Option<String>,
            album: Option<String>,
            cover_url: Option<String>,
            duration: Option<Duration>,
        },
        Playback(&'static str),
    }

    #[derive(Default)]
    struct FakeBackend {
        calls: Vec<FakeCall>,
        /// Permanently reject every metadata call.
        fail_metadata: bool,
        /// Permanently reject every playback call.
        fail_playback: bool,
        /// Reject the next N metadata calls, then succeed.
        fail_metadata_next: usize,
        /// Reject the next N playback calls, then succeed.
        fail_playback_next: usize,
        metadata_attempts: usize,
        playback_attempts: usize,
    }

    impl MediaControlsBackend for FakeBackend {
        fn set_metadata(&mut self, metadata: MediaMetadata<'_>) -> Result<(), String> {
            self.metadata_attempts += 1;
            if self.fail_metadata || self.fail_metadata_next > 0 {
                if self.fail_metadata_next > 0 {
                    self.fail_metadata_next -= 1;
                }
                return Err("metadata rejected".to_owned());
            }
            self.calls.push(FakeCall::Metadata {
                title: metadata.title.map(str::to_owned),
                artist: metadata.artist.map(str::to_owned),
                album: metadata.album.map(str::to_owned),
                cover_url: metadata.cover_url.map(str::to_owned),
                duration: metadata.duration,
            });
            Ok(())
        }

        fn set_playback(&mut self, playback: souvlaki::MediaPlayback) -> Result<(), String> {
            self.playback_attempts += 1;
            if self.fail_playback || self.fail_playback_next > 0 {
                if self.fail_playback_next > 0 {
                    self.fail_playback_next -= 1;
                }
                return Err("playback rejected".to_owned());
            }
            let label = match playback {
                souvlaki::MediaPlayback::Playing { .. } => "playing",
                souvlaki::MediaPlayback::Paused { .. } => "paused",
                souvlaki::MediaPlayback::Stopped => "stopped",
            };
            self.calls.push(FakeCall::Playback(label));
            Ok(())
        }
    }

    fn metadata_call(
        title: Option<&str>,
        artist: Option<&str>,
        album: Option<&str>,
        cover_url: Option<&str>,
        duration: Option<Duration>,
    ) -> FakeCall {
        FakeCall::Metadata {
            title: title.map(str::to_owned),
            artist: artist.map(str::to_owned),
            album: album.map(str::to_owned),
            cover_url: cover_url.map(str::to_owned),
            duration,
        }
    }

    fn blank_call(cover_url: Option<&str>) -> FakeCall {
        metadata_call(
            Some(""),
            Some(""),
            Some(""),
            cover_url,
            Some(Duration::ZERO),
        )
    }

    fn now_playing(title: &str, cover_url: Option<&str>) -> MediaCmd {
        MediaCmd::NowPlaying {
            title: Some(title.to_owned()),
            artist: Some("Band".to_owned()),
            album: Some("Record".to_owned()),
            cover_url: cover_url.map(str::to_owned),
            duration: Some(Duration::from_secs(180)),
        }
    }

    #[test]
    fn cover_url_policy_accepts_only_trusted_tidal_https_and_falls_back_to_neutral() {
        let neutral = Some(TEST_NEUTRAL);
        for trusted in [
            TEST_TRUSTED_COVER,
            "https://tidal.com/art.jpg",
            "https://cdn.tidal.com/art.jpg?token=x",
        ] {
            assert_eq!(
                resolve_cover_url(Some(trusted), neutral).as_deref(),
                Some(trusted),
                "{trusted}"
            );
        }
        for rejected in [
            "http://resources.tidal.com/images/ab/cd/ef/640x640.jpg",
            "http://evil.example/cover.jpg",
            "https://evil.example/cover.jpg",
            "https://resources.tidal.com@evil.example/cover.jpg",
            "https://user:pass@resources.tidal.com/cover.jpg",
            "https://resources.tidal.com:8443/cover.jpg",
            "https://tidal.com.evil.example/cover.jpg",
            "https://evil-tidal.com/cover.jpg",
            "file:///C:/Windows/System32/secret.png",
            "not a url",
        ] {
            assert_eq!(
                resolve_cover_url(Some(rejected), neutral).as_deref(),
                Some(TEST_NEUTRAL),
                "untrusted artwork must be replaced with the neutral thumbnail: {rejected}"
            );
            assert_eq!(
                resolve_cover_url(Some(rejected), None),
                None,
                "without a prepared neutral file, untrusted artwork is never handed to souvlaki: {rejected}"
            );
        }
        assert_eq!(
            resolve_cover_url(None, neutral).as_deref(),
            Some(TEST_NEUTRAL)
        );
        assert_eq!(resolve_cover_url(None, None), None);
    }

    #[test]
    fn blank_metadata_uses_neutral_cover_url() {
        let blank = blank_metadata(Some(TEST_NEUTRAL));
        assert_eq!(blank.title, Some(""));
        assert_eq!(blank.artist, Some(""));
        assert_eq!(blank.album, Some(""));
        assert_eq!(blank.cover_url, Some(TEST_NEUTRAL));
        assert_eq!(blank.duration, Some(Duration::ZERO));
        assert_eq!(blank_metadata(None).cover_url, None);
    }

    #[test]
    fn neutral_artwork_is_prepared_as_existing_file_url() {
        let dir = tempfile::tempdir().unwrap();
        let url = prepare_neutral_artwork_in(dir.path()).expect("placeholder prepared");
        let raw_path = url
            .strip_prefix("file://")
            .expect("neutral artwork must use a file:// URL for souvlaki");
        let path = std::path::PathBuf::from(raw_path);
        assert_eq!(path, dir.path().join(NEUTRAL_ARTWORK_FILE_NAME));
        assert!(
            path.is_file(),
            "placeholder file must exist before commands"
        );
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(bytes, NEUTRAL_ARTWORK_BYTES);
        assert!(
            bytes.starts_with(&[0x89, b'P', b'N', b'G']),
            "embedded neutral artwork must be a PNG"
        );

        // A corrupt/partial file is refreshed; a repeated call is idempotent.
        std::fs::write(&path, b"corrupt").unwrap();
        let second = prepare_neutral_artwork_in(dir.path()).expect("placeholder refreshed");
        assert_eq!(second, url);
        assert_eq!(std::fs::read(&path).unwrap(), NEUTRAL_ARTWORK_BYTES);
    }

    #[test]
    fn command_loop_applies_metadata_playback_clear_and_exits_on_shutdown() {
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(MediaCmd::NowPlaying {
            title: Some("Song".to_owned()),
            artist: Some("Band".to_owned()),
            album: Some("Record".to_owned()),
            cover_url: Some(TEST_TRUSTED_COVER.to_owned()),
            duration: Some(Duration::from_secs(180)),
        })
        .unwrap();
        tx.send(MediaCmd::Playback(MediaPlaybackState::Playing))
            .unwrap();
        tx.send(MediaCmd::Playback(MediaPlaybackState::Paused))
            .unwrap();
        tx.send(MediaCmd::Playback(MediaPlaybackState::Stopped))
            .unwrap();
        tx.send(MediaCmd::Clear).unwrap();
        tx.send(MediaCmd::Shutdown).unwrap();
        // Must never be processed after Shutdown.
        tx.send(MediaCmd::Playback(MediaPlaybackState::Playing))
            .unwrap();

        let mut backend = FakeBackend::default();
        run_command_loop(&mut backend, rx, Some(TEST_NEUTRAL), FAST_RETRY);

        assert_eq!(
            backend.calls,
            vec![
                metadata_call(
                    Some("Song"),
                    Some("Band"),
                    Some("Record"),
                    Some(TEST_TRUSTED_COVER),
                    Some(Duration::from_secs(180))
                ),
                FakeCall::Playback("playing"),
                FakeCall::Playback("paused"),
                FakeCall::Playback("stopped"),
                FakeCall::Playback("stopped"),
                blank_call(Some(TEST_NEUTRAL)),
            ]
        );
        assert_eq!(
            backend.metadata_attempts, 2,
            "Clear must not be retried after success"
        );
        assert_eq!(backend.playback_attempts, 4);
    }

    #[test]
    fn command_loop_exits_when_command_channel_closes() {
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(MediaCmd::Playback(MediaPlaybackState::Paused))
            .unwrap();
        drop(tx);

        let mut backend = FakeBackend::default();
        run_command_loop(&mut backend, rx, Some(TEST_NEUTRAL), FAST_RETRY);

        assert_eq!(backend.calls, vec![FakeCall::Playback("paused")]);
    }

    #[test]
    fn command_loop_survives_backend_errors_and_keeps_processing() {
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(MediaCmd::NowPlaying {
            title: Some("Song".to_owned()),
            artist: None,
            album: None,
            cover_url: None,
            duration: None,
        })
        .unwrap();
        tx.send(MediaCmd::Playback(MediaPlaybackState::Playing))
            .unwrap();
        tx.send(MediaCmd::Clear).unwrap();
        tx.send(MediaCmd::Shutdown).unwrap();

        let mut backend = FakeBackend {
            fail_metadata: true,
            ..Default::default()
        };
        run_command_loop(&mut backend, rx, Some(TEST_NEUTRAL), FAST_RETRY);

        // Failed metadata calls are logged and skipped; playback updates for
        // every following command are still applied. The failed Clear stays
        // pending and gets one best-effort teardown attempt on Shutdown.
        assert_eq!(
            backend.calls,
            vec![
                FakeCall::Playback("playing"),
                FakeCall::Playback("stopped"),
                FakeCall::Playback("stopped"),
            ]
        );
        assert_eq!(backend.metadata_attempts, 3);
        assert_eq!(backend.playback_attempts, 3);
    }

    #[test]
    fn command_loop_applies_trusted_cover_and_neutral_thumbnail_when_missing_or_untrusted() {
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(now_playing("No art", None)).unwrap();
        tx.send(now_playing("Trusted art", Some(TEST_TRUSTED_COVER)))
            .unwrap();
        tx.send(now_playing(
            "Plain http",
            Some("http://evil.example/cover.jpg"),
        ))
        .unwrap();
        tx.send(now_playing(
            "Userinfo hijack",
            Some("https://resources.tidal.com@evil.example/cover.jpg"),
        ))
        .unwrap();
        tx.send(MediaCmd::Clear).unwrap();
        tx.send(MediaCmd::Shutdown).unwrap();

        let mut backend = FakeBackend::default();
        run_command_loop(&mut backend, rx, Some(TEST_NEUTRAL), FAST_RETRY);

        let covers: Vec<Option<String>> = backend
            .calls
            .iter()
            .filter_map(|call| match call {
                FakeCall::Metadata { cover_url, .. } => Some(cover_url.clone()),
                FakeCall::Playback(_) => None,
            })
            .collect();
        assert_eq!(
            covers,
            vec![
                Some(TEST_NEUTRAL.to_owned()),
                Some(TEST_TRUSTED_COVER.to_owned()),
                Some(TEST_NEUTRAL.to_owned()),
                Some(TEST_NEUTRAL.to_owned()),
                Some(TEST_NEUTRAL.to_owned()),
            ],
            "missing/untrusted art and Clear must send the neutral file:// thumbnail; trusted art passes unchanged"
        );
        let debug = format!("{:?}", backend.calls);
        assert!(
            !debug.contains("evil.example"),
            "untrusted URL leaked to souvlaki: {debug}"
        );

        // Without a prepared neutral file, missing/untrusted art is sent as
        // None (never as the untrusted URL).
        let (tx2, rx2) = std::sync::mpsc::channel();
        tx2.send(now_playing("No art", None)).unwrap();
        tx2.send(now_playing("Evil", Some("http://evil.example/cover.jpg")))
            .unwrap();
        tx2.send(MediaCmd::Shutdown).unwrap();
        let mut backend2 = FakeBackend::default();
        run_command_loop(&mut backend2, rx2, None, FAST_RETRY);
        let covers2: Vec<Option<String>> = backend2
            .calls
            .iter()
            .filter_map(|call| match call {
                FakeCall::Metadata { cover_url, .. } => Some(cover_url.clone()),
                FakeCall::Playback(_) => None,
            })
            .collect();
        assert_eq!(covers2, vec![None, None]);
    }

    #[test]
    fn clear_sends_metadata_even_when_stop_fails_and_completes_on_retry() {
        // Pre-queued: Clear (stop fails, metadata succeeds) -> unrelated
        // Playback command -> Shutdown triggers the pending best-effort clear.
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(MediaCmd::Clear).unwrap();
        tx.send(MediaCmd::Playback(MediaPlaybackState::Playing))
            .unwrap();
        tx.send(MediaCmd::Shutdown).unwrap();

        let mut backend = FakeBackend {
            fail_playback_next: 1,
            ..Default::default()
        };
        run_command_loop(&mut backend, rx, Some(TEST_NEUTRAL), FAST_RETRY);

        assert_eq!(
            backend.calls,
            vec![
                // Metadata is attempted although the stop call failed.
                blank_call(Some(TEST_NEUTRAL)),
                FakeCall::Playback("playing"),
                // Teardown retry finishes the pending withdrawal.
                FakeCall::Playback("stopped"),
                blank_call(Some(TEST_NEUTRAL)),
            ]
        );
        assert_eq!(backend.playback_attempts, 3);
        assert_eq!(backend.metadata_attempts, 2);
    }

    #[test]
    fn clear_retries_stop_until_both_halves_succeed_without_extra_retries() {
        let (tx, rx) = std::sync::mpsc::channel();
        let producer = std::thread::spawn(move || {
            tx.send(MediaCmd::Clear).unwrap();
            // Let the retry timer tick until both halves succeed, then prove
            // no further retries happen while idle.
            std::thread::sleep(Duration::from_millis(200));
            tx.send(MediaCmd::Playback(MediaPlaybackState::Playing))
                .unwrap();
            std::thread::sleep(Duration::from_millis(40));
            tx.send(MediaCmd::Shutdown).unwrap();
        });
        let mut backend = FakeBackend {
            fail_playback_next: 2,
            ..Default::default()
        };
        run_command_loop(&mut backend, rx, Some(TEST_NEUTRAL), FAST_RETRY);
        producer.join().unwrap();

        // Attempt 1: stop fails, metadata sent. Attempt 2: stop fails,
        // metadata sent. Attempt 3: both succeed -> pending cleared. Then only
        // the marker Playback(Playing) arrives: no extra clear retries.
        assert_eq!(
            backend.calls,
            vec![
                blank_call(Some(TEST_NEUTRAL)),
                blank_call(Some(TEST_NEUTRAL)),
                FakeCall::Playback("stopped"),
                blank_call(Some(TEST_NEUTRAL)),
                FakeCall::Playback("playing"),
            ]
        );
        assert_eq!(backend.playback_attempts, 4);
        assert_eq!(backend.metadata_attempts, 3);
    }

    #[test]
    fn clear_retries_metadata_until_both_halves_succeed() {
        let (tx, rx) = std::sync::mpsc::channel();
        let producer = std::thread::spawn(move || {
            tx.send(MediaCmd::Clear).unwrap();
            std::thread::sleep(Duration::from_millis(200));
            tx.send(MediaCmd::Shutdown).unwrap();
        });
        let mut backend = FakeBackend {
            fail_metadata_next: 2,
            ..Default::default()
        };
        run_command_loop(&mut backend, rx, Some(TEST_NEUTRAL), FAST_RETRY);
        producer.join().unwrap();

        assert_eq!(
            backend.calls,
            vec![
                FakeCall::Playback("stopped"),
                FakeCall::Playback("stopped"),
                FakeCall::Playback("stopped"),
                blank_call(Some(TEST_NEUTRAL)),
            ]
        );
        assert_eq!(backend.metadata_attempts, 3);
        assert_eq!(backend.playback_attempts, 3);
    }

    #[test]
    fn clear_pending_is_replaced_by_new_now_playing_without_retries() {
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(MediaCmd::Clear).unwrap();
        tx.send(now_playing("New track", Some(TEST_TRUSTED_COVER)))
            .unwrap();
        tx.send(MediaCmd::Shutdown).unwrap();

        // The Clear metadata call fails once; the following NowPlaying
        // succeeds and replaces the overlay contents, so the pending clear is
        // dropped and Shutdown performs no teardown retry.
        let mut backend = FakeBackend {
            fail_metadata_next: 1,
            ..Default::default()
        };
        run_command_loop(&mut backend, rx, Some(TEST_NEUTRAL), FAST_RETRY);

        assert_eq!(
            backend.calls,
            vec![
                FakeCall::Playback("stopped"),
                metadata_call(
                    Some("New track"),
                    Some("Band"),
                    Some("Record"),
                    Some(TEST_TRUSTED_COVER),
                    Some(Duration::from_secs(180))
                ),
            ]
        );
        assert_eq!(backend.metadata_attempts, 2);
        assert_eq!(backend.playback_attempts, 1);
    }

    #[test]
    fn pending_clear_teardown_runs_when_command_channel_closes() {
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(MediaCmd::Clear).unwrap();
        drop(tx);

        let mut backend = FakeBackend {
            fail_playback_next: 1,
            ..Default::default()
        };
        run_command_loop(&mut backend, rx, Some(TEST_NEUTRAL), FAST_RETRY);

        assert_eq!(
            backend.calls,
            vec![
                blank_call(Some(TEST_NEUTRAL)),
                FakeCall::Playback("stopped"),
                blank_call(Some(TEST_NEUTRAL)),
            ]
        );
        assert_eq!(backend.playback_attempts, 2);
        assert_eq!(backend.metadata_attempts, 2);
    }

    #[test]
    fn permanent_clear_failures_retry_at_interval_and_shutdown_promptly() {
        let (tx, rx) = std::sync::mpsc::channel();
        let producer = std::thread::spawn(move || {
            tx.send(MediaCmd::Clear).unwrap();
            std::thread::sleep(Duration::from_millis(120));
            tx.send(MediaCmd::Shutdown).unwrap();
        });
        let mut backend = FakeBackend {
            fail_playback: true,
            fail_metadata: true,
            ..Default::default()
        };
        let started = std::time::Instant::now();
        run_command_loop(&mut backend, rx, Some(TEST_NEUTRAL), FAST_RETRY);
        let elapsed = started.elapsed();
        producer.join().unwrap();

        assert!(backend.calls.is_empty(), "every call failed");
        // One initial attempt + at least two interval retries + one teardown
        // attempt, but far from a busy spin during the 120 ms window.
        assert_eq!(backend.playback_attempts, backend.metadata_attempts);
        assert!(
            backend.playback_attempts >= 4 && backend.playback_attempts <= 40,
            "unexpected retry count {} in {elapsed:?}",
            backend.playback_attempts
        );
        assert!(
            elapsed < Duration::from_millis(800),
            "Shutdown must interrupt the retry wait promptly: {elapsed:?}"
        );
    }

    #[test]
    fn playback_mapping_maps_playing_paused_and_stopped() {
        assert_eq!(
            map_playback(MediaPlaybackState::Playing),
            souvlaki::MediaPlayback::Playing { progress: None }
        );
        assert_eq!(
            map_playback(MediaPlaybackState::Paused),
            souvlaki::MediaPlayback::Paused { progress: None }
        );
        assert_eq!(
            map_playback(MediaPlaybackState::Stopped),
            souvlaki::MediaPlayback::Stopped
        );
    }
}
