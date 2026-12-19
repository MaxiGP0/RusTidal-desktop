//! Reproductor de audio: worker dedicado que controla un proceso `mpv` por
//! named pipe (JSON por línea) y sirve manifiestos HLS locales para FLAC
//! multiparte.
//!
//! El worker corre en su propio hilo con un runtime tokio propio. La UI sólo
//! envía [`PlayerCmd`] por el canal de comandos y recibe [`PlayerEvent`] por el
//! canal de eventos (con `ctx.request_repaint()` después de cada uno).
//!
//! Confirmación de `SetNext`: mpv responde al `loadfile append` con el
//! `request_id` 7; el éxito no emite evento (el controlador confirma la
//! precarga cuando llega `Started` para la pista siguiente). Si mpv rechaza el
//! `append`, el worker retira el manifiesto pendiente y emite
//! [`PlayerEvent::NextFailed`]: el controlador debe descartar su estado de
//! precarga y resolver/`Play` la pista siguiente de forma explícita.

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
/// Tiempo máximo para confirmar que mpv terminó al apagar.
const CHILD_EXIT_TIMEOUT: Duration = Duration::from_millis(1500);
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
    /// `SetNext` fue rechazado por mpv (respuesta de error al `loadfile
    /// append`): el controlador debe descartar su estado de precarga y
    /// resolver la pista siguiente con un `Play` explícito. El éxito de
    /// `SetNext` se confirma con la respuesta `request_id` de mpv y no emite
    /// evento.
    NextFailed(String),
    Position(f64),
    Duration(f64),
    Paused(bool),
    SampleRate(u32),
    Codec(String),
    Volume(u8),
    /// mpv murió, el IPC se cortó o mpv no pudo cargar/reproducir la pista.
    Error(String),
}

/// Ack de apagado: el worker publica el resultado de la limpieza (matar mpv +
/// borrar manifiestos) recién cuando terminó.
#[derive(Default)]
struct ShutdownAck {
    outcome: Mutex<Option<Result<(), String>>>,
    cv: Condvar,
}

impl ShutdownAck {
    /// Publica el resultado una sola vez (la primera señal manda) y despierta a
    /// quien esté esperando.
    fn signal(&self, outcome: Result<(), String>) {
        let mut slot = self
            .outcome
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if slot.is_none() {
            *slot = Some(outcome);
            self.cv.notify_all();
        }
    }

    /// Espera hasta `timeout` a que el worker publique su resultado.
    /// `None` = timeout sin confirmación; los despertares espurios no cortan la
    /// espera porque se vuelve a chequear el estado en un loop.
    fn wait(&self, timeout: Duration) -> Option<Result<(), String>> {
        let slot = self
            .outcome
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (slot, _) = self
            .cv
            .wait_timeout_while(slot, timeout, |slot| slot.is_none())
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        slot.clone()
    }
}

/// Garantiza el ack aunque el worker salga por pánico o error temprano.
struct AckGuard {
    ack: Arc<ShutdownAck>,
    outcome: Option<Result<(), String>>,
}

impl AckGuard {
    fn new(ack: Arc<ShutdownAck>) -> Self {
        Self { ack, outcome: None }
    }

    /// Registra el resultado final; se publica al soltar el guard.
    fn finish(mut self, outcome: Result<(), String>) {
        self.outcome = Some(outcome);
    }
}

impl Drop for AckGuard {
    fn drop(&mut self) {
        let outcome = self.outcome.take().unwrap_or_else(|| {
            Err("el worker de reproducción terminó sin confirmar la limpieza".to_owned())
        });
        self.ack.signal(outcome);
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
    /// mató mpv y borró los manifiestos. Devuelve `Ok(())` sólo si el worker
    /// confirmó la limpieza completa; `Err` si hubo un fallo de limpieza o si
    /// venció el timeout. La bandera compartida permite abortar también una
    /// conexión al pipe de mpv en curso.
    pub fn shutdown_blocking(&self, timeout: Duration) -> Result<(), String> {
        self.shutdown_requested.store(true, Ordering::Relaxed);
        let _ = self.cmds.send(PlayerCmd::Shutdown);
        self.shutdown.wait(timeout).unwrap_or_else(|| {
            Err(format!(
                "timeout esperando la confirmación de apagado ({} ms)",
                timeout.as_millis()
            ))
        })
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
    // Se declara antes que `runtime` para publicar el resultado recién cuando
    // el runtime ya se apagó (limpieza completa).
    let ack_guard = AckGuard::new(ack);
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            tracing::error!("no se pudo crear el runtime del worker de reproducción: {err}");
            let message = format!("no se pudo iniciar el reproductor: {err}");
            let _ = event_tx.send(PlayerEvent::Unavailable(message.clone()));
            ctx.request_repaint();
            ack_guard.finish(Err(message));
            return;
        }
    };
    let outcome = runtime.block_on(async move {
        let worker = Worker::new(
            mpv_path,
            pipe_name,
            pipe_connect_timeout,
            cache_dir,
            event_tx,
            ctx,
            shutdown_requested,
        );
        worker.run(cmd_rx).await
    });
    runtime.shutdown_timeout(Duration::from_millis(500));
    ack_guard.finish(outcome);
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
    /// Lo activa `Stop`: ignora `Started`/`TrackEnded`/errores encolados de la
    /// sesión anterior. Se limpia con `Play` y `SetNext`.
    stop_requested: bool,
    /// Último volumen conocido/deseado, para reaplicarlo si mpv se relanza.
    desired_volume: Option<u8>,
    /// `track_id` cuyo manifiesto multiparte está registrado para la pista actual.
    current_manifest: Option<u64>,
    /// `track_id` cuyo manifiesto multiparte está registrado para la pista siguiente.
    next_manifest: Option<u64>,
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
            stop_requested: false,
            desired_volume: None,
            current_manifest: None,
            next_manifest: None,
            shutdown_requested,
        }
    }

    fn emit(&self, event: PlayerEvent) {
        let _ = self.event_tx.send(event);
        self.ctx.request_repaint();
    }

    /// Corre el loop de comandos/IPC/polling y devuelve el resultado de la
    /// limpieza final (matar mpv + borrar manifiestos) para el ack de apagado.
    async fn run(mut self, mut cmd_rx: UnboundedReceiver<PlayerCmd>) -> Result<(), String> {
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
        self.cleanup().await
    }

    async fn handle_ipc(&mut self, msg: Option<IpcMsg>) {
        match msg {
            Some(IpcMsg::Event(event)) => self.handle_ipc_event(event).await,
            Some(IpcMsg::Closed) | None => {
                if self.session.is_some() {
                    self.close_unexpectedly().await;
                }
            }
        }
    }

    async fn handle_ipc_event(&mut self, event: PlayerEvent) {
        match event {
            PlayerEvent::Started => {
                // Un `file-loaded` encolado después de Stop no debe reactivar el polling.
                if self.stop_requested {
                    return;
                }
                self.active = true;
                // Si mpv avanzó a la pista precargada tras un fallo (donde no se
                // promovió el manifiesto), esa pista pasa a ser la actual.
                if self.current_manifest.is_none() {
                    self.current_manifest = self.next_manifest.take();
                }
                self.emit(PlayerEvent::Started);
            }
            PlayerEvent::TrackEnded => {
                if self.stop_requested {
                    return;
                }
                self.active = false;
                self.retire_current_manifest();
                // Lo precargado (si hay) pasa a ser lo actual para el avance sin cortes.
                self.current_manifest = self.next_manifest.take();
                self.emit(PlayerEvent::TrackEnded);
            }
            PlayerEvent::Paused(paused) => {
                self.paused = paused;
                self.emit(PlayerEvent::Paused(paused));
            }
            PlayerEvent::Volume(volume) => {
                self.desired_volume = Some(volume);
                self.emit(PlayerEvent::Volume(volume));
            }
            PlayerEvent::NextFailed(message) => {
                // La pista siguiente no quedó encolada: se retira su manifiesto.
                self.retire_next_manifest();
                self.emit(PlayerEvent::NextFailed(message));
            }
            PlayerEvent::Error(message) => {
                // Errores encolados de una pista ya detenida/terminada se ignoran.
                if self.stop_requested || !self.active {
                    return;
                }
                self.active = false;
                self.retire_current_manifest();
                self.emit(PlayerEvent::Error(message));
            }
            other => self.emit(other),
        }
    }

    async fn handle_cmd(&mut self, cmd: PlayerCmd) -> bool {
        match cmd {
            PlayerCmd::Play { track_id, source } => {
                self.paused = false;
                self.stop_requested = false;
                for attempt in 0..2 {
                    if let Err(message) = self.ensure_session().await {
                        self.active = false;
                        if !self.shutdown_requested.load(Ordering::Relaxed) {
                            self.emit(PlayerEvent::Unavailable(message));
                        }
                        return true;
                    }
                    let (uri, new_manifest) = match self.resolve_uri(track_id, &source) {
                        Ok(resolved) => resolved,
                        Err(message) => {
                            self.active = false;
                            self.emit(PlayerEvent::Error(message));
                            return true;
                        }
                    };
                    self.replace_current_manifest(new_manifest);
                    if self.send_lines(&mpv::play_lines(&uri)).await {
                        self.active = true;
                        return true;
                    }
                    // La sesión existente estaba obsoleta (el pipe se rompió
                    // antes de procesar `Closed`): `send_lines` ya la cerró,
                    // emitió `Error` y liberó los manifiestos. Se reintenta una
                    // sola vez con una sesión nueva.
                    self.active = false;
                    if attempt == 1 {
                        return true;
                    }
                }
            }
            PlayerCmd::SetNext { track_id, source } => {
                if self.session.is_none() {
                    return true;
                }
                match self.resolve_uri(track_id, &source) {
                    Ok((uri, new_manifest)) => {
                        // Re-arma el avance automático si venía de un Stop.
                        self.stop_requested = false;
                        self.replace_next_manifest(new_manifest);
                        self.send_lines(&mpv::set_next_lines(&uri)).await;
                    }
                    Err(message) => self.emit(PlayerEvent::Error(message)),
                }
            }
            PlayerCmd::ClearNext => {
                self.retire_next_manifest();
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
                self.stop_requested = true;
                self.paused = false;
                self.active = false;
                self.retire_all_manifests();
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

    /// Resuelve la URI reproducible y, si es FLAC multiparte, registra el
    /// manifiesto; devuelve también el `track_id` cuyo manifiesto quedó
    /// registrado (o `None` si la fuente no usa manifiesto).
    fn resolve_uri(
        &self,
        track_id: u64,
        source: &PlaySource,
    ) -> Result<(String, Option<u64>), String> {
        match source {
            PlaySource::Local(path) => Ok((path.to_string_lossy().into_owned(), None)),
            PlaySource::Stream(stream) => {
                if stream.urls.is_empty() {
                    return Err("el stream no tiene URLs reproducibles".to_owned());
                }
                let multipart = stream.urls.len() != 1;
                match self.manifests.as_ref() {
                    Some(manifests) => {
                        let uri = resolve_playable_uri(track_id, stream, manifests);
                        Ok((uri, multipart.then_some(track_id)))
                    }
                    None if !multipart => Ok((stream.urls[0].clone(), None)),
                    None => Err("el servidor local de manifiestos no está disponible".to_owned()),
                }
            }
        }
    }

    fn unregister_manifest(&mut self, track_id: u64) {
        if let Some(manifests) = self.manifests.as_ref()
            && let Err(err) = manifests.unregister(track_id)
        {
            tracing::warn!("{err}");
        }
    }

    /// Reemplaza el manifiesto actual: da de baja el anterior salvo que sea el
    /// mismo `track_id` (en ese caso `resolve_uri` acaba de reescribirlo).
    fn replace_current_manifest(&mut self, new_manifest: Option<u64>) {
        let old = std::mem::replace(&mut self.current_manifest, new_manifest);
        if let Some(old_id) = old
            && Some(old_id) != new_manifest
        {
            self.unregister_manifest(old_id);
        }
    }

    /// Reemplaza el manifiesto de la pista siguiente: da de baja el anterior
    /// salvo que sea el mismo `track_id` recién registrado.
    fn replace_next_manifest(&mut self, new_manifest: Option<u64>) {
        let old = std::mem::replace(&mut self.next_manifest, new_manifest);
        if let Some(old_id) = old
            && Some(old_id) != new_manifest
        {
            self.unregister_manifest(old_id);
        }
    }

    fn retire_current_manifest(&mut self) {
        if let Some(track_id) = self.current_manifest.take() {
            self.unregister_manifest(track_id);
        }
    }

    fn retire_next_manifest(&mut self) {
        if let Some(track_id) = self.next_manifest.take() {
            self.unregister_manifest(track_id);
        }
    }

    fn retire_all_manifests(&mut self) {
        self.retire_current_manifest();
        self.retire_next_manifest();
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
        self.retire_all_manifests();
        self.emit(PlayerEvent::Error(UNEXPECTED_CLOSE_MESSAGE.to_owned()));
    }

    async fn kill_session(&mut self) {
        let _ = self.stop_session().await;
    }

    /// Mata y espera al hijo verificando su salida: `Ok(())` sólo si el
    /// proceso terminó (o ya había terminado antes del kill).
    async fn stop_session(&mut self) -> Result<(), String> {
        let Some(mut session) = self.session.take() else {
            return Ok(());
        };
        let kill_error = session.child.start_kill().err();
        match tokio::time::timeout(CHILD_EXIT_TIMEOUT, session.child.wait()).await {
            Ok(Ok(_status)) => Ok(()),
            Ok(Err(err)) => Err(match kill_error {
                Some(kill_error) => {
                    format!("no se pudo confirmar la salida de mpv: {err} (kill: {kill_error})")
                }
                None => format!("no se pudo confirmar la salida de mpv: {err}"),
            }),
            Err(_) => Err(format!(
                "mpv no terminó dentro de {} ms",
                CHILD_EXIT_TIMEOUT.as_millis()
            )),
        }
    }

    /// Limpieza de apagado: mata/verifica mpv y borra los manifiestos. El
    /// resultado se publica en el ack de `shutdown_blocking`.
    async fn cleanup(&mut self) -> Result<(), String> {
        self.active = false;
        self.paused = false;
        self.current_manifest = None;
        self.next_manifest = None;
        let mut errors = Vec::new();
        if let Err(err) = self.stop_session().await {
            tracing::warn!("{err}");
            errors.push(err);
        }
        if let Some(manifests) = self.manifests.take()
            && let Err(err) = manifests.cleanup_checked()
        {
            tracing::warn!("{err}");
            errors.push(err);
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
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
        let outcome = handle.shutdown_blocking(Duration::from_secs(2));
        assert_eq!(outcome, Ok(()));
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
        let outcome = handle.shutdown_blocking(Duration::from_secs(3));
        assert_eq!(outcome, Ok(()));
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

            pub async fn send_command_success(&mut self, request_id: u64) {
                self.send(json!({
                    "data": null,
                    "error": "success",
                    "request_id": request_id,
                }))
                .await;
            }

            pub async fn send_command_error(&mut self, request_id: u64, error: &str) {
                self.send(json!({
                    "data": null,
                    "error": error,
                    "request_id": request_id,
                }))
                .await;
            }

            pub async fn send_end_file(&mut self, reason: &str) {
                self.send(json!({ "event": "end-file", "reason": reason }))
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
                    json!({"command": ["get_property", prop], "request_id": id})
                );
                batch.push(value);
            }
            batch
        }

        /// Lee el par de `Play` (`loadfile replace` con request_id 8 +
        /// `set_property pause false`) salteando polls y devuelve la URI.
        pub async fn read_play_commands(conn: &mut FakeConn, timeout: Duration) -> String {
            let loadfile = conn
                .expect_command(timeout, |value| {
                    value["command"][0] == json!("loadfile")
                        && value["command"][2] == json!("replace")
                })
                .await;
            assert_eq!(loadfile["request_id"], json!(8));
            let uri = loadfile["command"][1]
                .as_str()
                .expect("uri de loadfile")
                .to_owned();
            assert_eq!(
                conn.read_cmd(timeout).await,
                json!({"command": ["set_property", "pause", false]})
            );
            uri
        }

        /// Lee el par de `SetNext` (`playlist-clear` + `loadfile append` con
        /// request_id 7) salteando polls y devuelve la URI.
        pub async fn read_set_next_commands(conn: &mut FakeConn, timeout: Duration) -> String {
            conn.expect_command(timeout, |value| {
                value["command"] == json!(["playlist-clear"])
            })
            .await;
            let append = conn.read_cmd(timeout).await;
            assert_eq!(append["command"][0], json!("loadfile"));
            assert_eq!(append["command"][2], json!("append"));
            assert_eq!(append["request_id"], json!(7));
            append["command"][1]
                .as_str()
                .expect("uri de loadfile")
                .to_owned()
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
            json!({
                "command": ["loadfile", r"C:\music\a.wav", "replace"],
                "request_id": 8
            })
        );
        assert_eq!(
            conn.read_cmd(Duration::from_secs(2)).await,
            json!({"command": ["set_property", "pause", false]})
        );
        // La respuesta exitosa del loadfile no emite eventos.
        conn.send_command_success(8).await;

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
            json!({"command": ["get_property", "pause"], "request_id": 3})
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
            json!({"command": ["get_property", "pause"], "request_id": 3})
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
            json!({"command": ["get_property", "time-pos"], "request_id": 1})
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
            json!({
                "command": ["loadfile", r"C:\music\b.wav", "append"],
                "request_id": 7
            })
        );
        conn.send_command_success(7).await;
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
            json!({
                "command": ["loadfile", r"C:\music\c.wav", "append"],
                "request_id": 7
            })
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
        let outcome = handle.shutdown_blocking(Duration::from_secs(3));
        assert_eq!(outcome, Ok(()));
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
            json!({
                "command": ["loadfile", r"C:\music\a.wav", "replace"],
                "request_id": 8
            })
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
            json!({
                "command": ["loadfile", r"C:\music\c.wav", "replace"],
                "request_id": 8
            })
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
        let outcome = handle.shutdown_blocking(Duration::from_secs(3));
        assert_eq!(outcome, Ok(()));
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
        let outcome = handle.shutdown_blocking(Duration::from_secs(2));
        assert_eq!(outcome, Ok(()));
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

    #[test]
    fn shutdown_ack_rechecks_flag_after_wakeup_without_signal() {
        let ack = Arc::new(ShutdownAck::default());
        let waiter = {
            let ack = Arc::clone(&ack);
            std::thread::spawn(move || {
                let started = Instant::now();
                let outcome = ack.wait(Duration::from_millis(300));
                (outcome, started.elapsed())
            })
        };
        std::thread::sleep(Duration::from_millis(60));
        // Despertar sin marcar el ack: mismo efecto que un wakeup espurio.
        ack.cv.notify_all();
        std::thread::sleep(Duration::from_millis(30));
        ack.cv.notify_all();
        let (outcome, elapsed) = waiter.join().unwrap();
        assert_eq!(outcome, None, "no debe confirmar sin señal");
        assert!(
            elapsed >= Duration::from_millis(260),
            "debe seguir esperando tras el despertar espurio: {elapsed:?}"
        );
    }

    #[test]
    fn shutdown_ack_signal_wakes_waiter_with_first_outcome() {
        let ack = Arc::new(ShutdownAck::default());
        let waiter = {
            let ack = Arc::clone(&ack);
            std::thread::spawn(move || ack.wait(Duration::from_secs(2)))
        };
        std::thread::sleep(Duration::from_millis(50));
        ack.signal(Err("falló la limpieza".to_owned()));
        assert_eq!(
            waiter.join().unwrap(),
            Some(Err("falló la limpieza".to_owned()))
        );
        // La primera señal manda; una segunda no la pisa.
        ack.signal(Ok(()));
        assert_eq!(
            ack.wait(Duration::ZERO),
            Some(Err("falló la limpieza".to_owned()))
        );
        let ok_ack = ShutdownAck::default();
        ok_ack.signal(Ok(()));
        assert_eq!(ok_ack.wait(Duration::ZERO), Some(Ok(())));
    }

    #[tokio::test]
    async fn shutdown_blocking_returns_err_on_timeout_without_ack() {
        let (tx, _rx) = unbounded_channel();
        let handle = PlayerHandle {
            cmds: tx,
            shutdown: Arc::new(ShutdownAck::default()),
            shutdown_requested: Arc::new(AtomicBool::new(false)),
        };
        let started = Instant::now();
        let result = handle.shutdown_blocking(Duration::from_millis(80));
        assert!(result.is_err(), "sin ack debe devolver Err: {result:?}");
        assert!(started.elapsed() >= Duration::from_millis(60));
        assert!(handle.shutdown_requested.load(Ordering::Relaxed));
    }

    #[cfg(windows)]
    fn multipart_stream(urls: &[&str]) -> StreamInfo {
        use crate::api::models::{DeliveredQuality, StreamCodec, StreamTier};
        StreamInfo {
            urls: urls.iter().map(|url| (*url).to_owned()).collect(),
            codec: StreamCodec::Flac,
            tier: StreamTier::Lossless,
            delivered: DeliveredQuality::default(),
        }
    }

    #[cfg(windows)]
    fn lock_file_exclusively(path: &Path) -> std::fs::File {
        use std::os::windows::fs::OpenOptionsExt;
        // share_mode(0): sin FILE_SHARE_DELETE, el borrado falla mientras siga abierto.
        std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(path)
            .expect("abrir archivo en exclusiva")
    }

    #[cfg(windows)]
    async fn manifest_status(uri: &str) -> reqwest::StatusCode {
        reqwest::get(uri).await.expect("GET manifiesto").status()
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn worker_maps_end_file_reasons_and_ignores_started_after_stop() {
        use serde_json::json;

        let cache = tempfile::tempdir().unwrap();
        let fake = FakePipe::new("endfile");
        let (handle, mut events) = spawn_player_with_options(
            fake_child_exe(),
            fake.pipe.clone(),
            Duration::from_secs(2),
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
            read_play_commands(&mut conn, Duration::from_secs(2)).await,
            r"C:\music\a.wav"
        );
        conn.send_command_success(8).await;
        conn.send_event("file-loaded").await;
        let got = wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(event, PlayerEvent::Started)
        })
        .await;
        assert_eq!(got, PlayerEvent::Started);

        // `redirect` (transición de playlist/HLS) se ignora y la pista sigue activa.
        conn.send_end_file("redirect").await;
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(
            events.try_recv().is_err(),
            "redirect no debe emitir eventos"
        );

        // `end-file` con reason error → Error de reproducción, sin TrackEnded,
        // y deja de consultar propiedades.
        conn.send(json!({
            "event": "end-file",
            "reason": "error",
            "error": "unrecognized file format",
        }))
        .await;
        let got = wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(
                event,
                PlayerEvent::Error(_) | PlayerEvent::TrackEnded | PlayerEvent::Started
            )
        })
        .await;
        assert_eq!(
            got,
            PlayerEvent::Error("mpv failed to play the track: unrecognized file format".to_owned())
        );
        conn.drain_quiet(Duration::from_millis(250)).await;
        assert!(
            conn.read_line(Duration::from_millis(900)).await.is_none(),
            "tras un fallo de carga no debe haber polling"
        );

        // Un Play nuevo vuelve a activar la pista.
        handle
            .cmds
            .send(PlayerCmd::Play {
                track_id: 2,
                source: PlaySource::Local(PathBuf::from(r"C:\music\b.wav")),
            })
            .unwrap();
        assert_eq!(
            read_play_commands(&mut conn, Duration::from_secs(2)).await,
            r"C:\music\b.wav"
        );
        conn.send_command_success(8).await;
        conn.send_event("file-loaded").await;
        let got = wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(event, PlayerEvent::Started)
        })
        .await;
        assert_eq!(got, PlayerEvent::Started);

        // Stop: los `file-loaded`/`end-file` encolados después se ignoran.
        handle.cmds.send(PlayerCmd::Stop).unwrap();
        conn.expect_command(Duration::from_secs(2), |value| {
            value["command"] == json!(["stop"])
        })
        .await;
        conn.send_event("file-loaded").await;
        conn.send_end_file("eof").await;
        conn.send_end_file("error").await;
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert!(
            events.try_recv().is_err(),
            "nada encolado tras Stop debe emitir eventos"
        );
        conn.drain_quiet(Duration::from_millis(250)).await;
        assert!(
            conn.read_line(Duration::from_millis(900)).await.is_none(),
            "un Started ignorado tras Stop no debe reactivar el polling"
        );

        // SetNext limpia la marca de Stop: el file-loaded del avance re-arma la pista.
        handle
            .cmds
            .send(PlayerCmd::SetNext {
                track_id: 3,
                source: PlaySource::Local(PathBuf::from(r"C:\music\c.wav")),
            })
            .unwrap();
        assert_eq!(
            read_set_next_commands(&mut conn, Duration::from_secs(2)).await,
            r"C:\music\c.wav"
        );
        conn.send_event("file-loaded").await;
        let got = wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(event, PlayerEvent::Started)
        })
        .await;
        assert_eq!(got, PlayerEvent::Started);
        assert_eq!(
            read_poll_batch(&mut conn, Duration::from_secs(2))
                .await
                .len(),
            6,
            "el polling debe reanudarse tras SetNext + file-loaded"
        );

        let outcome = handle.shutdown_blocking(Duration::from_secs(3));
        assert_eq!(outcome, Ok(()));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn worker_reports_play_and_next_failures_from_command_replies() {
        let cache = tempfile::tempdir().unwrap();
        let fake = FakePipe::new("failures");
        let (handle, mut events) = spawn_player_with_options(
            fake_child_exe(),
            fake.pipe.clone(),
            Duration::from_secs(2),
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
            read_play_commands(&mut conn, Duration::from_secs(2)).await,
            r"C:\music\a.wav"
        );

        // Falla el loadfile (request_id 8) → Error y deja de estar activo.
        conn.send_command_error(8, "unrecognized file format").await;
        let got = wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(event, PlayerEvent::Error(_) | PlayerEvent::Started)
        })
        .await;
        assert_eq!(
            got,
            PlayerEvent::Error("mpv failed to load the track: unrecognized file format".to_owned())
        );
        conn.drain_quiet(Duration::from_millis(250)).await;
        assert!(
            conn.read_line(Duration::from_millis(900)).await.is_none(),
            "tras fallar la carga no debe haber polling"
        );

        // Play exitoso: la respuesta success (request_id 8) no emite eventos.
        handle
            .cmds
            .send(PlayerCmd::Play {
                track_id: 2,
                source: PlaySource::Local(PathBuf::from(r"C:\music\b.wav")),
            })
            .unwrap();
        assert_eq!(
            read_play_commands(&mut conn, Duration::from_secs(2)).await,
            r"C:\music\b.wav"
        );
        conn.send_command_success(8).await;
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(
            events.try_recv().is_err(),
            "el éxito de Play no emite eventos"
        );

        // SetNext que falla (request_id 7) → NextFailed.
        handle
            .cmds
            .send(PlayerCmd::SetNext {
                track_id: 3,
                source: PlaySource::Local(PathBuf::from(r"C:\music\c.wav")),
            })
            .unwrap();
        assert_eq!(
            read_set_next_commands(&mut conn, Duration::from_secs(2)).await,
            r"C:\music\c.wav"
        );
        conn.send_command_error(7, "loading failed").await;
        let got = wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(event, PlayerEvent::NextFailed(_))
        })
        .await;
        assert_eq!(
            got,
            PlayerEvent::NextFailed(
                "mpv failed to queue the next track: loading failed".to_owned()
            )
        );

        // SetNext exitoso (request_id 7 success) no emite NextFailed ni otro evento.
        handle
            .cmds
            .send(PlayerCmd::SetNext {
                track_id: 4,
                source: PlaySource::Local(PathBuf::from(r"C:\music\d.wav")),
            })
            .unwrap();
        assert_eq!(
            read_set_next_commands(&mut conn, Duration::from_secs(2)).await,
            r"C:\music\d.wav"
        );
        conn.send_command_success(7).await;
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(
            events.try_recv().is_err(),
            "el éxito de SetNext no emite eventos"
        );

        let outcome = handle.shutdown_blocking(Duration::from_secs(3));
        assert_eq!(outcome, Ok(()));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn worker_retires_manifests_on_stop_eof_replace_and_failure() {
        use serde_json::json;

        let cache = tempfile::tempdir().unwrap();
        let fake = FakePipe::new("manifests");
        let (handle, mut events) = spawn_player_with_options(
            fake_child_exe(),
            fake.pipe.clone(),
            Duration::from_secs(2),
            cache.path().to_path_buf(),
            egui::Context::default(),
        );
        let manifest_file = |id: u64| cache.path().join("manifests").join(format!("{id}.m3u8"));
        let multi = |prefix: &str| {
            let a = format!("https://cdn.example/{prefix}a.flac");
            let b = format!("https://cdn.example/{prefix}b.flac");
            PlaySource::Stream(multipart_stream(&[a.as_str(), b.as_str()]))
        };

        // Play multiparte 10 → 10.m3u8 registrado y servido.
        handle
            .cmds
            .send(PlayerCmd::Play {
                track_id: 10,
                source: multi("10"),
            })
            .unwrap();
        let mut conn = fake.accept().await;
        let uri10 = read_play_commands(&mut conn, Duration::from_secs(2)).await;
        assert!(uri10.ends_with("/10.m3u8"), "{uri10}");
        assert!(manifest_file(10).is_file());
        assert_eq!(manifest_status(&uri10).await, reqwest::StatusCode::OK);
        conn.send_command_success(8).await;
        conn.send_event("file-loaded").await;
        wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(event, PlayerEvent::Started)
        })
        .await;

        // SetNext 11 → servido; SetNext 12 reemplaza → se retira 11.
        handle
            .cmds
            .send(PlayerCmd::SetNext {
                track_id: 11,
                source: multi("11"),
            })
            .unwrap();
        let uri11 = read_set_next_commands(&mut conn, Duration::from_secs(2)).await;
        assert!(uri11.ends_with("/11.m3u8"), "{uri11}");
        assert!(manifest_file(11).is_file());
        assert_eq!(manifest_status(&uri11).await, reqwest::StatusCode::OK);

        handle
            .cmds
            .send(PlayerCmd::SetNext {
                track_id: 12,
                source: multi("12"),
            })
            .unwrap();
        let uri12 = read_set_next_commands(&mut conn, Duration::from_secs(2)).await;
        assert!(uri12.ends_with("/12.m3u8"), "{uri12}");
        assert!(
            !manifest_file(11).exists(),
            "SetNext reemplazado debe borrar el manifiesto anterior"
        );
        assert_eq!(
            manifest_status(&uri11).await,
            reqwest::StatusCode::NOT_FOUND
        );
        assert!(manifest_file(12).is_file());
        assert!(
            manifest_file(10).is_file(),
            "el manifiesto actual sigue servido"
        );

        // ClearNext retira el siguiente (12); el actual (10) sigue servido.
        handle.cmds.send(PlayerCmd::ClearNext).unwrap();
        conn.expect_command(Duration::from_secs(2), |value| {
            value["command"] == json!(["playlist-clear"])
        })
        .await;
        assert!(!manifest_file(12).exists());
        assert_eq!(
            manifest_status(&uri12).await,
            reqwest::StatusCode::NOT_FOUND
        );
        assert_eq!(manifest_status(&uri10).await, reqwest::StatusCode::OK);

        // SetNext 13 + EOF de 10: se retira 10; el siguiente (13) queda servido
        // para el avance sin cortes y pasa a ser el actual.
        handle
            .cmds
            .send(PlayerCmd::SetNext {
                track_id: 13,
                source: multi("13"),
            })
            .unwrap();
        let uri13 = read_set_next_commands(&mut conn, Duration::from_secs(2)).await;
        conn.send_end_file("eof").await;
        let got = wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(event, PlayerEvent::TrackEnded | PlayerEvent::Error(_))
        })
        .await;
        assert_eq!(got, PlayerEvent::TrackEnded);
        assert!(
            !manifest_file(10).exists(),
            "EOF debe retirar el manifiesto de la pista terminada"
        );
        assert_eq!(
            manifest_status(&uri10).await,
            reqwest::StatusCode::NOT_FOUND
        );
        assert_eq!(
            manifest_status(&uri13).await,
            reqwest::StatusCode::OK,
            "el siguiente encolado sigue servido para el avance sin cortes"
        );
        conn.send_event("file-loaded").await;
        wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(event, PlayerEvent::Started)
        })
        .await;

        // Stop retira el actual (13).
        handle.cmds.send(PlayerCmd::Stop).unwrap();
        conn.expect_command(Duration::from_secs(2), |value| {
            value["command"] == json!(["stop"])
        })
        .await;
        assert!(!manifest_file(13).exists());
        assert_eq!(
            manifest_status(&uri13).await,
            reqwest::StatusCode::NOT_FOUND
        );

        // Play reemplaza al actual: 14 se retira cuando entra 15.
        handle
            .cmds
            .send(PlayerCmd::Play {
                track_id: 14,
                source: multi("14"),
            })
            .unwrap();
        let uri14 = read_play_commands(&mut conn, Duration::from_secs(2)).await;
        assert_eq!(manifest_status(&uri14).await, reqwest::StatusCode::OK);
        handle
            .cmds
            .send(PlayerCmd::Play {
                track_id: 15,
                source: multi("15"),
            })
            .unwrap();
        let uri15 = read_play_commands(&mut conn, Duration::from_secs(2)).await;
        assert!(
            !manifest_file(14).exists(),
            "Play debe retirar el manifiesto de la pista anterior"
        );
        assert_eq!(
            manifest_status(&uri14).await,
            reqwest::StatusCode::NOT_FOUND
        );
        assert_eq!(manifest_status(&uri15).await, reqwest::StatusCode::OK);

        // Fallo de reproducción (end-file error) retira el actual (15).
        conn.send_event("file-loaded").await;
        wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(event, PlayerEvent::Started)
        })
        .await;
        conn.send_end_file("error").await;
        let got = wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(event, PlayerEvent::Error(_) | PlayerEvent::TrackEnded)
        })
        .await;
        assert!(matches!(got, PlayerEvent::Error(_)));
        assert!(
            !manifest_file(15).exists(),
            "un fallo de reproducción debe retirar el manifiesto actual"
        );
        assert_eq!(
            manifest_status(&uri15).await,
            reqwest::StatusCode::NOT_FOUND
        );

        // Play 16 multiparte y caída de mpv (pipe cerrado): se retira 16.
        handle
            .cmds
            .send(PlayerCmd::Play {
                track_id: 16,
                source: multi("16"),
            })
            .unwrap();
        let uri16 = read_play_commands(&mut conn, Duration::from_secs(2)).await;
        assert_eq!(manifest_status(&uri16).await, reqwest::StatusCode::OK);
        drop(conn);
        let got = wait_event(&mut events, Duration::from_secs(3), |event| {
            matches!(event, PlayerEvent::Error(_))
        })
        .await;
        assert_eq!(
            got,
            PlayerEvent::Error("mpv closed unexpectedly".to_owned())
        );
        assert!(
            !manifest_file(16).exists(),
            "la caída de mpv debe retirar el manifiesto actual"
        );
        assert_eq!(
            manifest_status(&uri16).await,
            reqwest::StatusCode::NOT_FOUND
        );

        let outcome = handle.shutdown_blocking(Duration::from_secs(3));
        assert_eq!(outcome, Ok(()));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn shutdown_blocking_reports_manifest_cleanup_failure() {
        let cache = tempfile::tempdir().unwrap();
        let fake = FakePipe::new("cleanup-fail");
        let (handle, _events) = spawn_player_with_options(
            fake_child_exe(),
            fake.pipe.clone(),
            Duration::from_secs(2),
            cache.path().to_path_buf(),
            egui::Context::default(),
        );
        handle
            .cmds
            .send(PlayerCmd::Play {
                track_id: 21,
                source: PlaySource::Stream(multipart_stream(&[
                    "https://cdn.example/21a.flac",
                    "https://cdn.example/21b.flac",
                ])),
            })
            .unwrap();
        let mut conn = fake.accept().await;
        let uri = read_play_commands(&mut conn, Duration::from_secs(2)).await;
        assert!(uri.ends_with("/21.m3u8"), "{uri}");
        let file = cache.path().join("manifests").join("21.m3u8");
        assert!(file.is_file());

        // Bloquear el archivo impide el borrado en Windows.
        let lock = lock_file_exclusively(&file);
        let result = handle.shutdown_blocking(Duration::from_secs(3));
        let message = result.expect_err("el apagado debe informar el error de limpieza");
        assert!(message.contains("21.m3u8"), "mensaje poco claro: {message}");
        assert!(file.exists());
        drop(lock);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn play_retries_once_after_stale_session_write_failure() {
        let cache = tempfile::tempdir().unwrap();
        let pipe = FakePipe::new("retry");
        let pipe_name = pipe.pipe.clone();
        let mpv = fake_child_exe();
        let (event_tx, mut events) = unbounded_channel();
        let mut worker = Worker::new(
            mpv.clone(),
            pipe_name,
            Duration::from_secs(2),
            cache.path().to_path_buf(),
            event_tx,
            egui::Context::default(),
            Arc::new(AtomicBool::new(false)),
        );

        // Sesión obsoleta: el pipe fue desconectado del lado servidor, pero el
        // worker todavía no procesó `IpcMsg::Closed`.
        let dead = FakePipe::new("retry-dead");
        let dead_pipe = dead.pipe.clone();
        let server = dead.server;
        let (client, ()) = tokio::join!(
            mpv::connect_pipe(&dead_pipe, Duration::from_secs(1)),
            async {
                server.connect().await.expect("connect del pipe muerto");
            }
        );
        server.disconnect().expect("desconectar pipe muerto");
        drop(server);
        let client = client.expect("conectar pipe muerto");
        let (read_half, write_half) = tokio::io::split(client);
        drop(read_half);
        let (_ipc_tx, ipc_rx) = unbounded_channel();
        let child = tokio::process::Command::new(&mpv)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("spawn hijo inerte");
        worker.session = Some(Session {
            child,
            writer: write_half,
            ipc_rx,
        });
        worker.active = true;

        let keep_going = worker
            .handle_cmd(PlayerCmd::Play {
                track_id: 1,
                source: PlaySource::Local(PathBuf::from(r"C:\music\a.wav")),
            })
            .await;
        assert!(keep_going);
        assert!(
            worker.session.is_some(),
            "debe relanzar mpv tras cerrar la sesión obsoleta"
        );
        assert!(worker.active, "el reintento exitoso deja la pista activa");

        // Primer evento: el Error de la sesión obsoleta; ningún Unavailable.
        let first = wait_event(&mut events, Duration::from_secs(2), |_| true).await;
        assert_eq!(
            first,
            PlayerEvent::Error("mpv closed unexpectedly".to_owned())
        );
        assert!(events.try_recv().is_err());

        // El reintento llegó al pipe nuevo con un único Play (no se bombea IPC
        // en este test unitario: `handle_cmd` se llama directo sobre el Worker).
        let mut conn = pipe.accept().await;
        assert_eq!(
            read_play_commands(&mut conn, Duration::from_secs(2)).await,
            r"C:\music\a.wav"
        );

        // Un Play posterior sobre la sesión nueva escribe una sola vez, sin reintentos.
        let keep_going = worker
            .handle_cmd(PlayerCmd::Play {
                track_id: 2,
                source: PlaySource::Local(PathBuf::from(r"C:\music\b.wav")),
            })
            .await;
        assert!(keep_going);
        assert_eq!(
            read_play_commands(&mut conn, Duration::from_secs(2)).await,
            r"C:\music\b.wav"
        );
        assert!(
            events.try_recv().is_err(),
            "una escritura exitosa no emite Error ni reintenta"
        );

        assert_eq!(worker.cleanup().await, Ok(()));
    }
}
