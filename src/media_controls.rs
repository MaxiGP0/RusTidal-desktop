//! Windows System Media Transport Controls (SMTC) and OS media-key bridge.
//!
//! Production spawns one dedicated thread that owns `souvlaki::MediaControls`
//! (created for the main window HWND), applies [`MediaCmd`] updates on a std
//! channel and forwards OS media events back to the egui app through a tokio
//! unbounded channel. Unit tests exercise the pure mapping and the command
//! loop with an in-memory fake backend; no real OS media controls are created.

use std::sync::mpsc::{Receiver, Sender};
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

    tracing::info!("controles multimedia del sistema iniciados");
    let mut backend = SouvlakiBackend { controls };
    run_command_loop(&mut backend, cmd_rx);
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

/// Blank metadata used by [`MediaCmd::Clear`]: souvlaki 0.9 has no `clear`,
/// and `MediaMetadata::default()` skips all fields on Windows (leaving the old
/// title/artist/album in the SMTC overlay), so empty strings are sent
/// explicitly together with `Stopped`.
fn blank_metadata() -> souvlaki::MediaMetadata<'static> {
    souvlaki::MediaMetadata {
        title: Some(""),
        artist: Some(""),
        album: Some(""),
        cover_url: None,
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

fn apply_clear<B: MediaControlsBackend>(backend: &mut B) -> Result<(), String> {
    backend.set_playback(souvlaki::MediaPlayback::Stopped)?;
    backend.set_metadata(blank_metadata())
}

/// Applies [`MediaCmd`]s in order until `Shutdown` arrives or the command
/// channel closes. Backend errors are logged (without metadata values) and
/// never panic or stop the loop.
fn run_command_loop<B: MediaControlsBackend>(backend: &mut B, cmd_rx: Receiver<MediaCmd>) {
    while let Ok(cmd) = cmd_rx.recv() {
        match cmd {
            MediaCmd::NowPlaying {
                title,
                artist,
                album,
                cover_url,
                duration,
            } => {
                let metadata = souvlaki::MediaMetadata {
                    title: title.as_deref(),
                    artist: artist.as_deref(),
                    album: album.as_deref(),
                    cover_url: cover_url.as_deref(),
                    duration,
                };
                if let Err(err) = backend.set_metadata(metadata) {
                    tracing::warn!(
                        reason = %err,
                        "no se pudo actualizar la metadata de los controles multimedia del sistema"
                    );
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
                if let Err(err) = apply_clear(backend) {
                    tracing::warn!(
                        reason = %err,
                        "no se pudieron limpiar los controles multimedia del sistema"
                    );
                }
            }
            MediaCmd::Shutdown => break,
        }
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
        fail_metadata: bool,
    }

    impl MediaControlsBackend for FakeBackend {
        fn set_metadata(&mut self, metadata: MediaMetadata<'_>) -> Result<(), String> {
            if self.fail_metadata {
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

    #[test]
    fn command_loop_applies_metadata_playback_clear_and_exits_on_shutdown() {
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(MediaCmd::NowPlaying {
            title: Some("Song".to_owned()),
            artist: Some("Band".to_owned()),
            album: Some("Record".to_owned()),
            cover_url: Some("https://example.test/640.jpg".to_owned()),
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
        run_command_loop(&mut backend, rx);

        assert_eq!(
            backend.calls,
            vec![
                metadata_call(
                    Some("Song"),
                    Some("Band"),
                    Some("Record"),
                    Some("https://example.test/640.jpg"),
                    Some(Duration::from_secs(180))
                ),
                FakeCall::Playback("playing"),
                FakeCall::Playback("paused"),
                FakeCall::Playback("stopped"),
                FakeCall::Playback("stopped"),
                metadata_call(Some(""), Some(""), Some(""), None, Some(Duration::ZERO)),
            ]
        );
    }

    #[test]
    fn command_loop_exits_when_command_channel_closes() {
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(MediaCmd::Playback(MediaPlaybackState::Paused))
            .unwrap();
        drop(tx);

        let mut backend = FakeBackend::default();
        run_command_loop(&mut backend, rx);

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
            calls: Vec::new(),
            fail_metadata: true,
        };
        run_command_loop(&mut backend, rx);

        // Failed metadata calls are logged and skipped; playback updates for
        // every following command are still applied.
        assert_eq!(
            backend.calls,
            vec![FakeCall::Playback("playing"), FakeCall::Playback("stopped"),]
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
