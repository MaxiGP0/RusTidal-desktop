//! Reproductor de audio: worker dedicado que controla un proceso `mpv` por
//! named pipe (JSON por línea) y sirve manifiestos HLS locales para FLAC
//! multiparte.
//!
//! El worker corre en su propio hilo con un runtime tokio propio. La UI sólo
//! envía [`PlayerCmd`] por el canal de comandos y recibe [`PlayerEvent`] por el
//! canal de eventos (con `ctx.request_repaint()` después de cada uno).

mod manifest;
mod mpv;

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, WriteHalf};
use tokio::process::{Child, Command};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use crate::api::models::StreamInfo;
use manifest::{ManifestServer, resolve_playable_uri};
use mpv::PipeClient;

const DEFAULT_PIPE_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const POLL_INTERVAL: Duration = Duration::from_millis(500);
/// `CREATE_NO_WINDOW` de Win32: evita que parpadee una consola al lanzar mpv.
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const UNEXPECTED_CLOSE_MESSAGE: &str = "mpv closed unexpectedly";

/// Origen de una pista: stream de TIDAL (URLs directas o FLAC multiparte) o
/// archivo local (descargas / reproducción local).
#[allow(dead_code)] // Lo construye el controlador de reproducción (Task 10).
#[derive(Clone, Debug)]
pub enum PlaySource {
    Stream(StreamInfo),
    Local(PathBuf),
}

#[allow(dead_code)] // Lo envía la UI; el worker maneja todos los comandos.
#[derive(Debug)]
pub enum PlayerCmd {
    Play { track_id: u64, source: PlaySource },
    SetNext { track_id: u64, source: PlaySource },
    ClearNext,
    TogglePause,
    SetPaused(bool),
    Seek(f64),
    ChangeVolume(i8),
    SetVolume(u8),
    Stop,
    Shutdown,
}

#[derive(Debug, Clone, PartialEq)]
pub enum PlayerEvent {
    /// mpv ausente, falló el lanzamiento o el pipe nunca apareció.
    Unavailable(String),
    /// `file-loaded`.
    Started,
    /// `end-file` con `reason == "eof"`.
    TrackEnded,
    Position(f64),
    Duration(f64),
    Paused(bool),
    SampleRate(u32),
    Codec(String),
    Volume(u8),
    /// mpv murió o el IPC se cortó.
    Error(String),
}

/// Ack de apagado: el worker marca `done` recién después de matar mpv y
/// limpiar los manifiestos.
#[derive(Default)]
struct ShutdownAck {
    done: Mutex<bool>,
    cv: Condvar,
}

impl ShutdownAck {
    fn signal(&self) {
        let mut done = self
            .done
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *done = true;
        self.cv.notify_all();
    }

    fn wait(&self, timeout: Duration) -> bool {
        let done = self
            .done
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if *done {
            return true;
        }
        let (done, _) = self
            .cv
            .wait_timeout(done, timeout)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *done
    }
}

/// Garantiza el ack aunque el worker salga por pánico o error temprano.
struct AckGuard(Arc<ShutdownAck>);

impl Drop for AckGuard {
    fn drop(&mut self) {
        self.0.signal();
    }
}

#[derive(Clone)]
#[allow(dead_code)] // Lo usa el controlador de reproducción (Task 10).
pub struct PlayerHandle {
    pub cmds: UnboundedSender<PlayerCmd>,
    shutdown: Arc<ShutdownAck>,
    shutdown_requested: Arc<AtomicBool>,
}

#[allow(dead_code)] // Lo llama el cierre de la app (Tasks 10/21).
impl PlayerHandle {
    /// Envía `Shutdown` y espera hasta `timeout` a que el worker confirme que
    /// mató mpv y borró los manifiestos. La bandera compartida permite abortar
    /// también una conexión al pipe de mpv en curso.
    pub fn shutdown_blocking(&self, timeout: Duration) {
        self.shutdown_requested.store(true, Ordering::Relaxed);
        if self.cmds.send(PlayerCmd::Shutdown).is_ok() {
            let _ = self.shutdown.wait(timeout);
        }
    }
}

/// Punto de entrada de producción: busca mpv y delega. Si no aparece, el
/// primer `Play` emite `Unavailable` (no se intenta lanzar nada).
#[allow(dead_code)] // Punto de entrada para la app (Task 10).
pub fn spawn_player(
    cache_dir: PathBuf,
    ctx: egui::Context,
) -> (PlayerHandle, UnboundedReceiver<PlayerEvent>) {
    let mpv = mpv::find_mpv().unwrap_or_default();
    spawn_player_with_mpv(mpv, DEFAULT_PIPE_CONNECT_TIMEOUT, cache_dir, ctx)
}

/// Como [`spawn_player`] pero con ruta de mpv y timeout de conexión al pipe
/// inyectables (tests).
pub fn spawn_player_with_mpv(
    mpv: PathBuf,
    pipe_connect_timeout: Duration,
    cache_dir: PathBuf,
    ctx: egui::Context,
) -> (PlayerHandle, UnboundedReceiver<PlayerEvent>) {
    spawn_player_with_options(
        mpv,
        mpv::default_pipe_name(),
        pipe_connect_timeout,
        cache_dir,
        ctx,
    )
}

/// Seam interno: además permite inyectar el nombre del pipe (tests con un
/// servidor falso).
pub(crate) fn spawn_player_with_options(
    mpv: PathBuf,
    pipe_name: String,
    pipe_connect_timeout: Duration,
    cache_dir: PathBuf,
    ctx: egui::Context,
) -> (PlayerHandle, UnboundedReceiver<PlayerEvent>) {
    let (cmd_tx, cmd_rx) = unbounded_channel();
    let (event_tx, event_rx) = unbounded_channel();
    let shutdown = Arc::new(ShutdownAck::default());
    let shutdown_requested = Arc::new(AtomicBool::new(false));
    let ack = Arc::clone(&shutdown);
    let shutdown_flag = Arc::clone(&shutdown_requested);
    std::thread::Builder::new()
        .name("tidal-player-worker".to_owned())
        .spawn(move || {
            worker_thread(
                mpv,
                pipe_name,
                pipe_connect_timeout,
                cache_dir,
                cmd_rx,
                event_tx,
                ctx,
                ack,
                shutdown_flag,
            )
        })
        .expect("failed to spawn player worker thread");
    (
        PlayerHandle {
            cmds: cmd_tx,
            shutdown,
            shutdown_requested,
        },
        event_rx,
    )
}

#[allow(clippy::too_many_arguments)]
fn worker_thread(
    mpv_path: PathBuf,
    pipe_name: String,
    pipe_connect_timeout: Duration,
    cache_dir: PathBuf,
    cmd_rx: UnboundedReceiver<PlayerCmd>,
    event_tx: UnboundedSender<PlayerEvent>,
    ctx: egui::Context,
    ack: Arc<ShutdownAck>,
    shutdown_requested: Arc<AtomicBool>,
) {
    // Se declarar antes que `runtime` para señalizar el ack recién cuando el
    // runtime ya se apagó (limpieza completa).
    let _ack_guard = AckGuard(ack);
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            tracing::error!("no se pudo crear el runtime del worker de reproducción: {err}");
            let _ = event_tx.send(PlayerEvent::Unavailable(format!(
                "no se pudo iniciar el reproductor: {err}"
            )));
            ctx.request_repaint();
            return;
        }
    };
    runtime.block_on(async move {
        let worker = Worker::new(
            mpv_path,
            pipe_name,
            pipe_connect_timeout,
            cache_dir,
            event_tx,
            ctx,
            shutdown_requested,
        );
        worker.run(cmd_rx).await;
    });
    runtime.shutdown_timeout(Duration::from_millis(500));
}

enum IpcMsg {
    Event(PlayerEvent),
    Closed,
}

/// Sesión viva de mpv: proceso hijo, mitad de escritura del pipe y canal por
/// el que la tarea lectora entrega eventos ya parseados.
struct Session {
    child: Child,
    writer: WriteHalf<PipeClient>,
    ipc_rx: UnboundedReceiver<IpcMsg>,
}

async fn launch_session(
    mpv_path: &Path,
    pipe_name: &str,
    connect_timeout: Duration,
    shutdown_requested: &AtomicBool,
) -> Result<Session, String> {
    if mpv_path.as_os_str().is_empty() {
        return Err(
            "no se encontró mpv; instalá mpv o colocá mpv.exe en la carpeta de la app".to_owned(),
        );
    }
    if !mpv_path.is_file() {
        return Err(format!(
            "no se encontró el ejecutable de mpv en {}",
            mpv_path.display()
        ));
    }

    let mut command = Command::new(mpv_path);
    command
        .args(mpv::mpv_args(pipe_name))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(CREATE_NO_WINDOW);

    let mut child = command
        .spawn()
        .map_err(|err| format!("no se pudo iniciar mpv ({}): {err}", mpv_path.display()))?;
    let client = match connect_or_cancel(pipe_name, connect_timeout, shutdown_requested).await {
        Ok(client) => client,
        Err(err) => {
            let _ = child.start_kill();
            let _ = child.wait().await;
            return Err(err);
        }
    };

    let (read_half, write_half) = tokio::io::split(client);
    let (ipc_tx, ipc_rx) = unbounded_channel();
    tokio::spawn(async move {
        let mut reader = BufReader::new(read_half);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line).await {
                Ok(0) => break,
                Ok(_) => {
                    if let Some(event) = mpv::parse_ipc_line(&line)
                        && ipc_tx.send(IpcMsg::Event(event)).is_err()
                    {
                        return;
                    }
                }
                Err(_) => break,
            }
        }
        // Al cerrarse el pipe (o fallar la lectura) avisar al loop principal.
        let _ = ipc_tx.send(IpcMsg::Closed);
    });

    Ok(Session {
        child,
        writer: write_half,
        ipc_rx,
    })
}

async fn recv_ipc(session: &mut Option<Session>) -> Option<IpcMsg> {
    match session {
        Some(session) => session.ipc_rx.recv().await,
        None => std::future::pending().await,
    }
}

/// Espera la conexión al pipe de mpv, pero corta apenas se pidió el apagado
/// para que `shutdown_blocking` no se quede esperando el timeout completo.
async fn connect_or_cancel(
    pipe_name: &str,
    connect_timeout: Duration,
    shutdown_requested: &AtomicBool,
) -> Result<PipeClient, String> {
    let connect = mpv::connect_pipe(pipe_name, connect_timeout);
    tokio::pin!(connect);
    loop {
        tokio::select! {
            result = &mut connect => return result,
            _ = tokio::time::sleep(Duration::from_millis(50)) => {
                if shutdown_requested.load(Ordering::Relaxed) {
                    return Err("apagado solicitado mientras se conectaba mpv".to_owned());
                }
            }
        }
    }
}

async fn write_all_lines(
    writer: &mut WriteHalf<PipeClient>,
    lines: &[String],
) -> std::io::Result<()> {
    for line in lines {
        writer.write_all(line.as_bytes()).await?;
    }
    writer.flush().await
}

fn apply_volume_delta(base: u8, delta: i8) -> u8 {
    (i16::from(base) + i16::from(delta)).clamp(0, 100) as u8
}

struct Worker {
    mpv_path: PathBuf,
    pipe_name: String,
    connect_timeout: Duration,
    manifests: Option<ManifestServer>,
    event_tx: UnboundedSender<PlayerEvent>,
    ctx: egui::Context,
    session: Option<Session>,
    /// Hay una pista cargada (entre `Play`/`Started` y `Stop`/`TrackEnded`/cierre).
    active: bool,
    /// Último estado de pausa conocido de mpv.
    paused: bool,
    /// Último volumen conocido/deseado, para reaplicarlo si mpv se relanza.
    desired_volume: Option<u8>,
    /// Lo activa `shutdown_blocking` para abortar una conexión en curso.
    shutdown_requested: Arc<AtomicBool>,
}

impl Worker {
    #[allow(clippy::too_many_arguments)]
    fn new(
        mpv_path: PathBuf,
        pipe_name: String,
        connect_timeout: Duration,
        cache_dir: PathBuf,
        event_tx: UnboundedSender<PlayerEvent>,
        ctx: egui::Context,
        shutdown_requested: Arc<AtomicBool>,
    ) -> Self {
        let manifests = match ManifestServer::start(cache_dir) {
            Ok(server) => Some(server),
            Err(err) => {
                tracing::warn!("no se pudo iniciar el servidor local de manifiestos: {err:#}");
                None
            }
        };
        Self {
            mpv_path,
            pipe_name,
            connect_timeout,
            manifests,
            event_tx,
            ctx,
            session: None,
            active: false,
            paused: false,
            desired_volume: None,
            shutdown_requested,
        }
    }

    fn emit(&self, event: PlayerEvent) {
        let _ = self.event_tx.send(event);
        self.ctx.request_repaint();
    }

    async fn run(mut self, mut cmd_rx: UnboundedReceiver<PlayerCmd>) {
        let mut poll_tick = tokio::time::interval(POLL_INTERVAL);
        poll_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        loop {
            tokio::select! {
                cmd = cmd_rx.recv() => {
                    match cmd {
                        Some(cmd) => {
                            if !self.handle_cmd(cmd).await {
                                break;
                            }
                        }
                        None => break,
                    }
                }
                msg = recv_ipc(&mut self.session) => {
                    self.handle_ipc(msg).await;
                }
                _ = poll_tick.tick() => {
                    if self.session.is_some() && self.active && !self.paused {
                        self.send_lines(&mpv::poll_lines(self.active, self.paused)).await;
                    }
                }
            }
        }
        self.cleanup().await;
    }

    async fn handle_ipc(&mut self, msg: Option<IpcMsg>) {
        match msg {
            Some(IpcMsg::Event(event)) => {
                match &event {
                    PlayerEvent::Started => self.active = true,
                    PlayerEvent::TrackEnded => self.active = false,
                    PlayerEvent::Paused(paused) => self.paused = *paused,
                    PlayerEvent::Volume(volume) => self.desired_volume = Some(*volume),
                    _ => {}
                }
                self.emit(event);
            }
            Some(IpcMsg::Closed) | None => {
                if self.session.is_some() {
                    self.close_unexpectedly().await;
                }
            }
        }
    }

    async fn handle_cmd(&mut self, cmd: PlayerCmd) -> bool {
        match cmd {
            PlayerCmd::Play { track_id, source } => {
                self.paused = false;
                if let Err(message) = self.ensure_session().await {
                    self.active = false;
                    if !self.shutdown_requested.load(Ordering::Relaxed) {
                        self.emit(PlayerEvent::Unavailable(message));
                    }
                    return true;
                }
                let uri = match self.resolve_uri(track_id, &source) {
                    Ok(uri) => uri,
                    Err(message) => {
                        self.active = false;
                        self.emit(PlayerEvent::Error(message));
                        return true;
                    }
                };
                if self.send_lines(&mpv::play_lines(&uri)).await {
                    self.active = true;
                }
            }
            PlayerCmd::SetNext { track_id, source } => {
                if self.session.is_none() {
                    return true;
                }
                match self.resolve_uri(track_id, &source) {
                    Ok(uri) => {
                        self.send_lines(&mpv::set_next_lines(&uri)).await;
                    }
                    Err(message) => self.emit(PlayerEvent::Error(message)),
                }
            }
            PlayerCmd::ClearNext => {
                if self.session.is_some() {
                    self.send_lines(&[mpv::clear_next_line()]).await;
                }
            }
            PlayerCmd::TogglePause => {
                if self.session.is_some() && self.active {
                    self.send_lines(&mpv::toggle_pause_lines()).await;
                }
            }
            PlayerCmd::SetPaused(paused) => {
                if self.session.is_some() && self.active {
                    self.paused = paused;
                    self.send_lines(&mpv::set_paused_lines(paused)).await;
                }
            }
            PlayerCmd::Seek(secs) => {
                if self.session.is_some() && self.active && secs.is_finite() {
                    self.send_lines(&mpv::seek_lines(secs.max(0.0))).await;
                }
            }
            PlayerCmd::ChangeVolume(delta) => {
                let base = self.desired_volume.unwrap_or(100);
                self.desired_volume = Some(apply_volume_delta(base, delta));
                if self.session.is_some() {
                    self.send_lines(&[mpv::change_volume_line(delta)]).await;
                }
            }
            PlayerCmd::SetVolume(volume) => {
                self.desired_volume = Some(volume);
                if self.session.is_some() {
                    self.send_lines(&[mpv::set_volume_line(volume)]).await;
                }
            }
            PlayerCmd::Stop => {
                self.paused = false;
                self.active = false;
                if self.session.is_some() {
                    self.send_lines(&[mpv::stop_line()]).await;
                }
            }
            PlayerCmd::Shutdown => return false,
        }
        true
    }

    /// Lanza mpv y conecta el pipe si no hay sesión; si falla devuelve el
    /// mensaje para `Unavailable`.
    async fn ensure_session(&mut self) -> Result<(), String> {
        if self.session.is_some() {
            return Ok(());
        }
        let mut session = launch_session(
            &self.mpv_path,
            &self.pipe_name,
            self.connect_timeout,
            &self.shutdown_requested,
        )
        .await?;
        if let Some(volume) = self.desired_volume {
            let line = mpv::set_volume_line(volume);
            if let Err(err) = write_all_lines(&mut session.writer, &[line]).await {
                let _ = session.child.start_kill();
                let _ = session.child.wait().await;
                return Err(format!(
                    "no se pudo configurar el volumen inicial de mpv: {err}"
                ));
            }
        }
        self.session = Some(session);
        Ok(())
    }

    fn resolve_uri(&self, track_id: u64, source: &PlaySource) -> Result<String, String> {
        match source {
            PlaySource::Local(path) => Ok(path.to_string_lossy().into_owned()),
            PlaySource::Stream(stream) => {
                if stream.urls.is_empty() {
                    return Err("el stream no tiene URLs reproducibles".to_owned());
                }
                match self.manifests.as_ref() {
                    Some(manifests) => Ok(resolve_playable_uri(track_id, stream, manifests)),
                    None if stream.urls.len() == 1 => Ok(stream.urls[0].clone()),
                    None => Err("el servidor local de manifiestos no está disponible".to_owned()),
                }
            }
        }
    }

    /// Escribe líneas en el pipe; si el pipe está roto trata el cierre como
    /// muerte inesperada de mpv.
    async fn send_lines(&mut self, lines: &[String]) -> bool {
        if lines.is_empty() {
            return self.session.is_some();
        }
        let Some(session) = self.session.as_mut() else {
            return false;
        };
        let result = write_all_lines(&mut session.writer, lines).await;
        if result.is_ok() {
            true
        } else {
            self.close_unexpectedly().await;
            false
        }
    }

    async fn close_unexpectedly(&mut self) {
        self.kill_session().await;
        self.active = false;
        self.paused = false;
        self.emit(PlayerEvent::Error(UNEXPECTED_CLOSE_MESSAGE.to_owned()));
    }

    async fn kill_session(&mut self) {
        if let Some(mut session) = self.session.take() {
            let _ = session.child.start_kill();
            let _ = session.child.wait().await;
        }
    }

    async fn cleanup(&mut self) {
        self.kill_session().await;
        self.active = false;
        self.paused = false;
        if let Some(manifests) = self.manifests.take() {
            manifests.cleanup();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    async fn wait_event(
        rx: &mut UnboundedReceiver<PlayerEvent>,
        timeout: Duration,
        pred: impl Fn(&PlayerEvent) -> bool,
    ) -> PlayerEvent {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            match tokio::time::timeout(remaining, rx.recv()).await {
                Ok(Some(ev)) if pred(&ev) => return ev,
                Ok(Some(_)) => continue,
                Ok(None) => panic!("canal de eventos cerrado"),
                Err(_) => panic!("timeout esperando evento"),
            }
        }
    }

    #[tokio::test]
    async fn spawn_with_missing_binary_emits_unavailable() {
        let cache = tempfile::tempdir().unwrap();
        let missing = cache.path().join("no-existe").join("mpv.exe");
        let (handle, mut events) = spawn_player_with_mpv(
            missing,
            Duration::from_millis(200),
            cache.path().to_path_buf(),
            egui::Context::default(),
        );

        let started = Instant::now();
        handle
            .cmds
            .send(PlayerCmd::Play {
                track_id: 1,
                source: PlaySource::Local(PathBuf::from("cualquiera.wav")),
            })
            .unwrap();
        let event = wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(event, PlayerEvent::Unavailable(_))
        })
        .await;
        assert!(matches!(event, PlayerEvent::Unavailable(_)));
        assert!(started.elapsed() < Duration::from_secs(2));

        // Un nuevo Play con mpv todavía ausente vuelve a informar Unavailable.
        handle
            .cmds
            .send(PlayerCmd::Play {
                track_id: 2,
                source: PlaySource::Local(PathBuf::from("otra.wav")),
            })
            .unwrap();
        wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(event, PlayerEvent::Unavailable(_))
        })
        .await;

        let shutdown_started = Instant::now();
        handle.shutdown_blocking(Duration::from_secs(2));
        assert!(shutdown_started.elapsed() < Duration::from_secs(2));
    }

    fn write_silent_wav(path: &Path, seconds: f32, sample_rate: u32) {
        let samples = (seconds * sample_rate as f32).round() as u32;
        let data_len = samples * 2;
        let mut bytes = Vec::with_capacity(44 + data_len as usize);
        bytes.extend_from_slice(b"RIFF");
        bytes.extend_from_slice(&(36 + data_len).to_le_bytes());
        bytes.extend_from_slice(b"WAVE");
        bytes.extend_from_slice(b"fmt ");
        bytes.extend_from_slice(&16u32.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&sample_rate.to_le_bytes());
        bytes.extend_from_slice(&(sample_rate * 2).to_le_bytes());
        bytes.extend_from_slice(&2u16.to_le_bytes());
        bytes.extend_from_slice(&16u16.to_le_bytes());
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&data_len.to_le_bytes());
        bytes.resize(44 + data_len as usize, 0);
        std::fs::write(path, bytes).unwrap();
    }

    #[tokio::test]
    async fn plays_local_wav_through_real_mpv_and_reports_started_then_ended() {
        let mpv = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("vendor")
            .join("mpv")
            .join("mpv.exe");
        if !mpv.is_file() {
            eprintln!("omitiendo prueba con mpv real: no existe {}", mpv.display());
            return;
        }

        let cache = tempfile::tempdir().unwrap();
        let wav = cache.path().join("silencio.wav");
        write_silent_wav(&wav, 0.3, 8_000);
        let (handle, mut events) = spawn_player_with_mpv(
            mpv,
            Duration::from_secs(8),
            cache.path().to_path_buf(),
            egui::Context::default(),
        );
        handle
            .cmds
            .send(PlayerCmd::Play {
                track_id: 1,
                source: PlaySource::Local(wav),
            })
            .unwrap();

        let started = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match events.recv().await {
                    Some(PlayerEvent::Started) => break,
                    Some(PlayerEvent::Unavailable(msg)) | Some(PlayerEvent::Error(msg)) => {
                        panic!("mpv falló antes de Started: {msg}")
                    }
                    Some(_) => continue,
                    None => panic!("canal de eventos cerrado antes de Started"),
                }
            }
        })
        .await;
        assert!(started.is_ok(), "no llegó Started en 10 s");

        let ended = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match events.recv().await {
                    Some(PlayerEvent::TrackEnded) => break,
                    Some(PlayerEvent::Unavailable(msg)) | Some(PlayerEvent::Error(msg)) => {
                        panic!("mpv falló antes de TrackEnded: {msg}")
                    }
                    Some(_) => continue,
                    None => panic!("canal de eventos cerrado antes de TrackEnded"),
                }
            }
        })
        .await;
        assert!(ended.is_ok(), "no llegó TrackEnded en 10 s");

        let shutdown_started = Instant::now();
        handle.shutdown_blocking(Duration::from_secs(3));
        assert!(shutdown_started.elapsed() < Duration::from_secs(3));
    }

    #[cfg(windows)]
    mod fake_mpv {
        use super::*;
        use serde_json::json;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, ReadHalf, WriteHalf};
        use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};

        pub struct FakePipe {
            pub pipe: String,
            pub server: NamedPipeServer,
        }

        impl FakePipe {
            pub fn new(tag: &str) -> Self {
                static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let nanos = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos();
                let pipe = format!(
                    r"\\.\pipe\tidal-desktop-test-{tag}-{}-{n}-{nanos}",
                    std::process::id()
                );
                let server = ServerOptions::new()
                    .create(&pipe)
                    .expect("crear named pipe falso");
                Self { pipe, server }
            }

            pub async fn accept(self) -> FakeConn {
                tokio::time::timeout(Duration::from_secs(3), self.server.connect())
                    .await
                    .expect("timeout esperando conexión del worker")
                    .expect("connect del pipe falso");
                let (read_half, write_half) = tokio::io::split(self.server);
                FakeConn {
                    reader: BufReader::new(read_half),
                    writer: write_half,
                }
            }
        }

        pub struct FakeConn {
            pub reader: BufReader<ReadHalf<NamedPipeServer>>,
            pub writer: WriteHalf<NamedPipeServer>,
        }

        impl FakeConn {
            pub async fn read_line(&mut self, timeout: Duration) -> Option<String> {
                let mut line = String::new();
                match tokio::time::timeout(timeout, self.reader.read_line(&mut line)).await {
                    Ok(Ok(n)) if n > 0 => Some(line),
                    _ => None,
                }
            }

            pub async fn read_cmd(&mut self, timeout: Duration) -> serde_json::Value {
                let line = self
                    .read_line(timeout)
                    .await
                    .expect("timeout leyendo comando de mpv");
                serde_json::from_str(line.trim()).expect("comando JSON válido")
            }

            pub async fn expect_command(
                &mut self,
                timeout: Duration,
                pred: impl Fn(&serde_json::Value) -> bool,
            ) -> serde_json::Value {
                let deadline = tokio::time::Instant::now() + timeout;
                loop {
                    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                    assert!(!remaining.is_zero(), "timeout esperando comando esperado");
                    let line = self
                        .read_line(remaining)
                        .await
                        .expect("timeout esperando comando esperado");
                    let value: serde_json::Value =
                        serde_json::from_str(line.trim()).expect("comando JSON válido");
                    if pred(&value) {
                        return value;
                    }
                }
            }

            pub async fn send(&mut self, value: serde_json::Value) {
                let mut text = value.to_string();
                text.push('\n');
                self.writer.write_all(text.as_bytes()).await.unwrap();
                self.writer.flush().await.unwrap();
            }

            pub async fn send_event(&mut self, event: &str) {
                self.send(json!({ "event": event })).await;
            }

            pub async fn send_property(&mut self, request_id: u64, data: serde_json::Value) {
                self.send(json!({
                    "data": data,
                    "error": "success",
                    "request_id": request_id,
                }))
                .await;
            }

            pub async fn drain_quiet(&mut self, quiet: Duration) {
                while self.read_line(quiet).await.is_some() {}
            }
        }

        pub fn fake_child_exe() -> PathBuf {
            std::env::var_os("COMSPEC")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(r"C:\Windows\System32\cmd.exe"))
        }

        pub async fn read_poll_batch(
            conn: &mut FakeConn,
            timeout: Duration,
        ) -> Vec<serde_json::Value> {
            const PROPS: [(&str, u64); 6] = [
                ("time-pos", 1),
                ("duration", 2),
                ("pause", 3),
                ("audio-params", 4),
                ("audio-codec", 5),
                ("volume", 6),
            ];
            let mut batch = Vec::with_capacity(PROPS.len());
            for (prop, id) in PROPS {
                let value = conn.read_cmd(timeout).await;
                assert_eq!(
                    value,
                    json!({"command": ["get_property", prop, "request_id", id]})
                );
                batch.push(value);
            }
            batch
        }
    }

    #[cfg(windows)]
    use fake_mpv::*;

    #[cfg(windows)]
    #[tokio::test]
    async fn worker_round_trips_commands_and_polls_only_when_active_and_playing() {
        use serde_json::json;

        let cache = tempfile::tempdir().unwrap();
        let fake = FakePipe::new("proto");
        let (handle, mut events) = spawn_player_with_options(
            fake_child_exe(),
            fake.pipe.clone(),
            Duration::from_secs(2),
            cache.path().to_path_buf(),
            egui::Context::default(),
        );

        // Un SetVolume previo al primer Play queda pendiente y se aplica al lanzar mpv.
        handle.cmds.send(PlayerCmd::SetVolume(35)).unwrap();
        handle
            .cmds
            .send(PlayerCmd::Play {
                track_id: 1,
                source: PlaySource::Local(PathBuf::from(r"C:\music\a.wav")),
            })
            .unwrap();
        let mut conn = fake.accept().await;
        assert_eq!(
            conn.read_cmd(Duration::from_secs(2)).await,
            json!({"command": ["set_property", "volume", 35]})
        );
        assert_eq!(
            conn.read_cmd(Duration::from_secs(2)).await,
            json!({"command": ["loadfile", r"C:\music\a.wav", "replace"]})
        );
        assert_eq!(
            conn.read_cmd(Duration::from_secs(2)).await,
            json!({"command": ["set_property", "pause", false]})
        );

        // Primer lote de polling: 6 consultas en orden.
        assert_eq!(
            read_poll_batch(&mut conn, Duration::from_secs(2))
                .await
                .len(),
            6
        );

        conn.send_event("file-loaded").await;
        conn.send_property(1, json!(12.5)).await;
        conn.send_property(2, json!(200.0)).await;
        conn.send_property(3, json!(false)).await;
        conn.send_property(4, json!({"samplerate": 44100, "channel-count": 2}))
            .await;
        conn.send_property(5, json!("flac")).await;
        conn.send_property(6, json!(73.6)).await;
        let expected = [
            PlayerEvent::Started,
            PlayerEvent::Position(12.5),
            PlayerEvent::Duration(200.0),
            PlayerEvent::Paused(false),
            PlayerEvent::SampleRate(44100),
            PlayerEvent::Codec("flac".to_owned()),
            PlayerEvent::Volume(74),
        ];
        for want in &expected {
            let got = wait_event(&mut events, Duration::from_secs(2), |_| true).await;
            assert_eq!(&got, want);
        }

        // TogglePause: cycle pause + consulta inmediata de pause.
        handle.cmds.send(PlayerCmd::TogglePause).unwrap();
        conn.expect_command(Duration::from_secs(2), |value| {
            value["command"] == json!(["cycle", "pause"])
        })
        .await;
        assert_eq!(
            conn.read_cmd(Duration::from_secs(2)).await,
            json!({"command": ["get_property", "pause", "request_id", 3]})
        );
        conn.send_property(3, json!(true)).await;
        let got = wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(event, PlayerEvent::Paused(_))
        })
        .await;
        assert_eq!(got, PlayerEvent::Paused(true));

        // En pausa no se envía polling.
        conn.drain_quiet(Duration::from_millis(250)).await;
        assert!(
            conn.read_line(Duration::from_millis(900)).await.is_none(),
            "no debe haber polling mientras está pausado"
        );

        // SetPaused(false): set_property pause false + consulta inmediata; se reanuda el polling.
        handle.cmds.send(PlayerCmd::SetPaused(false)).unwrap();
        conn.expect_command(Duration::from_secs(2), |value| {
            value["command"] == json!(["set_property", "pause", false])
        })
        .await;
        assert_eq!(
            conn.read_cmd(Duration::from_secs(2)).await,
            json!({"command": ["get_property", "pause", "request_id", 3]})
        );
        conn.send_property(3, json!(false)).await;
        let got = wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(event, PlayerEvent::Paused(_))
        })
        .await;
        assert_eq!(got, PlayerEvent::Paused(false));
        assert_eq!(
            read_poll_batch(&mut conn, Duration::from_secs(2))
                .await
                .len(),
            6
        );

        // Seek: seek absoluto + consulta inmediata de time-pos.
        handle.cmds.send(PlayerCmd::Seek(42.5)).unwrap();
        conn.expect_command(Duration::from_secs(2), |value| {
            value["command"] == json!(["seek", 42.5, "absolute"])
        })
        .await;
        assert_eq!(
            conn.read_cmd(Duration::from_secs(2)).await,
            json!({"command": ["get_property", "time-pos", "request_id", 1]})
        );
        conn.send_property(1, json!(42.5)).await;
        let got = wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(event, PlayerEvent::Position(_))
        })
        .await;
        assert_eq!(got, PlayerEvent::Position(42.5));

        // Volumen.
        handle.cmds.send(PlayerCmd::ChangeVolume(-5)).unwrap();
        conn.expect_command(Duration::from_secs(2), |value| {
            value["command"] == json!(["add", "volume", -5])
        })
        .await;
        handle.cmds.send(PlayerCmd::SetVolume(55)).unwrap();
        conn.expect_command(Duration::from_secs(2), |value| {
            value["command"] == json!(["set_property", "volume", 55])
        })
        .await;

        // SetNext reemplaza la cola: playlist-clear + loadfile append.
        handle
            .cmds
            .send(PlayerCmd::SetNext {
                track_id: 2,
                source: PlaySource::Local(PathBuf::from(r"C:\music\b.wav")),
            })
            .unwrap();
        conn.expect_command(Duration::from_secs(2), |value| {
            value["command"] == json!(["playlist-clear"])
        })
        .await;
        assert_eq!(
            conn.read_cmd(Duration::from_secs(2)).await,
            json!({"command": ["loadfile", r"C:\music\b.wav", "append"]})
        );
        handle
            .cmds
            .send(PlayerCmd::SetNext {
                track_id: 3,
                source: PlaySource::Local(PathBuf::from(r"C:\music\c.wav")),
            })
            .unwrap();
        conn.expect_command(Duration::from_secs(2), |value| {
            value["command"] == json!(["playlist-clear"])
        })
        .await;
        assert_eq!(
            conn.read_cmd(Duration::from_secs(2)).await,
            json!({"command": ["loadfile", r"C:\music\c.wav", "append"]})
        );

        handle.cmds.send(PlayerCmd::ClearNext).unwrap();
        conn.expect_command(Duration::from_secs(2), |value| {
            value["command"] == json!(["playlist-clear"])
        })
        .await;

        // Stop → stop y se detiene el polling.
        handle.cmds.send(PlayerCmd::Stop).unwrap();
        conn.expect_command(Duration::from_secs(2), |value| {
            value["command"] == json!(["stop"])
        })
        .await;
        conn.drain_quiet(Duration::from_millis(250)).await;
        assert!(
            conn.read_line(Duration::from_millis(900)).await.is_none(),
            "no debe haber polling tras Stop"
        );

        let shutdown_started = Instant::now();
        handle.shutdown_blocking(Duration::from_secs(3));
        assert!(shutdown_started.elapsed() < Duration::from_secs(3));
        assert!(
            conn.read_line(Duration::from_secs(2)).await.is_none(),
            "el pipe debe cerrarse cuando el worker se apaga"
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn worker_reports_eof_as_error_and_relaunches_on_next_play() {
        use serde_json::json;
        use tokio::io::BufReader;
        use tokio::net::windows::named_pipe::ServerOptions;

        let cache = tempfile::tempdir().unwrap();
        let fake = FakePipe::new("relaunch");
        let pipe = fake.pipe.clone();
        let (handle, mut events) = spawn_player_with_options(
            fake_child_exe(),
            pipe.clone(),
            Duration::from_millis(800),
            cache.path().to_path_buf(),
            egui::Context::default(),
        );

        handle
            .cmds
            .send(PlayerCmd::Play {
                track_id: 1,
                source: PlaySource::Local(PathBuf::from(r"C:\music\a.wav")),
            })
            .unwrap();
        let mut conn = fake.accept().await;
        assert_eq!(
            conn.read_cmd(Duration::from_secs(2)).await,
            json!({"command": ["loadfile", r"C:\music\a.wav", "replace"]})
        );
        assert_eq!(
            conn.read_cmd(Duration::from_secs(2)).await,
            json!({"command": ["set_property", "pause", false]})
        );
        conn.send_event("file-loaded").await;
        let got = wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(event, PlayerEvent::Started)
        })
        .await;
        assert_eq!(got, PlayerEvent::Started);

        // mpv muere: el pipe se cierra → Error("mpv closed unexpectedly").
        drop(conn);
        let got = wait_event(&mut events, Duration::from_secs(3), |event| {
            matches!(event, PlayerEvent::Error(_) | PlayerEvent::Unavailable(_))
        })
        .await;
        assert_eq!(
            got,
            PlayerEvent::Error("mpv closed unexpectedly".to_owned())
        );

        // El siguiente Play intenta relanzar; si el pipe no aparece a tiempo → Unavailable.
        handle
            .cmds
            .send(PlayerCmd::Play {
                track_id: 2,
                source: PlaySource::Local(PathBuf::from(r"C:\music\b.wav")),
            })
            .unwrap();
        let got = wait_event(&mut events, Duration::from_secs(3), |event| {
            matches!(event, PlayerEvent::Unavailable(_) | PlayerEvent::Started)
        })
        .await;
        assert!(
            matches!(got, PlayerEvent::Unavailable(_)),
            "sin pipe nuevo debe emitir Unavailable, llegó {got:?}"
        );

        // Otro Play con el pipe disponible relanza mpv y reconecta.
        let server2 = ServerOptions::new()
            .create(&pipe)
            .expect("crear segunda instancia del pipe");
        handle
            .cmds
            .send(PlayerCmd::Play {
                track_id: 3,
                source: PlaySource::Local(PathBuf::from(r"C:\music\c.wav")),
            })
            .unwrap();
        tokio::time::timeout(Duration::from_secs(3), server2.connect())
            .await
            .expect("timeout esperando reconexión")
            .expect("connect de la segunda instancia");
        let (read_half, write_half) = tokio::io::split(server2);
        let mut conn2 = FakeConn {
            reader: BufReader::new(read_half),
            writer: write_half,
        };
        assert_eq!(
            conn2.read_cmd(Duration::from_secs(2)).await,
            json!({"command": ["loadfile", r"C:\music\c.wav", "replace"]})
        );
        assert_eq!(
            conn2.read_cmd(Duration::from_secs(2)).await,
            json!({"command": ["set_property", "pause", false]})
        );
        conn2.send_event("file-loaded").await;
        let got = wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(event, PlayerEvent::Started)
        })
        .await;
        assert_eq!(got, PlayerEvent::Started);

        let shutdown_started = Instant::now();
        handle.shutdown_blocking(Duration::from_secs(3));
        assert!(shutdown_started.elapsed() < Duration::from_secs(3));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn shutdown_during_pipe_connect_is_acknowledged_promptly() {
        let cache = tempfile::tempdir().unwrap();
        let fake = FakePipe::new("apagado");
        let pipe = fake.pipe.clone();
        drop(fake); // el pipe queda ausente: connect_pipe reintentaría hasta el timeout
        let (handle, mut events) = spawn_player_with_options(
            fake_child_exe(),
            pipe,
            Duration::from_secs(5),
            cache.path().to_path_buf(),
            egui::Context::default(),
        );
        handle
            .cmds
            .send(PlayerCmd::Play {
                track_id: 1,
                source: PlaySource::Local(PathBuf::from(r"C:\music\a.wav")),
            })
            .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        let started = Instant::now();
        handle.shutdown_blocking(Duration::from_secs(2));
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_secs(1),
            "el apagado debe abortar la conexión en curso, tardó {elapsed:?}"
        );
        assert!(
            events.try_recv().is_err(),
            "no debe emitir eventos durante el apagado"
        );
    }
}
