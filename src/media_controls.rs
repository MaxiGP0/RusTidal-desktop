//! OS media controls and media-key bridge for Windows, Linux and macOS.
//!
//! Production spawns one dedicated thread that owns `souvlaki::MediaControls`:
//! Windows SMTC (on an STA thread with its own hidden top-level window and a
//! Win32 message pump, so button/media-key events are delivered even when the
//! app window is in the background), Linux MPRIS on the session D-Bus
//! (souvlaki built with the pure-Rust `use_zbus` feature) and the macOS
//! platform backend. The thread applies [`MediaCmd`] updates on a std channel
//! and forwards OS media events back to the egui app through a tokio unbounded
//! channel. Unit tests exercise the pure mapping and the command loop with an
//! in-memory fake backend; no real OS media controls are created.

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

/// Spawns the dedicated OS media-controls thread and returns the command
/// sender for the app plus the receiver of mapped OS media events.
///
/// The thread creates the platform `souvlaki::MediaControls`: on Windows an
/// STA thread with its own hidden top-level window and Win32 message pump (SMTC
/// event callbacks require a message loop owned by the controls thread; the
/// app's main window handle is not used), on Linux MPRIS via `zbus` on the
/// session D-Bus, or the macOS platform backend. It attaches the event callback
/// (which maps events, forwards them on the tokio channel and calls
/// `ctx.request_repaint()`). Any failure to create or attach the platform
/// controls is logged as a warning and ends the thread gracefully; the
/// returned sender stays usable (sends fail and are ignored by the app) and
/// the event receiver closes.
pub fn spawn_media_controls(
    ctx: egui::Context,
) -> (Sender<MediaCmd>, UnboundedReceiver<MediaControlEvent>) {
    let (cmd_tx, cmd_rx) = std::sync::mpsc::channel();
    let (event_tx, event_rx) = unbounded_channel();
    let spawn_result = std::thread::Builder::new()
        .name("tidal-media-controls".to_owned())
        .spawn(move || run_media_thread(ctx, cmd_rx, event_tx));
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
    cmd_rx: Receiver<MediaCmd>,
    event_tx: UnboundedSender<MediaControlEvent>,
) {
    // COM/WinRT must be initialized on this thread before souvlaki asks for
    // the SMTC interop factory. The STA apartment plus the hidden window's
    // message pump below let SMTC deliver ButtonPressed/media-key callbacks on
    // this thread. The guard balances CoUninitialize on exit.
    #[cfg(target_os = "windows")]
    let _com = com::ComInit::acquire();

    // SMTC needs a top-level window owned by this thread, and its callbacks
    // need this thread to pump Windows messages. The hidden window belongs to
    // the media thread (never the app's UI thread), so callbacks keep working
    // regardless of main-window focus or state.
    #[cfg(target_os = "windows")]
    let hidden_window = match HiddenWindow::create() {
        Ok(window) => Some(window),
        Err(reason) => {
            tracing::warn!(reason = %reason, "controles multimedia del sistema no disponibles");
            return;
        }
    };
    #[cfg(target_os = "windows")]
    let hwnd = hidden_window.as_ref().map(HiddenWindow::raw);
    #[cfg(not(target_os = "windows"))]
    let hwnd: Option<isize> = None;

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
    let neutral_artwork = match prepare_neutral_artwork_url() {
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
    let mut backend = SouvlakiBackend {
        controls,
        #[cfg(all(unix, not(target_os = "macos")))]
        terminal_error: false,
    };
    #[cfg(target_os = "windows")]
    run_command_loop_with_wait(
        &mut backend,
        cmd_rx,
        neutral_artwork.as_deref(),
        CLEAR_RETRY_INTERVAL,
        wait_pumping_windows_messages,
    );
    #[cfg(not(target_os = "windows"))]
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
        return Err("no hay una ventana oculta válida para SMTC".to_owned());
    }
    let config = souvlaki::PlatformConfig {
        display_name: MEDIA_DISPLAY_NAME,
        dbus_name: MEDIA_DBUS_NAME,
        hwnd: hwnd.map(|raw| raw as *mut std::ffi::c_void),
    };
    souvlaki::MediaControls::new(config)
        .map_err(|err| format!("no se pudieron crear los controles multimedia: {err}"))
}

/// Hidden top-level window owned by the Windows media-controls thread. SMTC
/// requires a top-level window from the calling process; creating it on the
/// media thread (instead of reusing eframe's UI-thread window) keeps the
/// controls and their message loop together.
#[cfg(target_os = "windows")]
struct HiddenWindow {
    hwnd: windows::Win32::Foundation::HWND,
}

#[cfg(target_os = "windows")]
impl HiddenWindow {
    fn create() -> Result<Self, String> {
        use windows::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, WINDOW_EX_STYLE, WINDOW_STYLE,
        };
        use windows::core::w;

        // SAFETY: plain Win32 window creation with the built-in STATIC class;
        // the window is never shown and is destroyed in `Drop`.
        unsafe {
            let instance = GetModuleHandleW(None).map_err(|err| {
                format!(
                    "no se pudo obtener el módulo para la ventana de controles multimedia: {err}"
                )
            })?;
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                w!("Tidal Desktop Media Controls"),
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                None,
                None,
                Some(instance.into()),
                None,
            )
            .map_err(|err| {
                format!("no se pudo crear la ventana oculta de controles multimedia: {err}")
            })?;
            Ok(Self { hwnd })
        }
    }

    fn raw(&self) -> isize {
        self.hwnd.0 as isize
    }
}

#[cfg(target_os = "windows")]
impl Drop for HiddenWindow {
    fn drop(&mut self) {
        // SAFETY: `hwnd` was created by `HiddenWindow::create` on this thread.
        unsafe {
            let _ = windows::Win32::UI::WindowsAndMessaging::DestroyWindow(self.hwnd);
        }
    }
}

/// Dispatches every Win32 message currently queued for the media thread
/// (including SMTC invocation callbacks delivered through its window).
#[cfg(target_os = "windows")]
fn pump_windows_messages() {
    use windows::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, TranslateMessage,
    };

    // SAFETY: standard non-blocking Win32 message pump on this thread.
    unsafe {
        let mut msg: MSG = std::mem::zeroed();
        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

/// Windows command wait: pumps the Win32 message queue while polling the
/// command channel so SMTC callbacks run promptly and commands still apply in
/// order. Polling at 10 ms keeps the media thread idle-friendly without
/// requiring a second wake channel.
#[cfg(target_os = "windows")]
fn wait_pumping_windows_messages(
    cmd_rx: &Receiver<MediaCmd>,
    timeout: Option<Duration>,
) -> Result<MediaCmd, RecvTimeoutError> {
    let deadline = timeout.map(|duration| std::time::Instant::now() + duration);
    loop {
        pump_windows_messages();
        match cmd_rx.try_recv() {
            Ok(cmd) => return Ok(cmd),
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                return Err(RecvTimeoutError::Disconnected);
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
        }
        if deadline.is_some_and(|deadline| std::time::Instant::now() >= deadline) {
            return Err(RecvTimeoutError::Timeout);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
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

/// True when `path` currently names an existing regular file.
pub(crate) fn is_existing_file(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|meta| meta.is_file())
}

/// True when `url` is a `file://` URL pointing at an existing regular local
/// file. Only these local files (produced by the app's controlled CoverCache
/// or the prepared neutral placeholder) may be handed to souvlaki.
fn is_existing_local_artwork_url(url: &str) -> bool {
    let Some(path) = url.strip_prefix("file://") else {
        return false;
    };
    if path.is_empty() {
        return false;
    }
    is_existing_file(Path::new(path))
}

/// Resolves the artwork URL handed to the OS media controls for a track:
/// - a `file://` URL for an existing local regular file is accepted unchanged;
/// - everything else — `http://`/`https://` (even allowlisted TIDAL hosts),
///   other schemes, relative paths and missing files — is never handed to
///   souvlaki and falls back to the prepared neutral `file://` thumbnail so
///   Windows replaces the previous track's image without the OS fetching
///   artwork on its own (especially while signed out or offline);
/// - when no neutral file could be prepared, rejected artwork becomes `None`
///   (souvlaki then skips `SetThumbnail`).
fn resolve_cover_url(cover_url: Option<&str>, neutral_cover_url: Option<&str>) -> Option<String> {
    match cover_url {
        Some(url) if is_existing_local_artwork_url(url) => Some(url.to_owned()),
        _ => neutral_cover_url.map(str::to_owned),
    }
}

/// `file://` URL for a local path. souvlaki's Windows backend strips the
/// literal `file://` prefix and passes the remainder to `StorageFile`; the
/// rest of the platforms use the same URI form for local artwork.
pub(crate) fn file_url_for_path(path: &Path) -> String {
    format!("file://{}", path.display())
}

/// Writes the bundled neutral artwork into `dir` (creating it if needed,
/// refreshing a missing/corrupt copy atomically) and returns its `file://` URL.
pub(crate) fn prepare_neutral_artwork_in(dir: &Path) -> std::io::Result<String> {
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

/// Prepares the neutral artwork in the app cache directory (`Paths::cache_dir`)
/// and returns its `file://` URL. Shared by the media thread and the app's
/// artwork snapshot so both refer to the same local placeholder.
pub fn prepare_neutral_artwork_url() -> std::io::Result<String> {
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
    /// True when the backend reported a terminal failure (for example, the
    /// Linux zbus service thread died/disconnected) and retrying cannot help.
    fn is_terminal(&self) -> bool {
        false
    }
}

struct SouvlakiBackend {
    controls: souvlaki::MediaControls,
    #[cfg(all(unix, not(target_os = "macos")))]
    terminal_error: bool,
}

impl SouvlakiBackend {
    fn map_error(&mut self, err: souvlaki::Error) -> String {
        #[cfg(all(unix, not(target_os = "macos")))]
        if matches!(
            err,
            souvlaki::Error::ThreadNotRunning | souvlaki::Error::ThreadPanicked
        ) {
            self.terminal_error = true;
        }
        err.to_string()
    }
}

impl MediaControlsBackend for SouvlakiBackend {
    fn set_metadata(&mut self, metadata: souvlaki::MediaMetadata<'_>) -> Result<(), String> {
        let result = self.controls.set_metadata(metadata);
        result.map_err(|err| self.map_error(err))
    }

    fn set_playback(&mut self, playback: souvlaki::MediaPlayback) -> Result<(), String> {
        let result = self.controls.set_playback(playback);
        result.map_err(|err| self.map_error(err))
    }

    fn is_terminal(&self) -> bool {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            self.terminal_error
        }
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        {
            false
        }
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

/// Metadata the OS overlay should currently show.
#[derive(Clone, Debug, PartialEq)]
enum DesiredMetadata {
    /// Withdrawal: empty text, neutral thumbnail, zero duration.
    Blank,
    Track {
        title: String,
        artist: String,
        album: String,
        cover_url: Option<String>,
        duration: Option<Duration>,
    },
}

/// Latest requested overlay state owned by the media worker. Platform failures
/// never discard a request: the dirty flags keep the latest desired metadata /
/// playback state pending until the backend applies it, a newer request
/// supersedes it, or the worker tears down. Retries always reapply this latest
/// state, never an obsolete withdrawal.
#[derive(Default)]
struct DesiredMediaState {
    metadata: Option<DesiredMetadata>,
    metadata_dirty: bool,
    playback: Option<MediaPlaybackState>,
    playback_dirty: bool,
    /// True from `Clear` until blank metadata + `Stopped` are both confirmed, a
    /// newer `NowPlaying`/active `Playback` supersedes the withdrawal, or the
    /// worker tears down.
    clear_intent: bool,
}

impl DesiredMediaState {
    fn has_pending(&self) -> bool {
        self.metadata_dirty || self.playback_dirty || self.clear_intent
    }

    /// Applies a `NowPlaying` request as the latest desired metadata. A new
    /// track supersedes a pending withdrawal, including its not-yet-applied
    /// `Stopped` half (the track's own `Playback` command sets playback state).
    fn request_now_playing(
        &mut self,
        title: Option<String>,
        artist: Option<String>,
        album: Option<String>,
        cover_url: Option<String>,
        duration: Option<Duration>,
    ) {
        if self.clear_intent {
            self.clear_intent = false;
            if self.playback == Some(MediaPlaybackState::Stopped) && self.playback_dirty {
                self.playback_dirty = false;
            }
        }
        self.metadata = Some(DesiredMetadata::Track {
            title: title.unwrap_or_default(),
            artist: artist.unwrap_or_default(),
            album: album.unwrap_or_default(),
            cover_url,
            duration,
        });
        self.metadata_dirty = true;
    }

    /// Applies a `Playback` request. Active playback (`Playing`/`Paused`)
    /// supersedes a pending withdrawal: the old Clear's unapplied blank
    /// metadata is dropped so a later retry cannot blank the overlay while
    /// local playback continues. `Stopped` is consistent with `Clear` and
    /// keeps the withdrawal pending until both halves are confirmed.
    fn request_playback(&mut self, state: MediaPlaybackState) {
        if self.clear_intent
            && matches!(
                state,
                MediaPlaybackState::Playing | MediaPlaybackState::Paused
            )
        {
            self.clear_intent = false;
            if matches!(self.metadata, Some(DesiredMetadata::Blank)) {
                self.metadata_dirty = false;
            }
        }
        self.playback = Some(state);
        self.playback_dirty = true;
    }

    /// Applies a withdrawal (`Clear`): blank metadata and `Stopped`, both dirty
    /// so both halves are attempted regardless of either failing.
    fn request_clear(&mut self) {
        self.metadata = Some(DesiredMetadata::Blank);
        self.metadata_dirty = true;
        self.playback = Some(MediaPlaybackState::Stopped);
        self.playback_dirty = true;
        self.clear_intent = true;
    }
}

/// Applies every dirty part of the latest desired state. Each dirty component
/// is attempted even when the other fails (a stop error must not skip the
/// metadata clear and vice versa), and a component's dirty flag is cleared
/// only when the backend accepted its latest desired value. Errors are logged
/// with their sanitized reason only.
fn apply_dirty<B: MediaControlsBackend>(
    backend: &mut B,
    desired: &mut DesiredMediaState,
    neutral_cover_url: Option<&str>,
) {
    if desired.playback_dirty {
        match desired.playback {
            Some(state) => match backend.set_playback(map_playback(state)) {
                Ok(()) => desired.playback_dirty = false,
                Err(err) => {
                    tracing::warn!(
                        reason = %err,
                        "no se pudo actualizar el estado de reproducción en los controles multimedia del sistema"
                    );
                }
            },
            None => desired.playback_dirty = false,
        }
    }
    if desired.metadata_dirty {
        let applied = match desired.metadata.as_ref() {
            Some(DesiredMetadata::Blank) => backend.set_metadata(blank_metadata(neutral_cover_url)),
            Some(DesiredMetadata::Track {
                title,
                artist,
                album,
                cover_url,
                duration,
            }) => {
                let resolved_cover = resolve_cover_url(cover_url.as_deref(), neutral_cover_url);
                backend.set_metadata(souvlaki::MediaMetadata {
                    title: Some(title.as_str()),
                    artist: Some(artist.as_str()),
                    album: Some(album.as_str()),
                    cover_url: resolved_cover.as_deref(),
                    duration: *duration,
                })
            }
            None => Ok(()),
        };
        match applied {
            Ok(()) => desired.metadata_dirty = false,
            Err(err) => {
                tracing::warn!(
                    reason = %err,
                    "no se pudo actualizar la metadata de los controles multimedia del sistema"
                );
            }
        }
    }
    if desired.clear_intent && !desired.metadata_dirty && !desired.playback_dirty {
        // Both halves of the withdrawal are confirmed by the platform.
        desired.clear_intent = false;
    }
}

/// Applies [`MediaCmd`]s in order until `Shutdown` arrives or the command
/// channel closes. Backend errors are logged (without metadata values) and
/// never panic or stop the loop.
///
/// Reliability model: the worker owns the latest desired overlay state
/// (metadata + playback, with per-component dirty flags and a withdrawal
/// intent). Channel acceptance by the app only deduplicates commands; if the
/// platform rejects an application, the dirty component stays pending and is
/// retried every `clear_retry_interval` using `recv_timeout` (so new commands
/// and `Shutdown` are still handled promptly and permanent failures never
/// busy-spin). Retries always apply the latest desired state: a newer
/// `NowPlaying` or active `Playback` supersedes a pending `Clear` instead of
/// reapplying stale blank/stopped values. On `Shutdown`/channel close a pending
/// withdrawal gets one final best-effort attempt (both halves); otherwise any
/// remaining dirty state gets one best-effort application.
#[cfg(any(test, not(target_os = "windows")))]
fn run_command_loop<B: MediaControlsBackend>(
    backend: &mut B,
    cmd_rx: Receiver<MediaCmd>,
    neutral_cover_url: Option<&str>,
    clear_retry_interval: Duration,
) {
    run_command_loop_with_wait(
        backend,
        cmd_rx,
        neutral_cover_url,
        clear_retry_interval,
        |rx, timeout| match timeout {
            Some(interval) => rx.recv_timeout(interval),
            None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
        },
    );
}

/// Same command loop as [`run_command_loop`] with an injectable wait so the
/// Windows media thread can pump its Win32 message queue between commands.
fn run_command_loop_with_wait<B: MediaControlsBackend, W>(
    backend: &mut B,
    cmd_rx: Receiver<MediaCmd>,
    neutral_cover_url: Option<&str>,
    clear_retry_interval: Duration,
    mut wait: W,
) where
    W: FnMut(&Receiver<MediaCmd>, Option<Duration>) -> Result<MediaCmd, RecvTimeoutError>,
{
    let mut desired = DesiredMediaState::default();
    loop {
        let next = if desired.has_pending() {
            wait(&cmd_rx, Some(clear_retry_interval))
        } else {
            wait(&cmd_rx, None)
        };
        let cmd = match next {
            Ok(cmd) => cmd,
            Err(RecvTimeoutError::Timeout) => {
                apply_dirty(backend, &mut desired, neutral_cover_url);
                if backend.is_terminal() {
                    tracing::warn!(
                        "el backend de controles multimedia falló de forma terminal; se detienen los reintentos"
                    );
                    break;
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
                desired.request_now_playing(title, artist, album, cover_url, duration);
                apply_dirty(backend, &mut desired, neutral_cover_url);
            }
            MediaCmd::Playback(state) => {
                desired.request_playback(state);
                apply_dirty(backend, &mut desired, neutral_cover_url);
            }
            MediaCmd::Clear => {
                desired.request_clear();
                apply_dirty(backend, &mut desired, neutral_cover_url);
            }
            MediaCmd::Shutdown => break,
        }
        if backend.is_terminal() {
            tracing::warn!(
                "el backend de controles multimedia falló de forma terminal; se detienen los reintentos"
            );
            break;
        }
    }
    if backend.is_terminal() {
        // Backend permanently unavailable (zbus service thread dead): one
        // final call would only log another failure and can never recover.
        return;
    }
    if desired.clear_intent {
        // Teardown: one final best-effort withdrawal attempt (both halves).
        let _ = clear_overlay(backend, neutral_cover_url);
    } else if desired.has_pending() {
        // Teardown: best-effort final application of the latest desired state.
        apply_dirty(backend, &mut desired, neutral_cover_url);
    }
}

/// Minimal COM/WinRT initialization for the dedicated media thread.
///
/// `souvlaki::MediaControls::new` activates the SMTC interop factory through
/// WinRT, which requires the calling thread to be in a COM apartment. The
/// media thread uses a single-threaded apartment (STA) and pumps its hidden
/// window's message queue, so SMTC button/media-key callbacks are delivered on
/// the thread that owns the controls. A freshly spawned `std::thread` is not
/// initialized, so the media thread calls `CoInitializeEx` before creating
/// controls and `CoUninitialize` when the thread exits.
#[cfg(target_os = "windows")]
mod com {
    use core::ffi::c_void;

    #[link(name = "ole32")]
    unsafe extern "system" {
        fn CoInitializeEx(pv_reserved: *mut c_void, co_init: u32) -> i32;
        fn CoUninitialize();
    }

    const COINIT_APARTMENTTHREADED: u32 = 0x2;
    const S_OK: i32 = 0;
    const S_FALSE: i32 = 1;

    pub(super) struct ComInit {
        uninitialize: bool,
    }

    impl ComInit {
        pub(super) fn acquire() -> Self {
            // SAFETY: plain Win32 COM initialization on the current thread.
            let hr = unsafe { CoInitializeEx(core::ptr::null_mut(), COINIT_APARTMENTTHREADED) };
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
    const TEST_REMOTE_TIDAL_COVER: &str = "https://resources.tidal.com/images/ab/cd/ef/640x640.jpg";
    const FAST_RETRY: Duration = Duration::from_millis(10);
    const WAIT_TIMEOUT: Duration = Duration::from_secs(3);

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

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    struct FakeProgress {
        metadata_attempts: usize,
        metadata_ok: usize,
        playback_attempts: usize,
        playback_ok: usize,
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
        /// Reject metadata attempts at these 1-based attempt numbers.
        fail_metadata_at: Vec<usize>,
        /// Reject playback attempts at these 1-based attempt numbers.
        fail_playback_at: Vec<usize>,
        /// When a call fails, mark the backend as permanently terminal (like
        /// the Linux zbus service thread dying).
        terminal_on_failure: bool,
        terminal: bool,
        metadata_attempts: usize,
        metadata_ok: usize,
        playback_attempts: usize,
        playback_ok: usize,
        progress: Option<std::sync::mpsc::Sender<FakeProgress>>,
    }

    impl FakeBackend {
        fn with_progress(&mut self) -> std::sync::mpsc::Receiver<FakeProgress> {
            let (tx, rx) = std::sync::mpsc::channel();
            self.progress = Some(tx);
            rx
        }

        fn report(&self) {
            if let Some(tx) = &self.progress {
                let _ = tx.send(FakeProgress {
                    metadata_attempts: self.metadata_attempts,
                    metadata_ok: self.metadata_ok,
                    playback_attempts: self.playback_attempts,
                    playback_ok: self.playback_ok,
                });
            }
        }
    }

    impl MediaControlsBackend for FakeBackend {
        fn set_metadata(&mut self, metadata: MediaMetadata<'_>) -> Result<(), String> {
            self.metadata_attempts += 1;
            let scripted_fail = self.fail_metadata_at.contains(&self.metadata_attempts);
            let next_fail = self.fail_metadata_next > 0;
            if next_fail {
                self.fail_metadata_next -= 1;
            }
            if self.fail_metadata || next_fail || scripted_fail {
                if self.terminal_on_failure {
                    self.terminal = true;
                }
                self.report();
                return Err("metadata rejected".to_owned());
            }
            self.calls.push(FakeCall::Metadata {
                title: metadata.title.map(str::to_owned),
                artist: metadata.artist.map(str::to_owned),
                album: metadata.album.map(str::to_owned),
                cover_url: metadata.cover_url.map(str::to_owned),
                duration: metadata.duration,
            });
            self.metadata_ok += 1;
            self.report();
            Ok(())
        }

        fn set_playback(&mut self, playback: souvlaki::MediaPlayback) -> Result<(), String> {
            self.playback_attempts += 1;
            let scripted_fail = self.fail_playback_at.contains(&self.playback_attempts);
            let next_fail = self.fail_playback_next > 0;
            if next_fail {
                self.fail_playback_next -= 1;
            }
            if self.fail_playback || next_fail || scripted_fail {
                if self.terminal_on_failure {
                    self.terminal = true;
                }
                self.report();
                return Err("playback rejected".to_owned());
            }
            let label = match playback {
                souvlaki::MediaPlayback::Playing { .. } => "playing",
                souvlaki::MediaPlayback::Paused { .. } => "paused",
                souvlaki::MediaPlayback::Stopped => "stopped",
            };
            self.calls.push(FakeCall::Playback(label));
            self.playback_ok += 1;
            self.report();
            Ok(())
        }

        fn is_terminal(&self) -> bool {
            self.terminal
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

    fn track_call(title: &str, cover_url: Option<&str>) -> FakeCall {
        metadata_call(
            Some(title),
            Some("Band"),
            Some("Record"),
            cover_url,
            Some(Duration::from_secs(180)),
        )
    }

    /// Creates a real local file and returns its `file://` URL (the only
    /// artwork form accepted by the media bridge).
    fn local_artwork_fixture(dir: &std::path::Path, name: &str) -> String {
        let path = dir.join(name);
        std::fs::write(&path, b"local-artwork").unwrap();
        file_url_for_path(&path)
    }

    fn wait_for_progress(
        rx: &std::sync::mpsc::Receiver<FakeProgress>,
        what: &str,
        mut done: impl FnMut(FakeProgress) -> bool,
    ) -> FakeProgress {
        let deadline = std::time::Instant::now() + WAIT_TIMEOUT;
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            assert!(
                !remaining.is_zero(),
                "timed out waiting for fake backend progress: {what}"
            );
            match rx.recv_timeout(remaining) {
                Ok(progress) if done(progress) => return progress,
                Ok(_) => continue,
                Err(_) => panic!("timed out waiting for fake backend progress: {what}"),
            }
        }
    }

    /// Runs the command loop on its own thread and returns a bounded receiver
    /// for the finished backend so a stalled loop fails the test instead of
    /// hanging it.
    fn spawn_loop(
        backend: FakeBackend,
        rx: std::sync::mpsc::Receiver<MediaCmd>,
    ) -> (
        std::sync::mpsc::Receiver<FakeBackend>,
        std::thread::JoinHandle<()>,
    ) {
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let mut backend = backend;
            run_command_loop(&mut backend, rx, Some(TEST_NEUTRAL), FAST_RETRY);
            let _ = done_tx.send(backend);
        });
        (done_rx, handle)
    }

    fn finish_loop(
        done_rx: std::sync::mpsc::Receiver<FakeBackend>,
        handle: std::thread::JoinHandle<()>,
    ) -> FakeBackend {
        let backend = done_rx
            .recv_timeout(WAIT_TIMEOUT)
            .expect("media command loop stalled instead of exiting on Shutdown");
        handle.join().expect("media loop thread panicked");
        backend
    }

    #[test]
    fn cover_url_policy_accepts_only_existing_local_files() {
        let dir = tempfile::tempdir().unwrap();
        let local = local_artwork_fixture(dir.path(), "cached cover.png");
        let neutral = Some(TEST_NEUTRAL);

        // Existing local file:// artwork (including paths with spaces) passes unchanged.
        assert_eq!(
            resolve_cover_url(Some(&local), neutral).as_deref(),
            Some(local.as_str())
        );
        // Remote http(s) artwork is never handed to the OS — not even a
        // trusted TIDAL HTTPS URL.
        for rejected in [
            TEST_REMOTE_TIDAL_COVER,
            "https://tidal.com/art.jpg",
            "http://resources.tidal.com/images/ab/cd/ef/640x640.jpg",
            "http://evil.example/cover.jpg",
            "https://resources.tidal.com@evil.example/cover.jpg",
            "file:///C:/definitely/not/here.png",
            "file://",
            "C:/local/absolute.png",
            "not a url",
        ] {
            assert_eq!(
                resolve_cover_url(Some(rejected), neutral).as_deref(),
                Some(TEST_NEUTRAL),
                "non-local or missing artwork must fall back to neutral: {rejected}"
            );
            assert_eq!(
                resolve_cover_url(Some(rejected), None),
                None,
                "without a prepared neutral file, rejected artwork becomes None: {rejected}"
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
        // The prepared placeholder is itself accepted by the bridge policy.
        assert_eq!(
            resolve_cover_url(Some(&url), None).as_deref(),
            Some(url.as_str())
        );

        // A corrupt/partial file is refreshed; a repeated call is idempotent.
        std::fs::write(&path, b"corrupt").unwrap();
        let second = prepare_neutral_artwork_in(dir.path()).expect("placeholder refreshed");
        assert_eq!(second, url);
        assert_eq!(std::fs::read(&path).unwrap(), NEUTRAL_ARTWORK_BYTES);
    }

    #[test]
    fn command_loop_applies_metadata_playback_clear_and_exits_on_shutdown() {
        let dir = tempfile::tempdir().unwrap();
        let local_cover = local_artwork_fixture(dir.path(), "cover.jpg");
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(MediaCmd::NowPlaying {
            title: Some("Song".to_owned()),
            artist: Some("Band".to_owned()),
            album: Some("Record".to_owned()),
            cover_url: Some(local_cover.clone()),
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
                    Some(&local_cover),
                    Some(Duration::from_secs(180))
                ),
                FakeCall::Playback("playing"),
                FakeCall::Playback("paused"),
                FakeCall::Playback("stopped"),
                FakeCall::Playback("stopped"),
                blank_call(Some(TEST_NEUTRAL)),
            ]
        );
        assert_eq!(backend.metadata_attempts, 2);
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

        // Failed metadata is retried on every command/teardown opportunity;
        // playback updates are still applied though metadata keeps failing.
        assert_eq!(
            backend.calls,
            vec![
                FakeCall::Playback("playing"),
                FakeCall::Playback("stopped"),
                FakeCall::Playback("stopped"),
            ]
        );
        assert_eq!(backend.metadata_attempts, 4);
        assert_eq!(backend.playback_attempts, 3);
    }

    #[test]
    fn command_loop_substitutes_neutral_for_remote_missing_and_nonexistent_local_cover() {
        let dir = tempfile::tempdir().unwrap();
        let local_cover = local_artwork_fixture(dir.path(), "valid-cover.jpg");
        let missing_local = file_url_for_path(&dir.path().join("missing-cover.jpg"));
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(now_playing("Local art", Some(&local_cover)))
            .unwrap();
        tx.send(now_playing("Trusted https", Some(TEST_REMOTE_TIDAL_COVER)))
            .unwrap();
        tx.send(now_playing(
            "Plain http",
            Some("http://evil.example/cover.jpg"),
        ))
        .unwrap();
        tx.send(now_playing("Missing file", Some(&missing_local)))
            .unwrap();
        tx.send(now_playing("No art", None)).unwrap();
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
                Some(local_cover.clone()),
                Some(TEST_NEUTRAL.to_owned()),
                Some(TEST_NEUTRAL.to_owned()),
                Some(TEST_NEUTRAL.to_owned()),
                Some(TEST_NEUTRAL.to_owned()),
                Some(TEST_NEUTRAL.to_owned()),
            ],
            "only existing local file:// artwork passes; remote/missing/none and Clear use the neutral thumbnail"
        );
        let debug = format!("{:?}", backend.calls);
        assert!(
            !debug.contains("http://"),
            "remote URL leaked to souvlaki: {debug}"
        );
        assert!(
            !debug.contains("https://"),
            "remote URL leaked to souvlaki: {debug}"
        );
        assert!(
            !debug.contains("missing-cover"),
            "missing local file leaked: {debug}"
        );

        // Without a prepared neutral file: existing local artwork still passes,
        // everything else becomes None (never a remote URL).
        let (tx2, rx2) = std::sync::mpsc::channel();
        tx2.send(now_playing("Local art", Some(&local_cover)))
            .unwrap();
        tx2.send(now_playing("Trusted https", Some(TEST_REMOTE_TIDAL_COVER)))
            .unwrap();
        tx2.send(now_playing("No art", None)).unwrap();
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
        assert_eq!(covers2, vec![Some(local_cover), None, None]);
    }

    #[test]
    fn now_playing_retries_after_backend_failure_without_new_command() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut backend = FakeBackend {
            fail_metadata_next: 1,
            ..Default::default()
        };
        let progress_rx = backend.with_progress();
        let producer = std::thread::spawn(move || {
            tx.send(now_playing("Song", None)).unwrap();
            wait_for_progress(&progress_rx, "NowPlaying retry succeeded", |p| {
                p.metadata_ok == 1
            });
            tx.send(MediaCmd::Shutdown).unwrap();
        });
        let (done_rx, handle) = spawn_loop(backend, rx);
        producer.join().unwrap();
        let backend = finish_loop(done_rx, handle);

        assert_eq!(backend.calls, vec![track_call("Song", Some(TEST_NEUTRAL))]);
        assert_eq!(backend.metadata_attempts, 2);
        assert_eq!(backend.metadata_ok, 1);
        assert_eq!(backend.playback_attempts, 0);
    }

    #[test]
    fn playback_retries_after_backend_failure_without_new_command() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut backend = FakeBackend {
            fail_playback_next: 1,
            ..Default::default()
        };
        let progress_rx = backend.with_progress();
        let producer = std::thread::spawn(move || {
            tx.send(MediaCmd::Playback(MediaPlaybackState::Playing))
                .unwrap();
            wait_for_progress(&progress_rx, "Playback retry succeeded", |p| {
                p.playback_ok == 1
            });
            tx.send(MediaCmd::Shutdown).unwrap();
        });
        let (done_rx, handle) = spawn_loop(backend, rx);
        producer.join().unwrap();
        let backend = finish_loop(done_rx, handle);

        assert_eq!(backend.calls, vec![FakeCall::Playback("playing")]);
        assert_eq!(backend.playback_attempts, 2);
        assert_eq!(backend.playback_ok, 1);
        assert_eq!(backend.metadata_attempts, 0);
    }

    #[test]
    fn clear_sends_metadata_even_when_stop_fails_and_newer_playback_supersedes_it() {
        // Clear: stop fails, metadata blank succeeds (withdrawal stays pending).
        // A newer active Playback(Playing) supersedes the withdrawal: the old
        // stop is not retried and playback is applied.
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
                blank_call(Some(TEST_NEUTRAL)),
                FakeCall::Playback("playing"),
            ]
        );
        assert_eq!(backend.playback_attempts, 2);
        assert_eq!(backend.metadata_attempts, 1);
    }

    #[test]
    fn clear_retries_stop_until_succeeded_without_extra_retries() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut backend = FakeBackend {
            fail_playback_next: 2,
            ..Default::default()
        };
        let progress_rx = backend.with_progress();
        let producer = std::thread::spawn(move || {
            tx.send(MediaCmd::Clear).unwrap();
            // Two failed stop attempts, then the third succeeds; blank metadata
            // was already applied once and is not re-sent for stop retries.
            let done =
                wait_for_progress(&progress_rx, "Clear stop confirmed", |p| p.playback_ok == 1);
            assert_eq!(done.metadata_attempts, 1);
            assert_eq!(done.metadata_ok, 1);
            // Newer playback works and does not trigger further clear retries.
            tx.send(MediaCmd::Playback(MediaPlaybackState::Playing))
                .unwrap();
            wait_for_progress(&progress_rx, "marker playback applied", |p| {
                p.playback_ok == 2
            });
            tx.send(MediaCmd::Shutdown).unwrap();
        });
        let (done_rx, handle) = spawn_loop(backend, rx);
        producer.join().unwrap();
        let backend = finish_loop(done_rx, handle);

        assert_eq!(
            backend.calls,
            vec![
                blank_call(Some(TEST_NEUTRAL)),
                FakeCall::Playback("stopped"),
                FakeCall::Playback("playing"),
            ]
        );
        assert_eq!(backend.playback_attempts, 4);
        assert_eq!(backend.playback_ok, 2);
        assert_eq!(backend.metadata_attempts, 1);
        assert_eq!(backend.metadata_ok, 1);
    }

    #[test]
    fn clear_retries_metadata_until_succeeded_without_extra_retries() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut backend = FakeBackend {
            fail_metadata_next: 2,
            ..Default::default()
        };
        let progress_rx = backend.with_progress();
        let producer = std::thread::spawn(move || {
            tx.send(MediaCmd::Clear).unwrap();
            let done = wait_for_progress(&progress_rx, "Clear metadata confirmed", |p| {
                p.metadata_ok == 1
            });
            assert_eq!(done.playback_attempts, 1);
            assert_eq!(done.playback_ok, 1);
            tx.send(MediaCmd::Shutdown).unwrap();
        });
        let (done_rx, handle) = spawn_loop(backend, rx);
        producer.join().unwrap();
        let backend = finish_loop(done_rx, handle);

        assert_eq!(
            backend.calls,
            vec![
                FakeCall::Playback("stopped"),
                blank_call(Some(TEST_NEUTRAL)),
            ]
        );
        assert_eq!(backend.metadata_attempts, 3);
        assert_eq!(backend.metadata_ok, 1);
        assert_eq!(backend.playback_attempts, 1);
        assert_eq!(backend.playback_ok, 1);
    }

    #[test]
    fn clear_pending_then_new_track_failure_and_playing_retries_latest_desired_state() {
        // Review scenario (pre-queued so no retry race is possible): Clear
        // stays pending (stop failed, blank applied), a new track's metadata
        // fails, then Playback(Playing) succeeds. The retry must apply the new
        // track metadata (never the stale Clear) and must not stop/blank.
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(MediaCmd::Clear).unwrap();
        tx.send(now_playing("New track", Some(TEST_REMOTE_TIDAL_COVER)))
            .unwrap();
        tx.send(MediaCmd::Playback(MediaPlaybackState::Playing))
            .unwrap();
        tx.send(MediaCmd::Shutdown).unwrap();

        let mut backend = FakeBackend {
            fail_playback_at: vec![1],
            fail_metadata_at: vec![2],
            ..Default::default()
        };
        run_command_loop(&mut backend, rx, Some(TEST_NEUTRAL), FAST_RETRY);

        assert_eq!(
            backend.calls,
            vec![
                blank_call(Some(TEST_NEUTRAL)),
                FakeCall::Playback("playing"),
                track_call("New track", Some(TEST_NEUTRAL)),
            ],
            "retry must apply the newer track metadata/Playing, never blank or stop"
        );
        assert!(
            !backend
                .calls
                .iter()
                .any(|call| matches!(call, FakeCall::Playback("stopped"))),
            "stale Clear stop must not be applied after the newer Playing: {:?}",
            backend.calls
        );
        assert_eq!(
            backend
                .calls
                .iter()
                .filter(|call| matches!(call, FakeCall::Metadata { title, .. } if title.as_deref() == Some("")))
                .count(),
            1,
            "only the original Clear blanked metadata"
        );
        assert_eq!(backend.playback_attempts, 2);
        assert_eq!(backend.metadata_attempts, 3);
        assert_eq!(backend.metadata_ok, 2);
    }

    #[test]
    fn playback_supersedes_pending_clear_without_blanking_or_stopping() {
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(MediaCmd::Clear).unwrap();
        tx.send(MediaCmd::Playback(MediaPlaybackState::Playing))
            .unwrap();
        tx.send(MediaCmd::Shutdown).unwrap();

        let mut backend = FakeBackend {
            fail_playback_at: vec![1],
            fail_metadata_at: vec![1],
            ..Default::default()
        };
        run_command_loop(&mut backend, rx, Some(TEST_NEUTRAL), FAST_RETRY);

        assert_eq!(backend.calls, vec![FakeCall::Playback("playing")]);
        assert_eq!(backend.metadata_attempts, 1);
        assert_eq!(backend.metadata_ok, 0);
        assert_eq!(backend.playback_attempts, 2);
        assert_eq!(backend.playback_ok, 1);
    }

    #[test]
    fn clear_pending_is_replaced_by_new_now_playing_without_retries() {
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(MediaCmd::Clear).unwrap();
        tx.send(now_playing("New track", Some(TEST_REMOTE_TIDAL_COVER)))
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
                track_call("New track", Some(TEST_NEUTRAL)),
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
        let mut backend = FakeBackend {
            fail_playback: true,
            fail_metadata: true,
            ..Default::default()
        };
        let progress_rx = backend.with_progress();
        let producer = std::thread::spawn(move || {
            tx.send(MediaCmd::Clear).unwrap();
            // Wait for the initial attempt plus at least two interval retries
            // (signalled by the fake backend; no sleeps), then request Shutdown
            // and measure how promptly the loop exits.
            wait_for_progress(&progress_rx, "at least two Clear retry ticks", |p| {
                p.playback_attempts >= 3 && p.metadata_attempts >= 3
            });
            let shutdown_sent = std::time::Instant::now();
            tx.send(MediaCmd::Shutdown).unwrap();
            shutdown_sent
        });
        let started = std::time::Instant::now();
        let (done_rx, handle) = spawn_loop(backend, rx);
        let shutdown_sent = producer.join().unwrap();
        let backend = finish_loop(done_rx, handle);
        let shutdown_wait = shutdown_sent.elapsed();

        assert!(backend.calls.is_empty(), "every call failed");
        assert_eq!(backend.playback_attempts, backend.metadata_attempts);
        // Initial + >= 2 retries + one teardown attempt, far from a busy spin.
        assert!(
            backend.playback_attempts >= 4 && backend.playback_attempts <= 60,
            "unexpected retry count {} (total {:?})",
            backend.playback_attempts,
            started.elapsed()
        );
        assert!(
            shutdown_wait < Duration::from_millis(800),
            "Shutdown must interrupt the retry wait promptly: {shutdown_wait:?}"
        );
    }

    #[test]
    fn terminal_backend_error_stops_retries_instead_of_spinning() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut backend = FakeBackend {
            fail_playback: true,
            fail_metadata: true,
            terminal_on_failure: true,
            ..Default::default()
        };
        let progress_rx = backend.with_progress();
        tx.send(MediaCmd::Clear).unwrap();
        let (done_rx, handle) = spawn_loop(backend, rx);
        let backend = finish_loop(done_rx, handle);
        // One attempt per half; the loop detected the terminal failure and
        // exited without retrying every CLEAR_RETRY_INTERVAL forever.
        assert_eq!(backend.playback_attempts, 1);
        assert_eq!(backend.metadata_attempts, 1);
        assert!(backend.terminal);
        assert!(backend.calls.is_empty());
        // Give a hypothetical retry thread a chance to run before asserting no
        // extra progress event arrives after the initial two failures.
        while progress_rx.try_recv().is_ok() {}
        std::thread::sleep(FAST_RETRY * 2);
        assert!(
            progress_rx.try_recv().is_err(),
            "no debe reintentar el backend terminal"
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

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_media_thread_owns_hidden_window_and_pumps_messages() {
        let window = HiddenWindow::create().expect("hidden media window must be created");
        assert_ne!(window.raw(), 0);
        pump_windows_messages();
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_media_wait_pumps_commands_timeouts_and_disconnect() {
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(MediaCmd::Shutdown).unwrap();
        let started = std::time::Instant::now();
        match wait_pumping_windows_messages(&rx, Some(Duration::from_secs(2))) {
            Ok(MediaCmd::Shutdown) => {}
            other => panic!("expected queued Shutdown, got {other:?}"),
        }
        assert!(started.elapsed() < Duration::from_secs(1));

        let started = std::time::Instant::now();
        assert!(matches!(
            wait_pumping_windows_messages(&rx, Some(Duration::from_millis(30))),
            Err(RecvTimeoutError::Timeout)
        ));
        assert!(started.elapsed() >= Duration::from_millis(20));

        drop(tx);
        assert!(matches!(
            wait_pumping_windows_messages(&rx, None),
            Err(RecvTimeoutError::Disconnected)
        ));
    }
}
