//! Reproductor de audio: worker dedicado que controla un proceso `mpv` por
//! IPC local (named pipe en Windows, socket Unix en Linux/macOS; JSON por
//! línea) y sirve manifiestos HLS locales para FLAC multiparte.
//!
//! El worker corre en su propio hilo con un runtime tokio propio. La UI sólo
//! envía [`PlayerCmd`] por el canal de comandos y recibe [`PlayerEvent`] por el
//! canal de eventos (con `ctx.request_repaint()` después de cada uno).
//!
//! Identidad de entradas de la playlist: cada intento de `Play` y de `SetNext`
//! lleva su propio `request_id` incremental (`>= CMD_LOAD_BASE`), y mpv responde
//! `data.playlist_entry_id`; cada reply se aplica sólo al intento que coincide
//! (los replies viejos se ignoran). `start-file` trae `playlist_entry_id` y se
//! asocia al siguiente `file-loaded` (que en mpv 0.41/0.42 no trae id). Los
//! `end-file` traen `playlist_entry_id` y los redirects de playlists (`.m3u`)
//! traen `playlist_entry_id` + `playlist_insert_id`: el worker actualiza la
//! identidad de la entrada actual y descarta eventos de entradas reemplazadas.
//! Si un evento no trae id, se cae a la semántica de generación actual.
//!
//! Confirmación de `SetNext`: el éxito no emite evento (el controlador confirma
//! la precarga cuando llega `Started`); un rechazo del intento vigente emite
//! [`PlayerEvent::NextFailed`] y retira su registro.
//!
//! Manifiestos lingering: cuando se retira la entrada siguiente de la cola
//! (`ClearNext`, `SetNext` que reemplaza), su registro de manifiesto no se
//! revoca de inmediato sino que pasa a `lingering` (la URL se sigue sirviendo)
//! porque mpv conserva la entrada actual en `playlist-clear` y pudo haber
//! avanzado a ella antes de que el worker procesara el EOF anterior. Si un
//! evento (`start-file`/`end-file`/redirect) referencia el id de una entrada
//! lingering, se la promueve a actual; los lingering se purgan al confirmarse
//! que no se necesitan, en `Stop`/apagado o al superar un tope chico.

mod manifest;
mod mpv;

use std::collections::HashSet;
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
/// Deadline por lote de escritura al pipe de mpv (si mpv deja de leer).
const WRITE_TIMEOUT: Duration = Duration::from_secs(2);
/// Cada cuánto se chequea la bandera de apagado durante una escritura pendiente.
const WRITE_CANCEL_TICK: Duration = Duration::from_millis(50);
/// Tope de entradas retiradas de la cola que se conservan servidas
/// (`lingering`) por si mpv las necesita durante un reemplazo.
const MAX_LINGERING_ENTRIES: usize = 4;
/// `CREATE_NO_WINDOW` de Win32: evita que parpadee una consola al lanzar mpv.
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const UNEXPECTED_CLOSE_MESSAGE: &str = "mpv closed unexpectedly";

/// Origen de una pista: stream de TIDAL (URLs directas o FLAC multiparte) o
/// archivo local (descargas / reproducción local).
#[allow(dead_code)] // Lo construye el controlador de reproducción (Task 10).
#[derive(Clone, Debug, PartialEq)]
pub enum PlaySource {
    Stream(StreamInfo),
    Local(PathBuf),
}

#[allow(dead_code)] // Lo envía la UI; el worker maneja todos los comandos.
#[derive(Debug)]
pub enum PlayerCmd {
    Play {
        track_id: u64,
        source: PlaySource,
        /// App-assigned playback token echoed on `PlayerEvent::Started`.
        token: u64,
    },
    SetNext {
        track_id: u64,
        source: PlaySource,
        /// App-assigned token for the prefetched entry, echoed if it starts
        /// (gaplessly or after a media-error auto-advance).
        token: u64,
    },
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
    /// `file-loaded` for the entry started by `Play`/`SetNext` carrying
    /// `token`; the app matches it against its current expected playback token.
    Started {
        token: u64,
    },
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

/// Estado compartido entre `PlayerHandle` y el worker para el apagado. En
/// tests además cuenta las escrituras que quedaron pendientes para poder
/// sincronizar el test de cancelación.
#[derive(Default)]
struct ShutdownControl {
    requested: AtomicBool,
    #[cfg(test)]
    pending_writes: std::sync::atomic::AtomicUsize,
}

impl ShutdownControl {
    fn request(&self) {
        self.requested.store(true, Ordering::Relaxed);
    }

    fn is_requested(&self) -> bool {
        self.requested.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    fn enter_pending_write(&self) {
        self.pending_writes.fetch_add(1, Ordering::SeqCst);
    }

    #[cfg(test)]
    fn leave_pending_write(&self) {
        self.pending_writes.fetch_sub(1, Ordering::SeqCst);
    }

    #[cfg(test)]
    fn pending_writes(&self) -> usize {
        self.pending_writes.load(Ordering::SeqCst)
    }
}

/// Ack de apagado: el worker publica el resultado de la limpieza (matar mpv +
/// borrar manifiestos) recién cuando terminó.
#[derive(Default)]
struct ShutdownAck {
    outcome: Mutex<Option<Result<(), String>>>,
    cv: Condvar,
    /// Cuántos hilos entraron a `wait` (handshake determinista de tests).
    #[cfg(test)]
    wait_entered: std::sync::atomic::AtomicUsize,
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
    /// espera porque `wait_timeout_while` vuelve a chequear el estado en loop.
    fn wait(&self, timeout: Duration) -> Option<Result<(), String>> {
        let slot = self
            .outcome
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        #[cfg(test)]
        self.wait_entered.fetch_add(1, Ordering::SeqCst);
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
    shutdown_control: Arc<ShutdownControl>,
}

#[allow(dead_code)] // Lo llama el cierre de la app (Tasks 10/21).
impl PlayerHandle {
    /// Envía `Shutdown` y espera hasta `timeout` a que el worker confirme que
    /// mató mpv y borró los manifiestos. Devuelve `Ok(())` sólo si el worker
    /// confirmó la limpieza completa; `Err` si hubo un fallo de limpieza o si
    /// venció el timeout. La bandera compartida permite abortar también una
    /// conexión o escritura al pipe de mpv en curso.
    pub fn shutdown_blocking(&self, timeout: Duration) -> Result<(), String> {
        self.shutdown_control.request();
        let _ = self.cmds.send(PlayerCmd::Shutdown);
        self.shutdown.wait(timeout).unwrap_or_else(|| {
            Err(format!(
                "timeout esperando la confirmación de apagado ({} ms)",
                timeout.as_millis()
            ))
        })
    }
}

#[cfg(test)]
impl PlayerHandle {
    /// Test-only handle backed by plain channels (no worker thread, no mpv).
    /// Returns `(handle, command_rx, event_tx, event_rx)`: tests keep
    /// `command_rx` alive to inspect controller commands and `event_tx` to
    /// simulate player events.
    pub(crate) fn test_pair() -> (
        Self,
        UnboundedReceiver<PlayerCmd>,
        UnboundedSender<PlayerEvent>,
        UnboundedReceiver<PlayerEvent>,
    ) {
        let (cmds, cmd_rx) = unbounded_channel();
        let (event_tx, event_rx) = unbounded_channel();
        let handle = Self {
            cmds,
            shutdown: Arc::new(ShutdownAck::default()),
            shutdown_control: Arc::new(ShutdownControl::default()),
        };
        (handle, cmd_rx, event_tx, event_rx)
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
    let shutdown_control = Arc::new(ShutdownControl::default());
    let ack = Arc::clone(&shutdown);
    let shutdown_flag = Arc::clone(&shutdown_control);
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
            shutdown_control,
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
    shutdown_control: Arc<ShutdownControl>,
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
            shutdown_control,
        );
        worker.run(cmd_rx).await
    });
    runtime.shutdown_timeout(Duration::from_millis(500));
    ack_guard.finish(outcome);
}

enum IpcMsg {
    Parsed(mpv::IpcMessage),
    Closed,
}

/// Sesión viva de mpv: proceso hijo, mitad de escritura del pipe y canal por
/// el que la tarea lectora entrega mensajes ya parseados.
struct Session {
    child: Child,
    writer: WriteHalf<PipeClient>,
    ipc_rx: UnboundedReceiver<IpcMsg>,
}

/// Entrada siguiente encolada con `SetNext`: su intento de IPC y su registro
/// de manifiesto propios (independientes de los de la entrada actual).
struct NextEntry {
    request_id: u64,
    entry_id: Option<u64>,
    manifest: Option<u64>,
    /// App-assigned token echoed if this entry becomes the current one.
    token: u64,
}

/// Intento de `Play` vigente esperando el reply de su `loadfile replace`.
struct PendingPlay {
    request_id: u64,
    /// `request_id` del `next` vigente al enviar este Play: si el replace se
    /// acepta y `next` sigue siendo ese mismo intento, mpv descartó la cola.
    clears_next: Option<u64>,
}

/// Entrada retirada de la cola (`next` pasado a lingering) que se conserva
/// servida/identificada por si mpv ya la había hecho actual.
struct LingeringEntry {
    /// `request_id` del `append` si su reply aún no llegó al retirarla.
    request_id: Option<u64>,
    entry_id: Option<u64>,
    registration: Option<u64>,
    /// Token de la entrada original, preservado por si mpv ya la hizo actual.
    token: u64,
}

/// Hijo cuya salida no se pudo confirmar todavía. Se retiene para reintentar
/// la confirmación en el apagado verificado.
struct UnconfirmedChild {
    child: Child,
    error: String,
}

/// Error de `launch_session`: si el hijo llegó a lanzarse pero el pipe no
/// conectó, se devuelve para terminarlo de forma acotada y retenerlo si su
/// salida no se confirma.
enum LaunchError {
    Message(String),
    ChildNotConnected { message: String, child: Box<Child> },
}

async fn launch_session(
    mpv_path: &Path,
    pipe_name: &str,
    connect_timeout: Duration,
    shutdown_control: &ShutdownControl,
    prepared_ipc_dir: Option<mpv::PreparedIpcDir>,
) -> Result<Session, LaunchError> {
    if mpv_path.as_os_str().is_empty() {
        return Err(LaunchError::Message(format!(
            "no se encontró mpv; instalá mpv o colocá {} en la carpeta de la app",
            mpv::mpv_binary_name()
        )));
    }
    if !mpv::is_executable_file(mpv_path) {
        return Err(LaunchError::Message(format!(
            "no se encontró el ejecutable de mpv en {}",
            mpv_path.display()
        )));
    }
    let mut command = Command::new(mpv_path);
    command
        .args(mpv::mpv_args(pipe_name))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Grupo propio para poder terminar también a hijos de wrappers que no
        // hacen exec de mpv cuando falla la verificación del peer.
        command.process_group(0);
    }
    #[cfg(windows)]
    command.creation_flags(CREATE_NO_WINDOW);

    let child = command.spawn().map_err(|err| {
        mpv::cleanup_ipc_endpoint(pipe_name, prepared_ipc_dir.as_ref());
        LaunchError::Message(format!(
            "no se pudo iniciar mpv ({}): {err}",
            mpv_path.display()
        ))
    })?;
    let client = match connect_or_cancel(pipe_name, connect_timeout, shutdown_control).await {
        Ok(client) => client,
        Err(message) => {
            return Err(LaunchError::ChildNotConnected {
                message,
                child: Box::new(child),
            });
        }
    };

    #[cfg(unix)]
    {
        let skip_peer_check = {
            #[cfg(test)]
            {
                mpv::is_fake_test_endpoint(pipe_name)
            }
            #[cfg(not(test))]
            {
                false
            }
        };
        if !skip_peer_check {
            let expected_pid = match child.id() {
                Some(pid) => pid,
                None => {
                    return Err(LaunchError::ChildNotConnected {
                        message:
                            "no se pudo obtener el PID del proceso mpv para validar el socket IPC"
                                .to_owned(),
                        child: Box::new(child),
                    });
                }
            };
            if let Err(message) = mpv::verify_socket_peer_is_pid(&client, expected_pid) {
                return Err(LaunchError::ChildNotConnected {
                    message,
                    child: Box::new(child),
                });
            }
        }
    }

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
                    if let Some(message) = mpv::parse_ipc_message(&line)
                        && ipc_tx.send(IpcMsg::Parsed(message)).is_err()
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
    shutdown_control: &ShutdownControl,
) -> Result<PipeClient, String> {
    let connect = mpv::connect_pipe(pipe_name, connect_timeout);
    tokio::pin!(connect);
    loop {
        tokio::select! {
            result = &mut connect => return result,
            _ = tokio::time::sleep(Duration::from_millis(50)) => {
                if shutdown_control.is_requested() {
                    return Err("apagado solicitado mientras se conectaba mpv".to_owned());
                }
            }
        }
    }
}

/// Motivo por el que no se pudo completar una escritura al pipe de mpv.
#[derive(Debug)]
enum WriteFailure {
    Io(std::io::Error),
    /// mpv dejó de drenar el pipe y se agotó el deadline de escritura.
    TimedOut,
    /// Se pidió el apagado mientras la escritura seguía pendiente.
    Shutdown,
}

impl std::fmt::Display for WriteFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WriteFailure::Io(err) => write!(formatter, "{err}"),
            WriteFailure::TimedOut => write!(
                formatter,
                "timeout de {} ms escribiendo al pipe de mpv",
                WRITE_TIMEOUT.as_millis()
            ),
            WriteFailure::Shutdown => write!(formatter, "apagado solicitado"),
        }
    }
}

/// Escribe `lines` con deadline absoluto (`now + WRITE_TIMEOUT`).
async fn write_all_lines(
    writer: &mut WriteHalf<PipeClient>,
    lines: &[String],
    shutdown_control: &ShutdownControl,
) -> Result<(), WriteFailure> {
    write_all_lines_until(
        writer,
        lines,
        shutdown_control,
        tokio::time::Instant::now() + WRITE_TIMEOUT,
    )
    .await
}

/// Escribe `lines` en el pipe con deadline absoluto `deadline` y cancelación
/// por apagado. La expiración tiene prioridad sobre el éxito: un lote ya
/// vencido nunca devuelve `Ok(())`, aunque el pipe se vuelva escribible en ese
/// instante; un lote que completa antes del deadline sí devuelve `Ok(())`.
/// Un timeout con escritura parcial lo trata el llamador igual que un error
/// (cierra la sesión).
async fn write_all_lines_until(
    writer: &mut WriteHalf<PipeClient>,
    lines: &[String],
    shutdown_control: &ShutdownControl,
    deadline: tokio::time::Instant,
) -> Result<(), WriteFailure> {
    let write = async {
        for line in lines {
            writer
                .write_all(line.as_bytes())
                .await
                .map_err(WriteFailure::Io)?;
        }
        writer.flush().await.map_err(WriteFailure::Io)
    };
    tokio::pin!(write);
    #[cfg(test)]
    let mut counted_pending = false;
    loop {
        if tokio::time::Instant::now() >= deadline {
            #[cfg(test)]
            if counted_pending {
                shutdown_control.leave_pending_write();
            }
            return Err(WriteFailure::TimedOut);
        }
        if shutdown_control.is_requested() {
            #[cfg(test)]
            if counted_pending {
                shutdown_control.leave_pending_write();
            }
            return Err(WriteFailure::Shutdown);
        }
        let wake_at = (tokio::time::Instant::now() + WRITE_CANCEL_TICK).min(deadline);
        tokio::select! {
            biased;
            _ = tokio::time::sleep_until(wake_at) => {
                // El write sigue pendiente al despertar por el tick: queda
                // registrado como escritura bloqueada para los tests.
                #[cfg(test)]
                if !counted_pending {
                    shutdown_control.enter_pending_write();
                    counted_pending = true;
                }
            }
            result = &mut write => {
                #[cfg(test)]
                if counted_pending {
                    shutdown_control.leave_pending_write();
                }
                if tokio::time::Instant::now() >= deadline {
                    return Err(WriteFailure::TimedOut);
                }
                return result;
            }
        }
    }
}

fn apply_volume_delta(base: u8, delta: i8) -> u8 {
    (i16::from(base) + i16::from(delta)).clamp(0, 100) as u8
}

/// Resultado de escribir un lote de comandos al pipe de mpv.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SendOutcome {
    Sent,
    /// Fallo real de pipe/sesión: la sesión ya se cerró como inesperada.
    Failed,
    /// El apagado canceló la escritura pendiente: la sesión se cerró en
    /// silencio y el intento en curso no debe reintentarse.
    Cancelled,
}

struct Worker {
    mpv_path: PathBuf,
    pipe_name: String,
    /// Identidad del directorio IPC preparado por este worker (None hasta prepararlo).
    prepared_ipc_dir: Option<mpv::PreparedIpcDir>,
    connect_timeout: Duration,
    manifests: Option<ManifestServer>,
    event_tx: UnboundedSender<PlayerEvent>,
    ctx: egui::Context,
    session: Option<Session>,
    /// Polling de propiedades: entre `Play`/`Started` y `Stop`/`TrackEnded`/fallo/cierre.
    active: bool,
    /// Último estado de pausa conocido de mpv.
    paused: bool,
    /// Lo activa `Stop`: ignora `Started`/`TrackEnded`/errores encolados de la
    /// sesión anterior. Se limpia con `Play` y `SetNext`.
    stop_requested: bool,
    /// Último volumen conocido/deseado, para reaplicarlo si mpv se relanza.
    desired_volume: Option<u8>,
    /// `playlist_entry_id` de la entrada actual, si mpv lo informó.
    current_entry: Option<u64>,
    /// Token de la entrada actual (del `Play` o del `SetNext` promovido),
    /// emitido con el próximo `Started` que confirme esa entrada.
    current_token: Option<u64>,
    /// Registro de manifiesto multiparte de la entrada actual.
    current_manifest: Option<u64>,
    /// Hay una entrada actual viva en mpv (cargando o reproduciendo). Separado
    /// de `active`: tras el EOF de A y antes de `Started` de B, `active` es
    /// false pero B sigue viva y un fallo de carga de B debe informarse.
    current_live: bool,
    /// `request_id` de la siguiente promovida a actual cuyo reply de `append`
    /// todavía no llegó (para aprender su `playlist_entry_id`).
    current_pending_load: Option<u64>,
    /// Entrada siguiente encolada con `SetNext` (si hay).
    next: Option<NextEntry>,
    /// Próximo `request_id` para un intento de `Play` o `SetNext` (incremental).
    request_seq: u64,
    /// Intento de `Play` vigente esperando el reply de su `loadfile replace`.
    play_pending: Option<PendingPlay>,
    /// `playlist_entry_id` del último `start-file`: identifica al próximo
    /// `file-loaded` (que en mpv 0.41/0.42 no trae id).
    start_hint: Option<u64>,
    /// Un `start-file` de una entrada ya superada llegó después de su reemplazo:
    /// el próximo `file-loaded` sin id ni `start-file` es de esa entrada vieja
    /// y debe ignorarse (en vez de emitirse como `Started` de la nueva).
    stale_start_hint: bool,
    /// Entradas retiradas de la cola que se conservan servidas/identificadas.
    lingering_entries: Vec<LingeringEntry>,
    /// `playlist_entry_id` de entradas reemplazadas/terminadas: sus eventos
    /// encolados se ignoran.
    stale_entries: HashSet<u64>,
    /// Hijos cuya salida no se pudo confirmar; el apagado verificado los
    /// reintenta y no devuelve `Ok` hasta confirmarlos.
    unconfirmed_children: Vec<UnconfirmedChild>,
    /// Bandera de apagado compartida (y hook de escrituras pendientes en tests).
    shutdown_control: Arc<ShutdownControl>,
    /// Hook de test: hace fallar una única confirmación de salida de hijo.
    #[cfg(test)]
    fail_next_termination: AtomicBool,
    /// Hook de test: cuántas veces se intentó lanzar mpv desde `ensure_session`.
    #[cfg(test)]
    launch_attempts: usize,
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
        shutdown_control: Arc<ShutdownControl>,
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
            prepared_ipc_dir: None,
            connect_timeout,
            manifests,
            event_tx,
            ctx,
            session: None,
            active: false,
            paused: false,
            stop_requested: false,
            desired_volume: None,
            current_entry: None,
            current_token: None,
            current_manifest: None,
            current_live: false,
            current_pending_load: None,
            next: None,
            request_seq: mpv::CMD_LOAD_BASE,
            play_pending: None,
            start_hint: None,
            stale_start_hint: false,
            lingering_entries: Vec::new(),
            stale_entries: HashSet::new(),
            unconfirmed_children: Vec::new(),
            shutdown_control,
            #[cfg(test)]
            fail_next_termination: AtomicBool::new(false),
            #[cfg(test)]
            launch_attempts: 0,
        }
    }

    fn emit(&self, event: PlayerEvent) {
        let _ = self.event_tx.send(event);
        self.ctx.request_repaint();
    }

    fn allocate_request_id(&mut self) -> u64 {
        let request_id = self.request_seq;
        self.request_seq = self.request_seq.saturating_add(1);
        request_id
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
                        let _ = self
                            .send_lines(&mpv::poll_lines(self.active, self.paused))
                            .await;
                    }
                }
            }
        }
        self.cleanup().await
    }

    async fn handle_ipc(&mut self, msg: Option<IpcMsg>) {
        match msg {
            Some(IpcMsg::Parsed(message)) => self.handle_ipc_message(message),
            Some(IpcMsg::Closed) | None => {
                if self.session.is_some() {
                    self.close_unexpectedly().await;
                }
            }
        }
    }

    fn handle_ipc_message(&mut self, message: mpv::IpcMessage) {
        match message {
            mpv::IpcMessage::Event {
                event,
                playlist_entry_id,
            } => self.handle_ipc_event(event, playlist_entry_id),
            mpv::IpcMessage::StartFile { playlist_entry_id } => {
                self.handle_start_file(playlist_entry_id);
            }
            mpv::IpcMessage::Redirect {
                playlist_entry_id,
                playlist_insert_id,
            } => self.handle_redirect(playlist_entry_id, playlist_insert_id),
            mpv::IpcMessage::LoadAccepted {
                request_id,
                playlist_entry_id,
            } => self.handle_load_accepted(request_id, playlist_entry_id),
            mpv::IpcMessage::LoadRejected { request_id, error } => {
                self.handle_load_rejected(request_id, &error);
            }
        }
    }

    fn handle_ipc_event(&mut self, event: PlayerEvent, playlist_entry_id: Option<u64>) {
        match event {
            // The parser's placeholder token is replaced by the worker with
            // the token of the entry that actually started.
            PlayerEvent::Started { .. } => self.handle_started(playlist_entry_id),
            PlayerEvent::TrackEnded => self.handle_track_ended(playlist_entry_id),
            PlayerEvent::Paused(paused) => {
                self.paused = paused;
                self.emit(PlayerEvent::Paused(paused));
            }
            PlayerEvent::Volume(volume) => {
                self.desired_volume = Some(volume);
                self.emit(PlayerEvent::Volume(volume));
            }
            PlayerEvent::Error(message) => self.handle_media_error(playlist_entry_id, message),
            PlayerEvent::NextFailed(message) => self.emit(PlayerEvent::NextFailed(message)),
            other => self.emit(other),
        }
    }

    /// `start-file`: mpv anuncia qué entrada va a cargar (con su
    /// `playlist_entry_id`); si es una siguiente que habíamos retirado de la
    /// cola (o la siguiente encolada), se promueve a actual.
    fn handle_start_file(&mut self, playlist_entry_id: Option<u64>) {
        if self.stop_requested {
            return;
        }
        let Some(id) = playlist_entry_id else {
            self.start_hint = None;
            self.stale_start_hint = false;
            return;
        };
        if self.stale_entries.contains(&id) {
            self.start_hint = None;
            // El `file-loaded` sin id que sigue a este `start-file` también
            // pertenece a la entrada superada.
            self.stale_start_hint = true;
            return;
        }
        if self
            .lingering_entries
            .iter()
            .any(|entry| entry.entry_id == Some(id))
        {
            self.promote_lingering(id);
        } else if self
            .next
            .as_ref()
            .is_some_and(|next| next.entry_id == Some(id))
        {
            self.promote_next(Some(id));
        } else if !self.current_live
            && self.current_entry != Some(id)
            && self
                .next
                .as_ref()
                .is_some_and(|next| next.entry_id.is_none())
        {
            // La siguiente encolada arrancó y su reply aún no nos dio el id.
            self.promote_next(Some(id));
        }
        self.start_hint = Some(id);
        self.stale_start_hint = false;
    }

    /// `end-file` con `reason == "redirect"`: mpv expandió una playlist (p. ej.
    /// un `.m3u`) y reemplazó la entrada `original` por `replacement`. Si el
    /// redirect corresponde a la carga actual, se actualiza la identidad de la
    /// entrada actual para que el EOF del reemplazo sea aceptado. Un redirect
    /// no termina la pista: no se emite `TrackEnded`.
    fn handle_redirect(&mut self, original: Option<u64>, replacement: Option<u64>) {
        if self.stop_requested {
            return;
        }
        let matches_current = match original {
            Some(id) => {
                if self.stale_entries.contains(&id) {
                    return;
                }
                if self
                    .lingering_entries
                    .iter()
                    .any(|entry| entry.entry_id == Some(id))
                {
                    self.promote_lingering(id);
                }
                match self.current_entry {
                    Some(current) => self.current_live && current == id,
                    None => {
                        if !self.current_live || self.play_pending.is_some() {
                            false
                        } else {
                            self.current_entry = Some(id);
                            true
                        }
                    }
                }
            }
            None => self.current_live,
        };
        if !matches_current || !self.current_live {
            return;
        }
        if let Some(original_id) = self.current_entry.take() {
            self.stale_entries.insert(original_id);
        }
        self.current_entry = replacement;
        self.current_pending_load = None;
    }

    fn handle_started(&mut self, playlist_entry_id: Option<u64>) {
        // Identidad efectiva: el id del propio evento o el del `start-file`
        // inmediatamente anterior (mpv 0.41/0.42 no manda id en `file-loaded`).
        let hint = self.start_hint.take();
        let effective_entry = playlist_entry_id.or(hint);
        // Un `file-loaded` encolado después de Stop no debe reactivar el polling.
        if self.stop_requested {
            return;
        }
        match effective_entry {
            Some(id) => {
                if self.stale_entries.contains(&id) {
                    return;
                }
                if self
                    .lingering_entries
                    .iter()
                    .any(|entry| entry.entry_id == Some(id))
                {
                    self.promote_lingering(id);
                }
                match self.current_entry {
                    Some(current) if current == id => {}
                    // Id distinto a la entrada actual viva: evento viejo/superado.
                    Some(_) => return,
                    None => {
                        if self.play_pending.is_some() {
                            // Esperando el reply del Play: este id no es la entrada nueva.
                            return;
                        }
                        if self
                            .next
                            .as_ref()
                            .is_some_and(|next| next.entry_id == Some(id))
                        {
                            self.promote_next(Some(id));
                        } else {
                            self.current_entry = Some(id);
                        }
                    }
                }
            }
            None => {
                // El `start-file` de una entrada reemplazada ya se descartó:
                // este `file-loaded` sin identidad es suyo, no de la actual.
                if std::mem::take(&mut self.stale_start_hint) {
                    return;
                }
                // Sin playlist_entry_id ni start-file: semántica de generación actual.
                if !self.current_live {
                    if self.next.is_some() {
                        // mpv avanzó a la siguiente encolada (p. ej. tras un fallo).
                        self.promote_next(None);
                    } else {
                        return;
                    }
                }
            }
        }
        let Some(token) = self.current_token else {
            // No tracked Play/SetNext owns this entry: never emit an
            // unattributed Started acknowledgment.
            return;
        };
        self.active = true;
        self.current_live = true;
        self.emit(PlayerEvent::Started { token });
    }

    /// ¿El evento (`end-file`) corresponde a la entrada actual viva? Si el
    /// evento trae `playlist_entry_id`, debe coincidir con la entrada actual
    /// (o con una lingering, que se promueve; o adoptarse si aún no la
    /// conocíamos y no hay un Play esperando reply). Los ids de entradas
    /// reemplazadas/terminadas se ignoran.
    fn event_targets_current(&mut self, playlist_entry_id: Option<u64>) -> bool {
        if self.stop_requested {
            return false;
        }
        match playlist_entry_id {
            None => self.current_live,
            Some(id) => {
                if self.stale_entries.contains(&id) {
                    return false;
                }
                if self
                    .lingering_entries
                    .iter()
                    .any(|entry| entry.entry_id == Some(id))
                {
                    self.promote_lingering(id);
                    return true;
                }
                if !self.current_live {
                    return false;
                }
                match self.current_entry {
                    Some(current) => current == id,
                    None => {
                        if self.play_pending.is_some() {
                            // Esperando el id del reply de Play: un id
                            // desconocido pertenece a una entrada anterior.
                            return false;
                        }
                        self.current_entry = Some(id);
                        true
                    }
                }
            }
        }
    }

    /// Promueve la siguiente encolada a entrada actual (avance sin cortes o
    /// avance automático tras un fallo). El registro de la siguiente sigue
    /// servido; sólo se retiró el de la entrada que terminó.
    fn promote_next(&mut self, started_entry: Option<u64>) {
        let Some(next) = self.next.take() else {
            return;
        };
        self.current_manifest = next.manifest;
        self.current_entry = started_entry.or(next.entry_id);
        self.current_token = Some(next.token);
        self.current_live = true;
        self.current_pending_load = next.entry_id.is_none().then_some(next.request_id);
    }

    /// Promueve a actual una entrada que estaba en `lingering`, reviviendo su
    /// registro de manifiesto (vuelve de lingering a vivo).
    fn promote_lingering(&mut self, entry_id: u64) -> bool {
        let Some(index) = self
            .lingering_entries
            .iter()
            .position(|entry| entry.entry_id == Some(entry_id))
        else {
            return false;
        };
        let lingering = self.lingering_entries.remove(index);
        self.retire_current_manifest();
        if let Some(old_entry) = self.current_entry.take()
            && old_entry != entry_id
        {
            self.stale_entries.insert(old_entry);
        }
        let revived = lingering.registration.filter(|registration_id| {
            self.manifests
                .as_ref()
                .is_some_and(|manifests| manifests.revive(*registration_id))
        });
        self.current_manifest = revived;
        self.current_entry = Some(entry_id);
        self.current_token = Some(lingering.token);
        self.current_live = true;
        self.current_pending_load = None;
        true
    }

    fn handle_track_ended(&mut self, playlist_entry_id: Option<u64>) {
        if !self.event_targets_current(playlist_entry_id) {
            return;
        }
        self.active = false;
        self.retire_current_manifest();
        self.current_token = None;
        if let Some(finished) = self.current_entry.take() {
            self.stale_entries.insert(finished);
        }
        self.current_pending_load = None;
        self.start_hint = None;
        if !self.lingering_entries.is_empty() {
            // mpv pudo haber avanzado ya a una siguiente que retiramos de la
            // cola (lingering): no se promueve a ciegas el slot `next`; el
            // próximo `start-file`/`end-file` con id decide (lingering o next).
            self.current_live = false;
        } else if self.next.is_some() {
            self.promote_next(None);
        } else {
            self.current_live = false;
        }
        self.emit(PlayerEvent::TrackEnded);
    }

    fn handle_media_error(&mut self, playlist_entry_id: Option<u64>, message: String) {
        if !self.event_targets_current(playlist_entry_id) {
            return;
        }
        self.active = false;
        self.current_live = false;
        self.current_token = None;
        if let Some(failed) = self.current_entry.take() {
            self.stale_entries.insert(failed);
        }
        self.current_pending_load = None;
        self.retire_current_manifest();
        // La siguiente encolada (si hay) queda en su slot: si mpv avanza a
        // ella, `start-file`/`Started` la promueve; si no, se retira en
        // Stop/ClearNext/apagado.
        self.emit(PlayerEvent::Error(message));
    }

    fn handle_load_accepted(&mut self, request_id: u64, playlist_entry_id: Option<u64>) {
        if self
            .play_pending
            .as_ref()
            .is_some_and(|pending| pending.request_id == request_id)
        {
            let pending = self
                .play_pending
                .take()
                .expect("play_pending coincide con el request_id");
            if self.stop_requested || !self.current_live {
                return;
            }
            if playlist_entry_id.is_some() {
                self.current_entry = playlist_entry_id;
            }
            // mpv aceptó `loadfile replace`: descartó la cola previa, incluida
            // la siguiente que existiera al enviar este Play.
            if let Some(cleared_request) = pending.clears_next
                && self
                    .next
                    .as_ref()
                    .is_some_and(|next| next.request_id == cleared_request)
            {
                self.retire_next_entry();
            }
            // Los registros lingering de la cola anterior ya no los necesita mpv.
            self.purge_lingering_entries();
            // Los playlist_entry_id de mpv son crecientes: los anteriores ya
            // no pueden aparecer en eventos futuros.
            if let Some(current) = self.current_entry {
                self.stale_entries.retain(|id| *id >= current);
            }
            return;
        }
        if let Some(next) = self.next.as_mut()
            && next.request_id == request_id
        {
            next.entry_id = playlist_entry_id;
            return;
        }
        if let Some(lingering) = self
            .lingering_entries
            .iter_mut()
            .find(|entry| entry.request_id == Some(request_id))
        {
            if playlist_entry_id.is_some() {
                lingering.entry_id = playlist_entry_id;
            }
            lingering.request_id = None;
            return;
        }
        if self.current_pending_load == Some(request_id) {
            if self.current_entry.is_none() && playlist_entry_id.is_some() {
                self.current_entry = playlist_entry_id;
            }
            self.current_pending_load = None;
        }
        // Replies de intentos viejos: se ignoran.
    }

    fn handle_load_rejected(&mut self, request_id: u64, error: &str) {
        if self
            .play_pending
            .as_ref()
            .is_some_and(|pending| pending.request_id == request_id)
        {
            self.play_pending = None;
            if self.stop_requested || !self.current_live {
                return;
            }
            self.active = false;
            self.current_live = false;
            self.current_entry = None;
            self.current_token = None;
            self.current_pending_load = None;
            self.retire_current_manifest();
            self.emit(PlayerEvent::Error(format!(
                "mpv failed to load the track: {error}"
            )));
            return;
        }
        // Sólo el intento de SetNext vigente puede fallar hacia la UI.
        if self
            .next
            .as_ref()
            .is_some_and(|next| next.request_id == request_id)
        {
            self.retire_next_entry();
            self.emit(PlayerEvent::NextFailed(format!(
                "mpv failed to queue the next track: {error}"
            )));
            return;
        }
        // Reply de una siguiente que ya pasó a lingering: mpv rechazó su
        // append, así que se purga su registro/identidad sin emitir NextFailed
        // (era un intento viejo; la siguiente vigente no se toca).
        if let Some(index) = self
            .lingering_entries
            .iter()
            .position(|entry| entry.request_id == Some(request_id))
        {
            let lingering = self.lingering_entries.remove(index);
            if let Some(entry_id) = lingering.entry_id {
                self.stale_entries.insert(entry_id);
            }
            if let Some(registration_id) = lingering.registration {
                self.unregister_manifest(registration_id);
            }
            return;
        }
        if self.current_pending_load == Some(request_id) {
            // La siguiente promovida fue rechazada antes de cargar.
            self.current_pending_load = None;
            self.active = false;
            self.current_live = false;
            self.current_entry = None;
            self.current_token = None;
            self.retire_current_manifest();
            self.emit(PlayerEvent::NextFailed(format!(
                "mpv failed to queue the next track: {error}"
            )));
        }
        // Reply de un intento viejo: se ignora (no retira ni invalida nada).
    }

    async fn handle_cmd(&mut self, cmd: PlayerCmd) -> bool {
        match cmd {
            PlayerCmd::Play {
                track_id,
                source,
                token,
            } => {
                self.paused = false;
                self.stop_requested = false;
                // Cualquier Play anterior pendiente queda superado: su reply se ignora.
                self.play_pending = None;
                // Token de la entrada que este Play va a cargar; los Started de
                // entradas anteriores no deben heredarlo.
                self.current_token = Some(token);
                // `stale_start_hint` se conserva: un `file-loaded` viejo sin id
                // todavía puede llegar después de este Play y no debe emitirse
                // como `Started` de la entrada nueva.
                // Un `start-file` cuyo `file-loaded` todavía no llegó pertenece
                // a una carga que este Play reemplaza: su id queda superado,
                // pero se conserva el hint para reconocer ese `file-loaded`
                // encolado si llega después (el `start-file` del Play nuevo lo
                // pisa antes de su propio `file-loaded`).
                if let Some(hint) = self.start_hint {
                    self.stale_entries.insert(hint);
                }
                for attempt in 0..2 {
                    let request_id = self.allocate_request_id();
                    if let Err(message) = self.ensure_session().await {
                        self.active = false;
                        if !self.shutdown_control.is_requested() {
                            self.emit(PlayerEvent::Unavailable(message));
                        }
                        return true;
                    }
                    let (uri, new_manifest) = match self.resolve_uri(track_id, &source) {
                        Ok(resolved) => resolved,
                        Err(message) => {
                            self.emit(PlayerEvent::Error(message));
                            return true;
                        }
                    };
                    self.replace_current_manifest(new_manifest);
                    if let Some(replaced) = self.current_entry.take() {
                        self.stale_entries.insert(replaced);
                    }
                    self.current_pending_load = None;
                    let clears_next = self.next.as_ref().map(|next| next.request_id);
                    match self.send_lines(&mpv::play_lines(&uri, request_id)).await {
                        SendOutcome::Sent => {
                            self.active = true;
                            self.current_live = true;
                            self.play_pending = Some(PendingPlay {
                                request_id,
                                clears_next,
                            });
                            return true;
                        }
                        SendOutcome::Cancelled => {
                            // Apagado en curso: no se relanza mpv ni se reintenta.
                            self.active = false;
                            return true;
                        }
                        SendOutcome::Failed => {
                            // La sesión existente estaba obsoleta (el pipe se
                            // rompió antes de procesar `Closed`): `send_lines`
                            // ya la cerró, emitió `Error` y liberó los
                            // manifiestos. Se reintenta una sola vez con una
                            // sesión nueva, salvo que el apagado esté en curso.
                            self.active = false;
                            if attempt == 1 || self.shutdown_control.is_requested() {
                                return true;
                            }
                        }
                    }
                }
            }
            PlayerCmd::SetNext {
                track_id,
                source,
                token,
            } => {
                if self.session.is_none() {
                    return true;
                }
                let (uri, new_manifest) = match self.resolve_uri(track_id, &source) {
                    Ok(resolved) => resolved,
                    Err(message) => {
                        self.emit(PlayerEvent::Error(message));
                        return true;
                    }
                };
                // La siguiente anterior pasa a lingering (no se revoca todavía:
                // mpv pudo haberla hecho actual antes de procesar el clear).
                self.linger_next_entry();
                let request_id = self.allocate_request_id();
                self.next = Some(NextEntry {
                    request_id,
                    entry_id: None,
                    manifest: new_manifest,
                    token,
                });
                // Re-arma el avance automático si venía de un Stop.
                self.stop_requested = false;
                let _ = self
                    .send_lines(&mpv::set_next_lines(&uri, request_id))
                    .await;
            }
            PlayerCmd::ClearNext => {
                if self.session.is_some() {
                    // Primero sacar la siguiente de la cola de mpv; recién
                    // después se retira del slot activo (pasa a lingering, no
                    // se revoca: mpv conserva la actual en `playlist-clear`).
                    let _ = self.send_lines(&[mpv::clear_next_line()]).await;
                }
                self.linger_next_entry();
            }
            PlayerCmd::TogglePause => {
                if self.session.is_some() && self.active {
                    let _ = self.send_lines(&mpv::toggle_pause_lines()).await;
                }
            }
            PlayerCmd::SetPaused(paused) => {
                if self.session.is_some() && self.active {
                    self.paused = paused;
                    let _ = self.send_lines(&mpv::set_paused_lines(paused)).await;
                }
            }
            PlayerCmd::Seek(secs) => {
                if self.session.is_some() && self.active && secs.is_finite() {
                    let _ = self.send_lines(&mpv::seek_lines(secs.max(0.0))).await;
                }
            }
            PlayerCmd::ChangeVolume(delta) => {
                let base = self.desired_volume.unwrap_or(100);
                self.desired_volume = Some(apply_volume_delta(base, delta));
                if self.session.is_some() {
                    let _ = self.send_lines(&[mpv::change_volume_line(delta)]).await;
                }
            }
            PlayerCmd::SetVolume(volume) => {
                self.desired_volume = Some(volume);
                if self.session.is_some() {
                    let _ = self.send_lines(&[mpv::set_volume_line(volume)]).await;
                }
            }
            PlayerCmd::Stop => {
                self.stop_requested = true;
                self.paused = false;
                self.active = false;
                self.current_live = false;
                if let Some(current) = self.current_entry.take() {
                    self.stale_entries.insert(current);
                }
                self.current_pending_load = None;
                self.current_token = None;
                self.play_pending = None;
                self.start_hint = None;
                self.retire_all_manifests();
                if self.session.is_some() {
                    let _ = self.send_lines(&[mpv::stop_line()]).await;
                }
            }
            PlayerCmd::Shutdown => return false,
        }
        true
    }

    /// Lanza mpv y conecta el pipe si no hay sesión; si falla devuelve el
    /// mensaje para `Unavailable`. Los hijos que no se puedan confirmar
    /// terminados se retienen para el apagado verificado.
    async fn ensure_session(&mut self) -> Result<(), String> {
        if self.session.is_some() {
            return Ok(());
        }
        if self.mpv_path.as_os_str().is_empty() {
            return Err(format!(
                "no se encontró mpv; instalá mpv o colocá {} en la carpeta de la app",
                mpv::mpv_binary_name()
            ));
        }
        if !mpv::is_executable_file(&self.mpv_path) {
            return Err(format!(
                "no se encontró el ejecutable de mpv en {}",
                self.mpv_path.display()
            ));
        }
        // Preparar/validar el endpoint en cada intento real de lanzamiento: el
        // directorio privado se conserva durante la vida del worker, pero si
        // falta (o quedó un socket viejo) se recrea/revalida antes de lanzar.
        let prepared_ipc_dir = match mpv::prepare_ipc_endpoint(&self.pipe_name) {
            Ok(prepared) => prepared,
            Err(message) => return Err(message),
        };
        self.prepared_ipc_dir = Some(prepared_ipc_dir);
        #[cfg(test)]
        {
            self.launch_attempts += 1;
        }
        let mut session = match launch_session(
            &self.mpv_path,
            &self.pipe_name,
            self.connect_timeout,
            &self.shutdown_control,
            self.prepared_ipc_dir,
        )
        .await
        {
            Ok(session) => session,
            Err(LaunchError::Message(message)) => return Err(message),
            Err(LaunchError::ChildNotConnected { message, child }) => {
                if let Err(confirm_error) = self.dispose_failed_child(*child).await {
                    tracing::warn!(
                        "no se pudo confirmar la salida de mpv tras fallo de conexión: {confirm_error}"
                    );
                }
                return Err(message);
            }
        };
        if let Some(volume) = self.desired_volume {
            let line = mpv::set_volume_line(volume);
            if let Err(failure) =
                write_all_lines(&mut session.writer, &[line], &self.shutdown_control).await
            {
                if let Err(confirm_error) = self.dispose_failed_child(session.child).await {
                    tracing::warn!(
                        "no se pudo confirmar la salida de mpv tras fallo de volumen: {confirm_error}"
                    );
                }
                return Err(match failure {
                    WriteFailure::Shutdown => {
                        "apagado solicitado mientras se iniciaba mpv".to_owned()
                    }
                    other => format!("no se pudo configurar el volumen inicial de mpv: {other}"),
                });
            }
        }
        // Sesión nueva de mpv: sus playlist_entry_id arrancan de cero.
        self.purge_lingering_entries();
        self.retire_next_entry();
        self.current_entry = None;
        self.current_pending_load = None;
        self.play_pending = None;
        self.start_hint = None;
        self.stale_entries.clear();
        self.session = Some(session);
        Ok(())
    }

    /// Termina y confirma un hijo que nunca llegó a ser sesión (fallo de
    /// conexión o de volumen inicial). Si la salida no se confirma, retiene el
    /// hijo y el error para que el apagado verificado lo reintente e informe.
    async fn dispose_failed_child(&mut self, mut child: Child) -> Result<(), String> {
        let outcome = match self.terminate_child(&mut child).await {
            Ok(()) => Ok(()),
            Err(err) => {
                tracing::warn!("{err}");
                let message = err.clone();
                self.unconfirmed_children
                    .push(UnconfirmedChild { child, error: err });
                Err(message)
            }
        };
        if let Some(prepared) = self.prepared_ipc_dir.as_ref() {
            mpv::cleanup_ipc_endpoint(&self.pipe_name, Some(prepared));
        }
        outcome
    }

    /// Resuelve la URI reproducible y, si es FLAC multiparte, registra un
    /// manifiesto nuevo (id de registro único por carga); devuelve también el
    /// id de registro (o `None` si la fuente no usa manifiesto).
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
                    Some(manifests) if multipart => {
                        let registration = manifests.register(&stream.urls);
                        let _ = track_id;
                        Ok((registration.url, Some(registration.id)))
                    }
                    Some(manifests) => {
                        Ok((resolve_playable_uri(track_id, stream, manifests), None))
                    }
                    None if !multipart => Ok((stream.urls[0].clone(), None)),
                    None => Err("el servidor local de manifiestos no está disponible".to_owned()),
                }
            }
        }
    }

    fn unregister_manifest(&mut self, registration_id: u64) {
        if let Some(manifests) = self.manifests.as_ref()
            && let Err(err) = manifests.unregister(registration_id)
        {
            tracing::warn!("{err}");
        }
    }

    /// Reemplaza el registro de manifiesto de la entrada actual: da de baja el
    /// registro anterior si es distinto (cada carga multiparte tiene su propio
    /// id de registro, aun para el mismo `track_id`).
    fn replace_current_manifest(&mut self, new_manifest: Option<u64>) {
        let old = std::mem::replace(&mut self.current_manifest, new_manifest);
        if let Some(old_registration) = old
            && Some(old_registration) != new_manifest
        {
            self.unregister_manifest(old_registration);
        }
    }

    fn retire_current_manifest(&mut self) {
        if let Some(registration_id) = self.current_manifest.take() {
            self.unregister_manifest(registration_id);
        }
    }

    /// Retira duro la entrada siguiente (mpv confirmó que la descartó, p. ej.
    /// un `loadfile replace` aceptado, o se apaga/cierra la sesión): recuerda
    /// su `playlist_entry_id` como superado y revoca/borra su registro.
    fn retire_next_entry(&mut self) {
        if let Some(next) = self.next.take() {
            if let Some(entry_id) = next.entry_id {
                self.stale_entries.insert(entry_id);
            }
            if let Some(registration_id) = next.manifest {
                self.unregister_manifest(registration_id);
            }
        }
    }

    /// Retira la siguiente del slot activo sin revocarla: su registro pasa a
    /// `lingering` (la URL sigue servida) y su identidad se conserva para
    /// promoverla si mpv la hizo actual. Si el reply de su `append` aún no
    /// llegó, se recuerda el `request_id` para correlacionarlo.
    fn linger_next_entry(&mut self) {
        let Some(next) = self.next.take() else {
            return;
        };
        let mut registration = None;
        if let Some(reg) = next.manifest {
            let lingered = self
                .manifests
                .as_ref()
                .is_some_and(|manifests| manifests.linger(reg));
            if lingered {
                registration = Some(reg);
            } else {
                self.unregister_manifest(reg);
            }
        }
        let request_id = next.entry_id.is_none().then_some(next.request_id);
        if next.entry_id.is_some() || registration.is_some() || request_id.is_some() {
            self.lingering_entries.push(LingeringEntry {
                request_id,
                entry_id: next.entry_id,
                registration,
                token: next.token,
            });
            self.enforce_lingering_cap();
        }
    }

    /// Tope de lingering: los más viejos se purgan de verdad (se revocan y
    /// marcan como superados).
    fn enforce_lingering_cap(&mut self) {
        while self.lingering_entries.len() > MAX_LINGERING_ENTRIES {
            let evicted = self.lingering_entries.remove(0);
            if let Some(entry_id) = evicted.entry_id {
                self.stale_entries.insert(entry_id);
            }
            if let Some(registration_id) = evicted.registration {
                self.unregister_manifest(registration_id);
            }
        }
    }

    /// Purga dura todos los lingering (Stop, apagado, cierre de sesión o
    /// reemplazo aceptado).
    fn purge_lingering_entries(&mut self) {
        for lingering in std::mem::take(&mut self.lingering_entries) {
            if let Some(entry_id) = lingering.entry_id {
                self.stale_entries.insert(entry_id);
            }
            if let Some(registration_id) = lingering.registration {
                self.unregister_manifest(registration_id);
            }
        }
    }

    fn retire_all_manifests(&mut self) {
        self.retire_current_manifest();
        self.retire_next_entry();
        self.purge_lingering_entries();
    }

    /// Escribe líneas en el pipe con deadline y cancelación por apagado. Si la
    /// escritura vence o falla, cierra la sesión inesperadamente (mata mpv,
    /// retira manifiestos y emite `Error`); si se cancela por apagado, cierra
    /// la sesión en silencio y devuelve `SendOutcome::Cancelled` para que el
    /// llamador no reintente.
    async fn send_lines(&mut self, lines: &[String]) -> SendOutcome {
        if lines.is_empty() {
            return if self.session.is_some() {
                SendOutcome::Sent
            } else {
                SendOutcome::Failed
            };
        }
        let Some(session) = self.session.as_mut() else {
            return SendOutcome::Failed;
        };
        let result = write_all_lines(&mut session.writer, lines, &self.shutdown_control).await;
        match result {
            Ok(()) => SendOutcome::Sent,
            Err(WriteFailure::Shutdown) => {
                tracing::debug!("escritura al pipe de mpv cancelada por apagado");
                self.abort_session_silently().await;
                SendOutcome::Cancelled
            }
            Err(failure) => {
                tracing::warn!("falló la escritura al pipe de mpv: {failure}");
                self.close_unexpectedly().await;
                SendOutcome::Failed
            }
        }
    }

    /// Cierra la sesión sin emitir eventos (usado cuando la canceló el apagado).
    async fn abort_session_silently(&mut self) {
        self.kill_session().await;
        self.active = false;
        self.paused = false;
        self.current_live = false;
        self.current_entry = None;
        self.current_pending_load = None;
        self.play_pending = None;
        self.start_hint = None;
        self.retire_all_manifests();
    }

    async fn close_unexpectedly(&mut self) {
        self.abort_session_silently().await;
        self.emit(PlayerEvent::Error(UNEXPECTED_CLOSE_MESSAGE.to_owned()));
    }

    async fn kill_session(&mut self) {
        if let Some(mut session) = self.session.take()
            && let Err(err) = self.terminate_child(&mut session.child).await
        {
            tracing::warn!("{err}");
            // Se retiene el hijo y el error: el apagado verificado no puede
            // devolver Ok sin confirmar la salida.
            self.unconfirmed_children.push(UnconfirmedChild {
                child: session.child,
                error: err,
            });
        }
        if let Some(prepared) = self.prepared_ipc_dir.as_ref() {
            mpv::cleanup_ipc_endpoint(&self.pipe_name, Some(prepared));
        }
    }

    async fn terminate_child(&self, child: &mut Child) -> Result<(), String> {
        #[cfg(test)]
        if self.fail_next_termination.swap(false, Ordering::SeqCst) {
            return Err("fallo simulado al confirmar la salida de mpv".to_owned());
        }
        terminate_and_wait(child).await
    }

    /// Limpieza de apagado: reintenta confirmar hijos pendientes, mata/verifica
    /// la sesión actual y borra los manifiestos (vivos, lingering y
    /// pendientes). El resultado se publica en el ack de `shutdown_blocking`.
    async fn cleanup(&mut self) -> Result<(), String> {
        self.active = false;
        self.paused = false;
        self.current_live = false;
        self.current_entry = None;
        self.current_manifest = None;
        self.current_pending_load = None;
        self.play_pending = None;
        self.start_hint = None;
        self.next = None;
        self.lingering_entries.clear();
        let mut errors = Vec::new();
        for mut pending in std::mem::take(&mut self.unconfirmed_children) {
            tracing::debug!(
                "reintentando confirmar la salida de mpv (error previo: {})",
                pending.error
            );
            match self.terminate_child(&mut pending.child).await {
                Ok(()) => {}
                Err(err) => {
                    tracing::warn!("{err}");
                    errors.push(err.clone());
                    self.unconfirmed_children.push(UnconfirmedChild {
                        child: pending.child,
                        error: err,
                    });
                }
            }
        }
        if let Some(mut session) = self.session.take() {
            match self.terminate_child(&mut session.child).await {
                Ok(()) => {}
                Err(err) => {
                    tracing::warn!("{err}");
                    errors.push(err.clone());
                    self.unconfirmed_children.push(UnconfirmedChild {
                        child: session.child,
                        error: err,
                    });
                }
            }
        }
        if let Some(prepared) = self.prepared_ipc_dir
            && self.unconfirmed_children.is_empty()
        {
            mpv::cleanup_ipc_endpoint(&self.pipe_name, Some(&prepared));
            mpv::remove_ipc_endpoint_dir(&self.pipe_name, Some(&prepared));
            self.prepared_ipc_dir = None;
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

/// Mata y espera al hijo verificando su salida: `Ok(())` sólo si el proceso
/// terminó (o ya había terminado antes del kill).
async fn terminate_and_wait(child: &mut Child) -> Result<(), String> {
    #[cfg(unix)]
    if let Some(pid) = child.id() {
        let pgid = pid as libc::pid_t;
        if pgid > 0 {
            // El hijo se lanzó como líder de su propio grupo (process_group(0)
            // en launch_session): matar el grupo alcanza también a hijos de
            // wrappers que no hicieron exec de mpv.
            unsafe {
                libc::kill(-pgid, libc::SIGKILL);
            }
        }
    }
    let kill_error = child.start_kill().err();
    match tokio::time::timeout(CHILD_EXIT_TIMEOUT, child.wait()).await {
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant};

    fn vendor_mpv_path() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("vendor")
            .join("mpv")
            .join(mpv::mpv_binary_name())
    }

    /// Endpoint único y corto para tests que usan mpv real (varios tests
    /// pueden correr en paralelo en el mismo proceso).
    fn unique_test_endpoint(tag: &str) -> String {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let pid = std::process::id();
        #[cfg(windows)]
        {
            format!(r"\\.\pipe\tidal-desktop-test-{tag}-{pid}-{n}")
        }
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let candidates = [
                std::env::temp_dir().join(format!("td-mpv-real-{tag}-{pid}-{n}")),
                PathBuf::from("/tmp").join(format!("td-mpv-r-{tag}-{pid}-{n}")),
            ];
            let dir = candidates
                .iter()
                .find(|dir| dir.join("s").as_os_str().as_bytes().len() <= 100)
                .cloned()
                .unwrap_or_else(|| candidates[1].clone());
            dir.join("s").to_string_lossy().into_owned()
        }
    }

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
        let missing = cache.path().join("no-existe").join(mpv::mpv_binary_name());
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
                token: 0,
                track_id: 1,
                source: PlaySource::Local(PathBuf::from("cualquiera.wav")),
            })
            .unwrap();
        let event = wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(event, PlayerEvent::Unavailable(_))
        })
        .await;
        match &event {
            PlayerEvent::Unavailable(message) => assert!(
                message.contains(mpv::mpv_binary_name()),
                "el mensaje debe nombrar el binario de la plataforma: {message}"
            ),
            other => panic!("se esperaba Unavailable, llegó {other:?}"),
        }
        assert!(started.elapsed() < Duration::from_secs(2));

        // Un nuevo Play con mpv todavía ausente vuelve a informar Unavailable.
        handle
            .cmds
            .send(PlayerCmd::Play {
                token: 0,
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
        let mpv = vendor_mpv_path();
        if !mpv.is_file() {
            eprintln!("omitiendo prueba con mpv real: no existe {}", mpv.display());
            return;
        }

        let cache = tempfile::tempdir().unwrap();
        let wav = cache.path().join("silencio.wav");
        write_silent_wav(&wav, 0.3, 8_000);
        let endpoint = unique_test_endpoint("wav");
        let (handle, mut events) = spawn_player_with_options(
            mpv,
            endpoint.clone(),
            Duration::from_secs(8),
            cache.path().to_path_buf(),
            egui::Context::default(),
        );
        handle
            .cmds
            .send(PlayerCmd::Play {
                token: 0,
                track_id: 1,
                source: PlaySource::Local(wav),
            })
            .unwrap();

        let started = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match events.recv().await {
                    Some(PlayerEvent::Started { token: 0 }) => break,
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
        #[cfg(unix)]
        assert!(
            !Path::new(&endpoint).exists(),
            "el socket IPC del test debe limpiarse al apagar"
        );
    }

    #[tokio::test]
    async fn plays_local_m3u_through_real_mpv_and_reports_started_then_ended() {
        let mpv = vendor_mpv_path();
        if !mpv.is_file() {
            eprintln!("omitiendo prueba con mpv real: no existe {}", mpv.display());
            return;
        }

        let cache = tempfile::tempdir().unwrap();
        let wav = cache.path().join("silencio.wav");
        write_silent_wav(&wav, 0.3, 8_000);
        let m3u = cache.path().join("lista.m3u");
        std::fs::write(
            &m3u,
            format!("#EXTM3U\n#EXTINF:1,prueba\n{}\n", wav.display()),
        )
        .unwrap();
        let m3u_endpoint = unique_test_endpoint("m3u");
        let (handle, mut events) = spawn_player_with_options(
            mpv,
            m3u_endpoint.clone(),
            Duration::from_secs(8),
            cache.path().to_path_buf(),
            egui::Context::default(),
        );
        handle
            .cmds
            .send(PlayerCmd::Play {
                token: 0,
                track_id: 1,
                source: PlaySource::Local(m3u),
            })
            .unwrap();

        // mpv expande el .m3u con un `end-file` reason redirect: el worker debe
        // seguir la identidad de la entrada reemplazada y aceptar su EOF.
        let started = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match events.recv().await {
                    Some(PlayerEvent::Started { token: 0 }) => break,
                    Some(PlayerEvent::Unavailable(msg)) | Some(PlayerEvent::Error(msg)) => {
                        panic!("mpv falló antes de Started: {msg}")
                    }
                    Some(_) => continue,
                    None => panic!("canal de eventos cerrado antes de Started"),
                }
            }
        })
        .await;
        assert!(started.is_ok(), "no llegó Started en 10 s (m3u)");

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
        assert!(ended.is_ok(), "no llegó TrackEnded en 10 s (m3u)");

        let outcome = handle.shutdown_blocking(Duration::from_secs(3));
        assert_eq!(outcome, Ok(()));
        #[cfg(unix)]
        assert!(
            !Path::new(&m3u_endpoint).exists(),
            "el socket IPC único debe limpiarse al apagar"
        );
    }

    #[cfg(any(windows, unix))]
    mod fake_mpv {
        use super::*;
        use serde_json::json;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, ReadHalf, WriteHalf};
        #[cfg(windows)]
        use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};

        #[cfg(windows)]
        type FakeStream = NamedPipeServer;
        #[cfg(unix)]
        type FakeStream = tokio::net::UnixStream;

        #[cfg(windows)]
        pub struct FakePipe {
            pub pipe: String,
            pub server: NamedPipeServer,
        }

        #[cfg(windows)]
        impl FakePipe {
            pub fn new(tag: &str) -> Self {
                Self::new_with_in_buffer(tag, 65_536)
            }

            /// Pipe falso con buffer de entrada chico: sirve para llenarlo y
            /// simular un mpv que dejó de leer.
            pub fn new_with_in_buffer(tag: &str, in_buffer: u32) -> Self {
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
                let mut options = ServerOptions::new();
                options.in_buffer_size(in_buffer);
                let server = options.create(&pipe).expect("crear named pipe falso");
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

        /// Socket Unix falso. El listener se crea recién en `accept()` (así
        /// `prepare_ipc_endpoint` del worker no lo confunde con un socket
        /// viejo); el path mide <= 100 bytes para `sockaddr_un`.
        #[cfg(unix)]
        pub struct FakePipe {
            pub pipe: String,
            cleanup_dir: Option<PathBuf>,
        }

        #[cfg(unix)]
        impl FakePipe {
            pub fn new(tag: &str) -> Self {
                Self::new_with_in_buffer(tag, 65_536)
            }

            /// En Unix no se puede achicar el buffer del socket sin FFI; se
            /// ignora `in_buffer` y los tests de escritura bloqueada llenan el
            /// buffer por defecto. El path se mantiene corto (<= 100 bytes).
            pub fn new_with_in_buffer(tag: &str, _in_buffer: u32) -> Self {
                use std::os::unix::ffi::OsStrExt;
                use std::os::unix::fs::DirBuilderExt;

                static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let nanos = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos();
                let pid = std::process::id();
                let candidates = [
                    std::env::temp_dir().join(format!("td-mpv-test-{tag}-{pid}-{n}-{nanos}")),
                    PathBuf::from("/tmp").join(format!("td-mpv-t-{tag}-{pid}-{n}-{nanos}")),
                ];
                let dir = candidates
                    .iter()
                    .find(|dir| dir.join("s").as_os_str().as_bytes().len() <= 100)
                    .cloned()
                    .unwrap_or_else(|| candidates[1].clone());
                let mut builder = std::fs::DirBuilder::new();
                builder.mode(0o700);
                match builder.create(&dir) {
                    Ok(()) => {}
                    Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
                    Err(err) => panic!("crear directorio de socket falso: {err}"),
                }
                let pipe = dir.join("s").to_string_lossy().into_owned();
                Self {
                    pipe,
                    cleanup_dir: Some(dir),
                }
            }

            /// Listener en un path existente (para probar relanzamiento con el
            /// mismo endpoint). El directorio lo administra el worker.
            pub fn at_path(pipe: &str) -> Self {
                Self {
                    pipe: pipe.to_owned(),
                    cleanup_dir: None,
                }
            }

            pub async fn accept(self) -> FakeConn {
                let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
                let path = Path::new(self.pipe.as_str());
                loop {
                    if let Some(parent) = path.parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    let listener = match tokio::net::UnixListener::bind(path) {
                        Ok(listener) => listener,
                        Err(err) => {
                            if tokio::time::Instant::now() >= deadline {
                                panic!("timeout creando socket falso: {err}");
                            }
                            // Un socket viejo o un cleanup en carrera pudo
                            // dejar el path; se libera y se reintenta.
                            let _ = std::fs::remove_file(path);
                            tokio::time::sleep(Duration::from_millis(10)).await;
                            continue;
                        }
                    };
                    loop {
                        let remaining =
                            deadline.saturating_duration_since(tokio::time::Instant::now());
                        if remaining.is_zero() {
                            panic!("timeout esperando conexion del worker");
                        }
                        let poll = remaining.min(Duration::from_millis(20));
                        tokio::select! {
                            res = listener.accept() => {
                                let (stream, _) = res.expect("accept del socket falso");
                                drop(listener);
                                // Desenlazar el path apenas aceptado: la conexion
                                // establecida sigue viva y un relanzamiento ve el
                                // endpoint ausente/viejo.
                                let _ = std::fs::remove_file(path);
                                let (read_half, write_half) = tokio::io::split(stream);
                                return FakeConn {
                                    reader: BufReader::new(read_half),
                                    writer: write_half,
                                };
                            }
                            _ = tokio::time::sleep(poll) => {
                                // Si prepare/cleanup desenlazo nuestro socket
                                // mientras esperabamos, se re-bindea el path.
                                if !path.exists() {
                                    break;
                                }
                            }
                        }
                    }
                }
            }
        }

        #[cfg(unix)]
        impl Drop for FakePipe {
            fn drop(&mut self) {
                if let Some(dir) = &self.cleanup_dir {
                    let _ = std::fs::remove_dir_all(dir.as_path());
                }
            }
        }

        pub struct FakeConn {
            pub reader: BufReader<ReadHalf<FakeStream>>,
            pub writer: WriteHalf<FakeStream>,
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
                self.send_end_file_for(reason, None, None).await;
            }

            pub async fn send_end_file_for(
                &mut self,
                reason: &str,
                playlist_entry_id: Option<u64>,
                file_error: Option<&str>,
            ) {
                let mut value = json!({ "event": "end-file", "reason": reason });
                if let Some(id) = playlist_entry_id {
                    value["playlist_entry_id"] = json!(id);
                }
                if let Some(detail) = file_error {
                    value["file_error"] = json!(detail);
                }
                self.send(value).await;
            }

            /// `start-file` (forma real de mpv 0.41/0.42): identifica la entrada
            /// que está por cargar; el siguiente `file-loaded` es suyo.
            pub async fn send_start_file(&mut self, playlist_entry_id: u64) {
                self.send(json!({
                    "event": "start-file",
                    "playlist_entry_id": playlist_entry_id,
                }))
                .await;
            }

            /// `end-file` con `reason: redirect` (mpv expandió una playlist).
            pub async fn send_redirect(&mut self, original: u64, inserted: u64) {
                self.send(json!({
                    "event": "end-file",
                    "reason": "redirect",
                    "playlist_entry_id": original,
                    "playlist_insert_id": inserted,
                    "playlist_insert_num_entries": 1,
                }))
                .await;
            }

            /// Respuesta exitosa a un `loadfile` (intento de Play o de SetNext),
            /// con `data.playlist_entry_id` como la manda mpv 0.41/0.42.
            pub async fn send_load_accepted(
                &mut self,
                request_id: u64,
                playlist_entry_id: Option<u64>,
            ) {
                let data = match playlist_entry_id {
                    Some(id) => json!({ "playlist_entry_id": id }),
                    None => json!(null),
                };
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

        #[cfg(windows)]
        pub fn fake_child_exe() -> PathBuf {
            std::env::var_os("COMSPEC")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(r"C:\Windows\System32\cmd.exe"))
        }

        /// Script ejecutable cacheado por proceso que ignora los argumentos de
        /// mpv y queda vivo hasta que el worker lo mata. Evita re-ejecutar el
        /// binario de tests recursivamente.
        #[cfg(unix)]
        pub fn fake_child_exe() -> PathBuf {
            use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
            use std::sync::OnceLock;

            static PATH: OnceLock<PathBuf> = OnceLock::new();
            static DIR: OnceLock<PathBuf> = OnceLock::new();
            extern "C" fn cleanup_dir() {
                if let Some(dir) = DIR.get() {
                    let _ = std::fs::remove_dir_all(dir);
                }
            }
            PATH.get_or_init(|| {
                let dir = std::env::temp_dir().join(format!(
                    "td-fake-mpv-{}-{:08x}",
                    std::process::id(),
                    rand::random::<u32>()
                ));
                let mut builder = std::fs::DirBuilder::new();
                builder.mode(0o700);
                builder
                    .create(&dir)
                    .expect("crear directorio fake mpv de prueba");
                let _ = DIR.set(dir.clone());
                if unsafe { libc::atexit(cleanup_dir) } != 0 {
                    let _ = std::fs::remove_dir_all(&dir);
                    panic!("registrar cleanup de fake mpv de prueba");
                }
                let path = dir.join("mpv");
                std::fs::write(&path, "#!/bin/sh\nexec sleep 30\n")
                    .expect("crear fake mpv de prueba");
                let mut permissions = std::fs::metadata(&path).unwrap().permissions();
                permissions.set_mode(0o755);
                std::fs::set_permissions(&path, permissions).expect("chmod fake mpv de prueba");
                path
            })
            .clone()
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

        /// Lee el par de `Play` (`loadfile replace` con `request_id`
        /// incremental >= 9 + `set_property pause false`) salteando polls y
        /// devuelve `(request_id, uri)`.
        pub async fn read_play_commands(conn: &mut FakeConn, timeout: Duration) -> (u64, String) {
            let loadfile = conn
                .expect_command(timeout, |value| {
                    value["command"][0] == json!("loadfile")
                        && value["command"][2] == json!("replace")
                })
                .await;
            let request_id = loadfile["request_id"]
                .as_u64()
                .expect("request_id del loadfile replace");
            assert!(
                request_id >= 9,
                "el request_id de Play debe ser incremental >= 9, llegó {request_id}"
            );
            let uri = loadfile["command"][1]
                .as_str()
                .expect("uri de loadfile")
                .to_owned();
            assert_eq!(
                conn.read_cmd(timeout).await,
                json!({"command": ["set_property", "pause", false]})
            );
            (request_id, uri)
        }

        /// Lee el par de `SetNext` (`playlist-clear` + `loadfile append` con
        /// `request_id` incremental >= 9) salteando polls y devuelve
        /// `(request_id, uri)`.
        pub async fn read_set_next_commands(
            conn: &mut FakeConn,
            timeout: Duration,
        ) -> (u64, String) {
            conn.expect_command(timeout, |value| {
                value["command"] == json!(["playlist-clear"])
            })
            .await;
            let append = conn.read_cmd(timeout).await;
            assert_eq!(append["command"][0], json!("loadfile"));
            assert_eq!(append["command"][2], json!("append"));
            let request_id = append["request_id"]
                .as_u64()
                .expect("request_id del append de SetNext");
            assert!(
                request_id >= 9,
                "el request_id de SetNext debe ser incremental >= 9, llegó {request_id}"
            );
            let uri = append["command"][1]
                .as_str()
                .expect("uri de loadfile")
                .to_owned();
            (request_id, uri)
        }

        /// Cliente de IPC desconectado desde el lado servidor: las escrituras
        /// del worker fallan de inmediato (sesión obsoleta).
        pub async fn disconnected_writer(tag: &str) -> WriteHalf<PipeClient> {
            #[cfg(windows)]
            {
                let dead = FakePipe::new(tag);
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
                write_half
            }
            #[cfg(unix)]
            {
                let dead = FakePipe::new(tag);
                let dead_pipe = dead.pipe.clone();
                let (client, conn) = tokio::join!(
                    mpv::connect_pipe(&dead_pipe, Duration::from_secs(1)),
                    dead.accept()
                );
                let client = client.expect("conectar socket muerto");
                drop(conn);
                let (read_half, write_half) = tokio::io::split(client);
                drop(read_half);
                write_half
            }
        }

        /// Hijo de prueba que sigue vivo hasta que lo matan (ping por ~29 s).
        #[cfg(windows)]
        pub fn spawn_sleeper_child() -> Child {
            let ping = std::env::var_os("SystemRoot")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
                .join("System32")
                .join("ping.exe");
            let mut command = tokio::process::Command::new(ping);
            command
                .args(["-n", "30", "127.0.0.1"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true);
            #[cfg(windows)]
            command.creation_flags(CREATE_NO_WINDOW);
            command.spawn().expect("spawn ping de prueba")
        }

        /// Hijo de prueba Unix que sigue vivo hasta que lo matan (~30 s).
        #[cfg(unix)]
        pub fn spawn_sleeper_child() -> Child {
            let mut command = tokio::process::Command::new("/bin/sh");
            command
                .args(["-c", "sleep 30"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true);
            command.spawn().expect("spawn sleep de prueba")
        }

        fn walk_files(dir: &Path, found: &mut Vec<PathBuf>) {
            let Ok(entries) = std::fs::read_dir(dir) else {
                return;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    walk_files(&path, found);
                } else {
                    found.push(path);
                }
            }
        }

        /// Todos los archivos bajo `<cache>/manifests` (de cualquier scope).
        pub fn manifest_files_under(cache: &Path) -> Vec<PathBuf> {
            let mut found = Vec::new();
            walk_files(&cache.join("manifests"), &mut found);
            found
        }

        /// Busca el archivo cuyo nombre coincide con el último segmento de la
        /// URL de un manifiesto (`<registration_id>.m3u8`).
        pub fn manifest_file_named(cache: &Path, uri: &str) -> Option<PathBuf> {
            let name = uri.rsplit('/').next()?;
            manifest_files_under(cache)
                .into_iter()
                .find(|path| path.file_name().and_then(|name| name.to_str()) == Some(name))
        }

        /// Archivo de manifiesto de `uri`, exigiéndolo presente.
        pub fn expect_manifest_file(cache: &Path, uri: &str) -> PathBuf {
            manifest_file_named(cache, uri)
                .unwrap_or_else(|| panic!("no existe el archivo del manifiesto {uri}"))
        }

        /// Espera (acotado) a que el worker retire un registro: URL 404 y
        /// archivo borrado. Necesario cuando la baja ocurre después de escribir
        /// en el pipe (p. ej. `ClearNext` escribe `playlist-clear` primero).
        pub async fn wait_manifest_gone(cache: &Path, uri: &str) {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            loop {
                let gone_on_disk = manifest_file_named(cache, uri).is_none();
                let not_found = match reqwest::get(uri).await {
                    Ok(response) => response.status() == reqwest::StatusCode::NOT_FOUND,
                    Err(_) => false,
                };
                if gone_on_disk && not_found {
                    return;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "el manifiesto {uri} no se retiró a tiempo"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
    }

    #[cfg(any(windows, unix))]
    use fake_mpv::*;

    #[cfg(any(windows, unix))]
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
                token: 0,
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
                "request_id": 9
            })
        );
        assert_eq!(
            conn.read_cmd(Duration::from_secs(2)).await,
            json!({"command": ["set_property", "pause", false]})
        );
        // La respuesta exitosa del loadfile no emite eventos.
        conn.send_command_success(9).await;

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
            PlayerEvent::Started { token: 0 },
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
                token: 0,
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
                "request_id": 10
            })
        );
        conn.send_command_success(10).await;
        handle
            .cmds
            .send(PlayerCmd::SetNext {
                token: 0,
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
                "request_id": 11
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

    #[cfg(any(windows, unix))]
    #[tokio::test]
    async fn worker_reports_eof_as_error_and_relaunches_on_next_play() {
        let cache = tempfile::tempdir().unwrap();
        let fake = FakePipe::new("relaunch");
        let pipe = fake.pipe.clone();
        let (handle, mut events) = spawn_player_with_options(
            fake_child_exe(),
            pipe.clone(),
            Duration::from_millis(1500),
            cache.path().to_path_buf(),
            egui::Context::default(),
        );

        handle
            .cmds
            .send(PlayerCmd::Play {
                token: 0,
                track_id: 1,
                source: PlaySource::Local(PathBuf::from(r"C:\music\a.wav")),
            })
            .unwrap();
        let mut conn = fake.accept().await;
        let (_, uri) = read_play_commands(&mut conn, Duration::from_secs(2)).await;
        assert_eq!(uri, r"C:\music\a.wav");
        conn.send_event("file-loaded").await;
        let got = wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(event, PlayerEvent::Started { token: 0 })
        })
        .await;
        assert_eq!(got, PlayerEvent::Started { token: 0 });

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
                token: 0,
                track_id: 2,
                source: PlaySource::Local(PathBuf::from(r"C:\music\b.wav")),
            })
            .unwrap();
        let got = wait_event(&mut events, Duration::from_secs(3), |event| {
            matches!(
                event,
                PlayerEvent::Unavailable(_) | PlayerEvent::Started { token: 0 }
            )
        })
        .await;
        assert!(
            matches!(got, PlayerEvent::Unavailable(_)),
            "sin pipe nuevo debe emitir Unavailable, llegó {got:?}"
        );

        // Otro Play con el pipe disponible relanza mpv y reconecta; el token
        // original del comando se conserva a través del relanzamiento.
        let mut conn2;
        #[cfg(windows)]
        {
            use tokio::io::BufReader;
            use tokio::net::windows::named_pipe::ServerOptions;
            let server2 = ServerOptions::new()
                .create(&pipe)
                .expect("crear segunda instancia del pipe");
            handle
                .cmds
                .send(PlayerCmd::Play {
                    token: 77,
                    track_id: 3,
                    source: PlaySource::Local(PathBuf::from(r"C:\music\c.wav")),
                })
                .unwrap();
            tokio::time::timeout(Duration::from_secs(3), server2.connect())
                .await
                .expect("timeout esperando reconexión")
                .expect("connect de la segunda instancia");
            let (read_half, write_half) = tokio::io::split(server2);
            conn2 = FakeConn {
                reader: BufReader::new(read_half),
                writer: write_half,
            };
        }
        #[cfg(unix)]
        {
            handle
                .cmds
                .send(PlayerCmd::Play {
                    token: 77,
                    track_id: 3,
                    source: PlaySource::Local(PathBuf::from(r"C:\music\c.wav")),
                })
                .unwrap();
            // El worker debe ejecutar `prepare_ipc_endpoint` (borra sockets
            // viejos) antes de que exista el segundo listener; se crea apenas
            // después y `connect_pipe` reintenta cada 100 ms.
            tokio::time::sleep(Duration::from_millis(150)).await;
            conn2 = FakePipe::at_path(&pipe).accept().await;
        }
        let (_rid, uri) = read_play_commands(&mut conn2, Duration::from_secs(2)).await;
        assert_eq!(uri, r"C:\music\c.wav");
        conn2.send_event("file-loaded").await;
        let got = wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(event, PlayerEvent::Started { token: 77 })
        })
        .await;
        assert_eq!(
            got,
            PlayerEvent::Started { token: 77 },
            "relaunching mpv for the same Play keeps its originating token"
        );

        let shutdown_started = Instant::now();
        let outcome = handle.shutdown_blocking(Duration::from_secs(3));
        assert_eq!(outcome, Ok(()));
        assert!(shutdown_started.elapsed() < Duration::from_secs(3));
    }

    #[cfg(any(windows, unix))]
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
                token: 0,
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
        // Handshake: esperar a que el waiter haya entrado a `wait` (toma el
        // mutex de `outcome` y avisa antes de dormirse en la condvar).
        let deadline = Instant::now() + Duration::from_secs(2);
        while ack.wait_entered.load(Ordering::SeqCst) == 0 {
            assert!(Instant::now() < deadline, "el waiter no entró a wait");
            std::thread::yield_now();
        }
        // El notificador toma el mismo mutex: sólo puede adquirirlo cuando el
        // waiter ya lo liberó para dormirse en `wait_timeout_while`, así que
        // la notificación ocurre mientras espera (nunca antes de que espere).
        for _ in 0..2 {
            let guard = ack.outcome.lock().unwrap();
            ack.cv.notify_all();
            drop(guard);
            std::thread::sleep(Duration::from_millis(30));
        }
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
            shutdown_control: Arc::new(ShutdownControl::default()),
        };
        let started = Instant::now();
        let result = handle.shutdown_blocking(Duration::from_millis(80));
        assert!(result.is_err(), "sin ack debe devolver Err: {result:?}");
        assert!(started.elapsed() >= Duration::from_millis(60));
        assert!(handle.shutdown_control.is_requested());
    }

    #[cfg(any(windows, unix))]
    fn multipart_stream(urls: &[&str]) -> StreamInfo {
        use crate::api::models::{DeliveredQuality, StreamCodec, StreamTier};
        StreamInfo {
            urls: urls.iter().map(|url| (*url).to_owned()).collect(),
            codec: StreamCodec::Flac,
            tier: StreamTier::Lossless,
            delivered: DeliveredQuality::default(),
        }
    }

    #[cfg(any(windows, unix))]
    fn multipart_source(prefix: &str) -> PlaySource {
        let a = format!("https://cdn.example/{prefix}a.flac");
        let b = format!("https://cdn.example/{prefix}b.flac");
        PlaySource::Stream(multipart_stream(&[a.as_str(), b.as_str()]))
    }

    #[cfg(any(windows, unix))]
    struct CleanupLock {
        #[cfg(windows)]
        _file: std::fs::File,
        #[cfg(unix)]
        dir: PathBuf,
        #[cfg(unix)]
        original_permissions: std::fs::Permissions,
    }

    #[cfg(unix)]
    impl Drop for CleanupLock {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(&self.dir, self.original_permissions.clone());
        }
    }

    /// Impide borrar `path` hasta soltar el guard: en Windows mantiene el
    /// archivo abierto sin `FILE_SHARE_DELETE`; en Unix quita el permiso de
    /// escritura a la carpeta contenedora (restaurado en `Drop`).
    #[cfg(any(windows, unix))]
    fn lock_file_exclusively(path: &Path) -> CleanupLock {
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            // share_mode(0): sin FILE_SHARE_DELETE, el borrado falla mientras siga abierto.
            CleanupLock {
                _file: std::fs::OpenOptions::new()
                    .read(true)
                    .share_mode(0)
                    .open(path)
                    .expect("abrir archivo en exclusiva"),
            }
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir = path
                .parent()
                .expect("el archivo bloqueado debe tener carpeta")
                .to_path_buf();
            let original_permissions = std::fs::metadata(&dir)
                .expect("metadata de carpeta de manifiestos")
                .permissions();
            let mut locked = original_permissions.clone();
            locked.set_mode(0o555);
            std::fs::set_permissions(&dir, locked).expect("bloquear carpeta de manifiestos");
            CleanupLock {
                dir,
                original_permissions,
            }
        }
    }

    #[cfg(any(windows, unix))]
    async fn manifest_status(uri: &str) -> reqwest::StatusCode {
        reqwest::get(uri).await.expect("GET manifiesto").status()
    }

    #[cfg(any(windows, unix))]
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
                token: 0,
                track_id: 1,
                source: PlaySource::Local(PathBuf::from(r"C:\music\a.wav")),
            })
            .unwrap();
        let mut conn = fake.accept().await;
        let (first_request_id, uri) = read_play_commands(&mut conn, Duration::from_secs(2)).await;
        assert_eq!(uri, r"C:\music\a.wav");
        assert_eq!(first_request_id, 9);
        conn.send_load_accepted(first_request_id, Some(1)).await;
        conn.send_start_file(1).await;
        conn.send_event("file-loaded").await;
        let got = wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(event, PlayerEvent::Started { token: 0 })
        })
        .await;
        assert_eq!(got, PlayerEvent::Started { token: 0 });

        // Un redirect de una entrada ajena a la actual se ignora y la pista sigue activa.
        conn.send_redirect(99, 100).await;
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(
            events.try_recv().is_err(),
            "redirect ajeno no debe emitir eventos"
        );

        // `end-file` con reason error → Error de reproducción, sin TrackEnded,
        // y deja de consultar propiedades.
        conn.send(json!({
            "event": "end-file",
            "reason": "error",
            "file_error": "unrecognized file format",
        }))
        .await;
        let got = wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(
                event,
                PlayerEvent::Error(_) | PlayerEvent::TrackEnded | PlayerEvent::Started { token: 0 }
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
                token: 0,
                track_id: 2,
                source: PlaySource::Local(PathBuf::from(r"C:\music\b.wav")),
            })
            .unwrap();
        let (second_request_id, uri) = read_play_commands(&mut conn, Duration::from_secs(2)).await;
        assert_eq!(uri, r"C:\music\b.wav");
        assert_eq!(second_request_id, 10);
        conn.send_load_accepted(second_request_id, Some(2)).await;
        conn.send_event("file-loaded").await;
        let got = wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(event, PlayerEvent::Started { token: 0 })
        })
        .await;
        assert_eq!(got, PlayerEvent::Started { token: 0 });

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
                token: 0,
                track_id: 3,
                source: PlaySource::Local(PathBuf::from(r"C:\music\c.wav")),
            })
            .unwrap();
        let (next_request_id, next_uri) =
            read_set_next_commands(&mut conn, Duration::from_secs(2)).await;
        assert!(next_request_id > second_request_id);
        assert_eq!(next_uri, r"C:\music\c.wav");
        conn.send_event("file-loaded").await;
        let got = wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(event, PlayerEvent::Started { token: 0 })
        })
        .await;
        assert_eq!(got, PlayerEvent::Started { token: 0 });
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

    #[cfg(any(windows, unix))]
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
                token: 0,
                track_id: 1,
                source: PlaySource::Local(PathBuf::from(r"C:\music\a.wav")),
            })
            .unwrap();
        let mut conn = fake.accept().await;
        let (first_play_id, uri) = read_play_commands(&mut conn, Duration::from_secs(2)).await;
        assert_eq!(first_play_id, 9);
        assert_eq!(uri, r"C:\music\a.wav");

        // Falla el loadfile de este intento → Error y deja de estar activo.
        conn.send_command_error(first_play_id, "unrecognized file format")
            .await;
        let got = wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(
                event,
                PlayerEvent::Error(_) | PlayerEvent::Started { token: 0 }
            )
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

        // Play exitoso: la respuesta success de su request_id no emite eventos.
        handle
            .cmds
            .send(PlayerCmd::Play {
                token: 0,
                track_id: 2,
                source: PlaySource::Local(PathBuf::from(r"C:\music\b.wav")),
            })
            .unwrap();
        let (second_play_id, uri) = read_play_commands(&mut conn, Duration::from_secs(2)).await;
        assert_eq!(second_play_id, 10);
        assert_eq!(uri, r"C:\music\b.wav");
        conn.send_command_success(second_play_id).await;
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(
            events.try_recv().is_err(),
            "el éxito de Play no emite eventos"
        );

        // SetNext que falla (request_id incremental propio) → NextFailed.
        handle
            .cmds
            .send(PlayerCmd::SetNext {
                token: 0,
                track_id: 3,
                source: PlaySource::Local(PathBuf::from(r"C:\music\c.wav")),
            })
            .unwrap();
        let (first_next_id, uri) = read_set_next_commands(&mut conn, Duration::from_secs(2)).await;
        assert_eq!(first_next_id, 11);
        assert_eq!(uri, r"C:\music\c.wav");
        conn.send_command_error(first_next_id, "loading failed")
            .await;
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

        // SetNext exitoso (request_id incremental siguiente) no emite NextFailed ni otro evento.
        handle
            .cmds
            .send(PlayerCmd::SetNext {
                token: 0,
                track_id: 4,
                source: PlaySource::Local(PathBuf::from(r"C:\music\d.wav")),
            })
            .unwrap();
        let (second_next_id, uri) = read_set_next_commands(&mut conn, Duration::from_secs(2)).await;
        assert_eq!(second_next_id, 12);
        assert_eq!(uri, r"C:\music\d.wav");
        conn.send_command_success(second_next_id).await;
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(
            events.try_recv().is_err(),
            "el éxito de SetNext no emite eventos"
        );

        let outcome = handle.shutdown_blocking(Duration::from_secs(3));
        assert_eq!(outcome, Ok(()));
    }

    #[cfg(any(windows, unix))]
    #[tokio::test]
    async fn worker_retires_manifests_on_stop_eof_replace_and_failure() {
        use serde_json::json;

        let cache = tempfile::tempdir().unwrap();
        let cache_path = cache.path().to_path_buf();
        let fake = FakePipe::new("manifests");
        let (handle, mut events) = spawn_player_with_options(
            fake_child_exe(),
            fake.pipe.clone(),
            Duration::from_secs(2),
            cache_path.clone(),
            egui::Context::default(),
        );
        let multi = |prefix: &str| {
            let a = format!("https://cdn.example/{prefix}a.flac");
            let b = format!("https://cdn.example/{prefix}b.flac");
            PlaySource::Stream(multipart_stream(&[a.as_str(), b.as_str()]))
        };

        // Play multiparte 10 → registro propio servido en disco y por HTTP.
        handle
            .cmds
            .send(PlayerCmd::Play {
                token: 0,
                track_id: 10,
                source: multi("10"),
            })
            .unwrap();
        let mut conn = fake.accept().await;
        let (play10_id, uri10) = read_play_commands(&mut conn, Duration::from_secs(2)).await;
        let file10 = expect_manifest_file(&cache_path, &uri10);
        assert!(file10.is_file());
        assert_eq!(manifest_status(&uri10).await, reqwest::StatusCode::OK);
        conn.send_load_accepted(play10_id, Some(1)).await;
        conn.send_start_file(1).await;
        conn.send_event("file-loaded").await;
        wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(event, PlayerEvent::Started { token: 0 })
        })
        .await;

        // SetNext 11 → servido; SetNext 12 reemplaza → se retira sólo 11.
        handle
            .cmds
            .send(PlayerCmd::SetNext {
                token: 0,
                track_id: 11,
                source: multi("11"),
            })
            .unwrap();
        let (_, uri11) = read_set_next_commands(&mut conn, Duration::from_secs(2)).await;
        let file11 = expect_manifest_file(&cache_path, &uri11);
        assert_ne!(uri11, uri10);
        assert_eq!(manifest_status(&uri11).await, reqwest::StatusCode::OK);

        handle
            .cmds
            .send(PlayerCmd::SetNext {
                token: 0,
                track_id: 12,
                source: multi("12"),
            })
            .unwrap();
        let (_, uri12) = read_set_next_commands(&mut conn, Duration::from_secs(2)).await;
        let file12 = expect_manifest_file(&cache_path, &uri12);
        assert!(
            file11.is_file(),
            "la siguiente reemplazada pasa a lingering: no se revoca de inmediato"
        );
        assert_eq!(manifest_status(&uri11).await, reqwest::StatusCode::OK);
        assert_eq!(manifest_status(&uri12).await, reqwest::StatusCode::OK);
        assert!(file10.is_file(), "el manifiesto actual sigue servido");

        // ClearNext retira el siguiente (12) del slot activo: pasa a lingering
        // (mpv conserva la actual en playlist-clear), así que sigue servido.
        handle.cmds.send(PlayerCmd::ClearNext).unwrap();
        conn.expect_command(Duration::from_secs(2), |value| {
            value["command"] == json!(["playlist-clear"])
        })
        .await;
        assert!(file12.is_file());
        assert_eq!(manifest_status(&uri12).await, reqwest::StatusCode::OK);
        assert_eq!(manifest_status(&uri11).await, reqwest::StatusCode::OK);
        assert_eq!(manifest_status(&uri10).await, reqwest::StatusCode::OK);

        // SetNext 13 + EOF de 10: se retira 10; el siguiente (13) queda servido
        // para el avance sin cortes y pasa a ser el actual.
        handle
            .cmds
            .send(PlayerCmd::SetNext {
                token: 0,
                track_id: 13,
                source: multi("13"),
            })
            .unwrap();
        let (_, uri13) = read_set_next_commands(&mut conn, Duration::from_secs(2)).await;
        let file13 = expect_manifest_file(&cache_path, &uri13);
        conn.send_end_file("eof").await;
        let got = wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(event, PlayerEvent::TrackEnded | PlayerEvent::Error(_))
        })
        .await;
        assert_eq!(got, PlayerEvent::TrackEnded);
        assert!(
            !file10.exists(),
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
        assert_eq!(
            manifest_status(&uri11).await,
            reqwest::StatusCode::OK,
            "11 sigue lingering mientras no se confirme que mpv la descartó"
        );
        assert!(file12.is_file(), "12 sigue lingering tras ClearNext");
        conn.send_event("file-loaded").await;
        wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(event, PlayerEvent::Started { token: 0 })
        })
        .await;
        assert_eq!(manifest_status(&uri13).await, reqwest::StatusCode::OK);

        // Stop retira el actual (13) y purga los lingering (11 y 12).
        handle.cmds.send(PlayerCmd::Stop).unwrap();
        conn.expect_command(Duration::from_secs(2), |value| {
            value["command"] == json!(["stop"])
        })
        .await;
        assert!(!file13.exists());
        assert_eq!(
            manifest_status(&uri13).await,
            reqwest::StatusCode::NOT_FOUND
        );
        assert!(!file11.exists());
        assert_eq!(
            manifest_status(&uri11).await,
            reqwest::StatusCode::NOT_FOUND
        );
        assert!(!file12.exists());
        assert_eq!(
            manifest_status(&uri12).await,
            reqwest::StatusCode::NOT_FOUND
        );

        // Play reemplaza al actual: 14 se retira cuando entra 15.
        handle
            .cmds
            .send(PlayerCmd::Play {
                token: 0,
                track_id: 14,
                source: multi("14"),
            })
            .unwrap();
        let (_, uri14) = read_play_commands(&mut conn, Duration::from_secs(2)).await;
        let file14 = expect_manifest_file(&cache_path, &uri14);
        assert_eq!(manifest_status(&uri14).await, reqwest::StatusCode::OK);
        handle
            .cmds
            .send(PlayerCmd::Play {
                token: 0,
                track_id: 15,
                source: multi("15"),
            })
            .unwrap();
        let (_, uri15) = read_play_commands(&mut conn, Duration::from_secs(2)).await;
        let file15 = expect_manifest_file(&cache_path, &uri15);
        assert!(
            !file14.exists(),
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
            matches!(event, PlayerEvent::Started { token: 0 })
        })
        .await;
        conn.send_end_file("error").await;
        let got = wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(event, PlayerEvent::Error(_) | PlayerEvent::TrackEnded)
        })
        .await;
        assert!(matches!(got, PlayerEvent::Error(_)));
        assert!(
            !file15.exists(),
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
                token: 0,
                track_id: 16,
                source: multi("16"),
            })
            .unwrap();
        let (_, uri16) = read_play_commands(&mut conn, Duration::from_secs(2)).await;
        let file16 = expect_manifest_file(&cache_path, &uri16);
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
            !file16.exists(),
            "la caída de mpv debe retirar el manifiesto actual"
        );
        assert_eq!(
            manifest_status(&uri16).await,
            reqwest::StatusCode::NOT_FOUND
        );

        let outcome = handle.shutdown_blocking(Duration::from_secs(3));
        assert_eq!(outcome, Ok(()));
        assert!(
            manifest_files_under(&cache_path).is_empty(),
            "el apagado no debe dejar manifiestos en disco"
        );
    }

    #[cfg(any(windows, unix))]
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
                token: 0,
                track_id: 21,
                source: PlaySource::Stream(multipart_stream(&[
                    "https://cdn.example/21a.flac",
                    "https://cdn.example/21b.flac",
                ])),
            })
            .unwrap();
        let mut conn = fake.accept().await;
        let (_, uri) = read_play_commands(&mut conn, Duration::from_secs(2)).await;
        let file = expect_manifest_file(cache.path(), &uri);
        let file_name = file.file_name().unwrap().to_string_lossy().into_owned();
        assert!(file.is_file());

        // Bloquear el archivo/carpeta impide el borrado (Windows: handle sin
        // FILE_SHARE_DELETE; Unix: carpeta sin permiso de escritura).
        let lock = lock_file_exclusively(&file);
        let result = handle.shutdown_blocking(Duration::from_secs(3));
        let message = result.expect_err("el apagado debe informar el error de limpieza");
        assert!(
            message.contains(&file_name),
            "mensaje poco claro: {message}"
        );
        assert!(file.exists());
        drop(lock);
    }

    #[cfg(any(windows, unix))]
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
            Arc::new(ShutdownControl::default()),
        );

        // Sesión obsoleta: el pipe fue desconectado del lado servidor, pero el
        // worker todavía no procesó `IpcMsg::Closed`.
        let write_half = disconnected_writer("retry-dead").await;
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

        let (keep_going, mut conn) = tokio::join!(
            worker.handle_cmd(PlayerCmd::Play {
                token: 0,
                track_id: 1,
                source: PlaySource::Local(PathBuf::from(r"C:\music\a.wav")),
            }),
            pipe.accept()
        );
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
        let (_rid, uri) = read_play_commands(&mut conn, Duration::from_secs(2)).await;
        assert_eq!(uri, r"C:\music\a.wav");

        // Un Play posterior sobre la sesión nueva escribe una sola vez, sin reintentos.
        let keep_going = worker
            .handle_cmd(PlayerCmd::Play {
                token: 0,
                track_id: 2,
                source: PlaySource::Local(PathBuf::from(r"C:\music\b.wav")),
            })
            .await;
        assert!(keep_going);
        let (_rid2, uri2) = read_play_commands(&mut conn, Duration::from_secs(2)).await;
        assert_eq!(uri2, r"C:\music\b.wav");
        assert!(
            events.try_recv().is_err(),
            "una escritura exitosa no emite Error ni reintenta"
        );

        assert_eq!(worker.cleanup().await, Ok(()));
    }

    #[cfg(any(windows, unix))]
    #[tokio::test]
    async fn worker_ignores_stale_end_file_after_play_replacement() {
        let cache = tempfile::tempdir().unwrap();
        let cache_path = cache.path().to_path_buf();
        let fake = FakePipe::new("stale-eof");
        let (handle, mut events) = spawn_player_with_options(
            fake_child_exe(),
            fake.pipe.clone(),
            Duration::from_secs(2),
            cache_path.clone(),
            egui::Context::default(),
        );

        // Play A (entry 1) aceptado y sonando.
        handle
            .cmds
            .send(PlayerCmd::Play {
                token: 0,
                track_id: 1,
                source: multipart_source("a"),
            })
            .unwrap();
        let mut conn = fake.accept().await;
        let (rid_a, uri_a) = read_play_commands(&mut conn, Duration::from_secs(2)).await;
        conn.send_load_accepted(rid_a, Some(1)).await;
        conn.send_event("file-loaded").await;
        wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(event, PlayerEvent::Started { token: 0 })
        })
        .await;

        // SetNext B (entry 2) aceptado.
        handle
            .cmds
            .send(PlayerCmd::SetNext {
                token: 0,
                track_id: 2,
                source: multipart_source("b"),
            })
            .unwrap();
        let (rid_b, uri_b) = read_set_next_commands(&mut conn, Duration::from_secs(2)).await;
        conn.send_load_accepted(rid_b, Some(2)).await;

        // Play C reemplaza la playlist: A se retira al enviar; B sigue servido
        // hasta que mpv acepta el `loadfile replace`.
        handle
            .cmds
            .send(PlayerCmd::Play {
                token: 0,
                track_id: 3,
                source: multipart_source("c"),
            })
            .unwrap();
        let (rid_c, uri_c) = read_play_commands(&mut conn, Duration::from_secs(2)).await;
        assert_eq!(
            manifest_status(&uri_a).await,
            reqwest::StatusCode::NOT_FOUND
        );
        assert_eq!(
            manifest_status(&uri_b).await,
            reqwest::StatusCode::OK,
            "B no se retira hasta que mpv acepta el replace"
        );
        assert_eq!(manifest_status(&uri_c).await, reqwest::StatusCode::OK);

        // EOF viejo de A (entry 1) encolado después de Play C (reply aún sin
        // llegar): no emite TrackEnded ni toca los manifiestos.
        conn.send_end_file_for("eof", Some(1), None).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            events.try_recv().is_err(),
            "el EOF de la entrada reemplazada debe ignorarse"
        );
        assert_eq!(manifest_status(&uri_c).await, reqwest::StatusCode::OK);
        assert_eq!(manifest_status(&uri_b).await, reqwest::StatusCode::OK);

        // mpv acepta el replace: C (entry 3) es la actual y se retira el next viejo (B).
        conn.send_load_accepted(rid_c, Some(3)).await;
        conn.send_event("file-loaded").await;
        let got = wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(event, PlayerEvent::Started { token: 0 })
        })
        .await;
        assert_eq!(got, PlayerEvent::Started { token: 0 });
        assert_eq!(
            manifest_status(&uri_b).await,
            reqwest::StatusCode::NOT_FOUND,
            "el replace aceptado descarta la cola previa"
        );
        assert!(manifest_file_named(&cache_path, &uri_b).is_none());
        assert_eq!(manifest_status(&uri_c).await, reqwest::StatusCode::OK);

        // Otro EOF tardío de A sigue ignorándose; el polling de C sigue activo.
        conn.send_end_file_for("eof", Some(1), None).await;
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert!(events.try_recv().is_err());
        assert_eq!(manifest_status(&uri_c).await, reqwest::StatusCode::OK);
        assert_eq!(
            read_poll_batch(&mut conn, Duration::from_secs(2))
                .await
                .len(),
            6,
            "C debe seguir consultando propiedades"
        );

        // El EOF real de C (entry 3) sí termina la pista y retira su manifiesto.
        conn.send_end_file_for("eof", Some(3), None).await;
        let got = wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(event, PlayerEvent::TrackEnded | PlayerEvent::Error(_))
        })
        .await;
        assert_eq!(got, PlayerEvent::TrackEnded);
        assert_eq!(
            manifest_status(&uri_c).await,
            reqwest::StatusCode::NOT_FOUND
        );
        assert!(manifest_file_named(&cache_path, &uri_c).is_none());
        assert!(events.try_recv().is_err());

        let outcome = handle.shutdown_blocking(Duration::from_secs(3));
        assert_eq!(outcome, Ok(()));
        assert!(manifest_files_under(&cache_path).is_empty());
    }

    #[cfg(any(windows, unix))]
    #[tokio::test]
    async fn worker_reports_error_for_promoted_next_before_started() {
        let cache = tempfile::tempdir().unwrap();
        let cache_path = cache.path().to_path_buf();
        let fake = FakePipe::new("promoted-fail");
        let (handle, mut events) = spawn_player_with_options(
            fake_child_exe(),
            fake.pipe.clone(),
            Duration::from_secs(2),
            cache_path.clone(),
            egui::Context::default(),
        );

        // Play A (entry 1) + SetNext B (entry 2), ambos multiparte.
        handle
            .cmds
            .send(PlayerCmd::Play {
                token: 0,
                track_id: 1,
                source: multipart_source("a"),
            })
            .unwrap();
        let mut conn = fake.accept().await;
        let (rid_a, uri_a) = read_play_commands(&mut conn, Duration::from_secs(2)).await;
        conn.send_load_accepted(rid_a, Some(1)).await;
        conn.send_event("file-loaded").await;
        wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(event, PlayerEvent::Started { token: 0 })
        })
        .await;
        handle
            .cmds
            .send(PlayerCmd::SetNext {
                token: 0,
                track_id: 2,
                source: multipart_source("b"),
            })
            .unwrap();
        let (rid_b, uri_b) = read_set_next_commands(&mut conn, Duration::from_secs(2)).await;
        conn.send_load_accepted(rid_b, Some(2)).await;

        // EOF de A: TrackEnded; se retira A y B queda promovida, aún sin Started
        // (el polling queda apagado hasta que B arranque).
        conn.send_end_file_for("eof", Some(1), None).await;
        let got = wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(event, PlayerEvent::TrackEnded | PlayerEvent::Error(_))
        })
        .await;
        assert_eq!(got, PlayerEvent::TrackEnded);
        assert_eq!(
            manifest_status(&uri_a).await,
            reqwest::StatusCode::NOT_FOUND
        );
        assert!(manifest_file_named(&cache_path, &uri_a).is_none());
        assert_eq!(manifest_status(&uri_b).await, reqwest::StatusCode::OK);

        // B falla antes de `Started`: el error debe informarse igual y retirar B.
        conn.send_end_file_for("error", Some(2), Some("unrecognized file format"))
            .await;
        let got = wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(
                event,
                PlayerEvent::Error(_) | PlayerEvent::TrackEnded | PlayerEvent::Started { token: 0 }
            )
        })
        .await;
        assert_eq!(
            got,
            PlayerEvent::Error("mpv failed to play the track: unrecognized file format".to_owned())
        );
        assert_eq!(
            manifest_status(&uri_b).await,
            reqwest::StatusCode::NOT_FOUND
        );
        assert!(manifest_file_named(&cache_path, &uri_b).is_none());

        // Tras el fallo no debe quedar polling activo.
        conn.drain_quiet(Duration::from_millis(250)).await;
        assert!(
            conn.read_line(Duration::from_millis(900)).await.is_none(),
            "no debe haber polling tras el fallo de la siguiente promovida"
        );

        let outcome = handle.shutdown_blocking(Duration::from_secs(3));
        assert_eq!(outcome, Ok(()));
        assert!(manifest_files_under(&cache_path).is_empty());
    }

    #[cfg(any(windows, unix))]
    #[tokio::test]
    async fn play_rejection_keeps_queued_next_manifest() {
        let cache = tempfile::tempdir().unwrap();
        let cache_path = cache.path().to_path_buf();
        let fake = FakePipe::new("play-reject");
        let (handle, mut events) = spawn_player_with_options(
            fake_child_exe(),
            fake.pipe.clone(),
            Duration::from_secs(2),
            cache_path.clone(),
            egui::Context::default(),
        );

        handle
            .cmds
            .send(PlayerCmd::Play {
                token: 0,
                track_id: 1,
                source: multipart_source("a"),
            })
            .unwrap();
        let mut conn = fake.accept().await;
        let (rid_a, _uri_a) = read_play_commands(&mut conn, Duration::from_secs(2)).await;
        conn.send_load_accepted(rid_a, Some(1)).await;
        conn.send_event("file-loaded").await;
        wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(event, PlayerEvent::Started { token: 0 })
        })
        .await;

        handle
            .cmds
            .send(PlayerCmd::SetNext {
                token: 0,
                track_id: 2,
                source: multipart_source("b"),
            })
            .unwrap();
        let (_rid_b, uri_b) = read_set_next_commands(&mut conn, Duration::from_secs(2)).await;
        assert_eq!(manifest_status(&uri_b).await, reqwest::StatusCode::OK);

        // Play C rechazado por mpv: se informa Error, se retira C y la cola
        // previa (B) sigue registrada porque mpv no aceptó el replace.
        handle
            .cmds
            .send(PlayerCmd::Play {
                token: 0,
                track_id: 3,
                source: multipart_source("c"),
            })
            .unwrap();
        let (rid_c, uri_c) = read_play_commands(&mut conn, Duration::from_secs(2)).await;
        conn.send_command_error(rid_c, "invalid parameter").await;
        let got = wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(
                event,
                PlayerEvent::Error(_) | PlayerEvent::Started { token: 0 }
            )
        })
        .await;
        assert_eq!(
            got,
            PlayerEvent::Error("mpv failed to load the track: invalid parameter".to_owned())
        );
        assert_eq!(
            manifest_status(&uri_c).await,
            reqwest::StatusCode::NOT_FOUND
        );
        assert!(manifest_file_named(&cache_path, &uri_c).is_none());
        assert_eq!(
            manifest_status(&uri_b).await,
            reqwest::StatusCode::OK,
            "un Play rechazado no debe retirar la siguiente encolada"
        );
        assert!(manifest_file_named(&cache_path, &uri_b).is_some());

        let outcome = handle.shutdown_blocking(Duration::from_secs(3));
        assert_eq!(outcome, Ok(()));
        assert!(manifest_files_under(&cache_path).is_empty());
    }

    #[cfg(any(windows, unix))]
    #[tokio::test]
    async fn worker_ignores_stale_next_failure_after_newer_prefetch() {
        let cache = tempfile::tempdir().unwrap();
        let cache_path = cache.path().to_path_buf();
        let fake = FakePipe::new("stale-next");
        let (handle, mut events) = spawn_player_with_options(
            fake_child_exe(),
            fake.pipe.clone(),
            Duration::from_secs(2),
            cache_path.clone(),
            egui::Context::default(),
        );

        handle
            .cmds
            .send(PlayerCmd::Play {
                token: 0,
                track_id: 1,
                source: multipart_source("a"),
            })
            .unwrap();
        let mut conn = fake.accept().await;
        let (rid_a, uri_a) = read_play_commands(&mut conn, Duration::from_secs(2)).await;
        conn.send_load_accepted(rid_a, Some(1)).await;
        conn.send_start_file(1).await;
        conn.send_event("file-loaded").await;
        wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(event, PlayerEvent::Started { token: 0 })
        })
        .await;

        // Intento A de SetNext (B): queda pendiente de reply.
        handle
            .cmds
            .send(PlayerCmd::SetNext {
                token: 0,
                track_id: 2,
                source: multipart_source("b"),
            })
            .unwrap();
        let (rid_b, uri_b) = read_set_next_commands(&mut conn, Duration::from_secs(2)).await;
        assert!(rid_b > rid_a);

        // SetNext C reemplaza a B (request_id incremental distinto); B pasa a
        // lingering: sigue servida mientras mpv no confirme que la descartó.
        handle
            .cmds
            .send(PlayerCmd::SetNext {
                token: 0,
                track_id: 3,
                source: multipart_source("c"),
            })
            .unwrap();
        let (rid_c, uri_c) = read_set_next_commands(&mut conn, Duration::from_secs(2)).await;
        assert_eq!(rid_c, rid_b + 1);
        assert_ne!(uri_b, uri_c);
        assert_eq!(
            manifest_status(&uri_b).await,
            reqwest::StatusCode::OK,
            "B queda lingering tras ser reemplazada (sin 404 durante el handoff)"
        );
        assert!(manifest_file_named(&cache_path, &uri_b).is_some());
        assert_eq!(manifest_status(&uri_c).await, reqwest::StatusCode::OK);

        // Falla TARDÍA del intento B (su request_id): se ignora para la UI y
        // purga el lingering de B (mpv rechazó su append); no emite NextFailed
        // ni retira el manifiesto de C.
        conn.send_command_error(rid_b, "loading failed").await;
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(
            events.try_recv().is_err(),
            "un fallo de un intento viejo no debe emitir NextFailed"
        );
        assert_eq!(
            manifest_status(&uri_b).await,
            reqwest::StatusCode::NOT_FOUND,
            "el rechazo tardío de B purga su lingering"
        );
        assert!(manifest_file_named(&cache_path, &uri_b).is_none());
        assert_eq!(
            manifest_status(&uri_c).await,
            reqwest::StatusCode::OK,
            "C no debe retirarse por el fallo tardío de B"
        );
        assert!(manifest_file_named(&cache_path, &uri_c).is_some());

        // C aceptada (entry 2) y luego EOF de A: C se promueve y sigue servida.
        conn.send_load_accepted(rid_c, Some(2)).await;
        conn.send_end_file_for("eof", Some(1), None).await;
        let got = wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(
                event,
                PlayerEvent::TrackEnded | PlayerEvent::NextFailed(_) | PlayerEvent::Error(_)
            )
        })
        .await;
        assert_eq!(got, PlayerEvent::TrackEnded);
        assert_eq!(
            manifest_status(&uri_a).await,
            reqwest::StatusCode::NOT_FOUND
        );
        assert_eq!(manifest_status(&uri_c).await, reqwest::StatusCode::OK);
        conn.send_event("file-loaded").await;
        wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(event, PlayerEvent::Started { token: 0 })
        })
        .await;

        // EOF de C (entry 2): recién ahí se retira su registro.
        conn.send_end_file_for("eof", Some(2), None).await;
        let got = wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(event, PlayerEvent::TrackEnded | PlayerEvent::Error(_))
        })
        .await;
        assert_eq!(got, PlayerEvent::TrackEnded);
        assert_eq!(
            manifest_status(&uri_c).await,
            reqwest::StatusCode::NOT_FOUND
        );
        assert!(manifest_files_under(&cache_path).is_empty());

        let outcome = handle.shutdown_blocking(Duration::from_secs(3));
        assert_eq!(outcome, Ok(()));
    }

    #[cfg(any(windows, unix))]
    #[tokio::test]
    async fn worker_same_track_current_and_next_get_distinct_manifest_registrations() {
        let cache = tempfile::tempdir().unwrap();
        let cache_path = cache.path().to_path_buf();
        let fake = FakePipe::new("same-track");
        let (handle, mut events) = spawn_player_with_options(
            fake_child_exe(),
            fake.pipe.clone(),
            Duration::from_secs(2),
            cache_path.clone(),
            egui::Context::default(),
        );
        let source = multipart_source("dup");

        // La misma pista (mismo track_id y URLs) dos veces: actual y siguiente.
        handle
            .cmds
            .send(PlayerCmd::Play {
                token: 0,
                track_id: 10,
                source: source.clone(),
            })
            .unwrap();
        let mut conn = fake.accept().await;
        let (rid_first, uri_first) = read_play_commands(&mut conn, Duration::from_secs(2)).await;
        conn.send_load_accepted(rid_first, Some(1)).await;
        conn.send_event("file-loaded").await;
        wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(event, PlayerEvent::Started { token: 0 })
        })
        .await;

        handle
            .cmds
            .send(PlayerCmd::SetNext {
                token: 0,
                track_id: 10,
                source,
            })
            .unwrap();
        let (rid_next, uri_second) =
            read_set_next_commands(&mut conn, Duration::from_secs(2)).await;
        assert_ne!(
            uri_first, uri_second,
            "cada carga multiparte debe tener su propio registro"
        );
        let file_first = expect_manifest_file(&cache_path, &uri_first);
        let file_second = expect_manifest_file(&cache_path, &uri_second);
        assert!(file_first.is_file() && file_second.is_file());
        assert_eq!(manifest_status(&uri_first).await, reqwest::StatusCode::OK);
        assert_eq!(manifest_status(&uri_second).await, reqwest::StatusCode::OK);
        conn.send_load_accepted(rid_next, Some(2)).await;

        // EOF de la primera carga: se retira sólo su registro; la segunda sigue servida.
        conn.send_end_file_for("eof", Some(1), None).await;
        let got = wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(event, PlayerEvent::TrackEnded | PlayerEvent::Error(_))
        })
        .await;
        assert_eq!(got, PlayerEvent::TrackEnded);
        assert!(!file_first.exists());
        assert_eq!(
            manifest_status(&uri_first).await,
            reqwest::StatusCode::NOT_FOUND
        );
        assert!(file_second.is_file());
        assert_eq!(
            manifest_status(&uri_second).await,
            reqwest::StatusCode::OK,
            "la segunda carga de la misma pista no debe retirarse con el EOF de la primera"
        );
        conn.send_event("file-loaded").await;
        wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(event, PlayerEvent::Started { token: 0 })
        })
        .await;

        // EOF de la segunda carga: ahora sí se retira su registro.
        conn.send_end_file_for("eof", Some(2), None).await;
        let got = wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(event, PlayerEvent::TrackEnded | PlayerEvent::Error(_))
        })
        .await;
        assert_eq!(got, PlayerEvent::TrackEnded);
        assert!(!file_second.exists());
        assert_eq!(
            manifest_status(&uri_second).await,
            reqwest::StatusCode::NOT_FOUND
        );
        assert!(manifest_files_under(&cache_path).is_empty());

        let outcome = handle.shutdown_blocking(Duration::from_secs(3));
        assert_eq!(outcome, Ok(()));
    }

    #[cfg(any(windows, unix))]
    #[tokio::test]
    async fn clear_next_lingers_next_manifest_when_mpv_already_advanced() {
        use serde_json::json;

        let cache = tempfile::tempdir().unwrap();
        let cache_path = cache.path().to_path_buf();
        let fake = FakePipe::new("clear-linger");
        let (handle, mut events) = spawn_player_with_options(
            fake_child_exe(),
            fake.pipe.clone(),
            Duration::from_secs(2),
            cache_path.clone(),
            egui::Context::default(),
        );

        // Play A multiparte (entry 1) y SetNext B multiparte (entry 2).
        handle
            .cmds
            .send(PlayerCmd::Play {
                token: 0,
                track_id: 1,
                source: multipart_source("a"),
            })
            .unwrap();
        let mut conn = fake.accept().await;
        let (rid_a, uri_a) = read_play_commands(&mut conn, Duration::from_secs(2)).await;
        conn.send_load_accepted(rid_a, Some(1)).await;
        conn.send_start_file(1).await;
        conn.send_event("file-loaded").await;
        wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(event, PlayerEvent::Started { token: 0 })
        })
        .await;

        handle
            .cmds
            .send(PlayerCmd::SetNext {
                token: 0,
                track_id: 2,
                source: multipart_source("b"),
            })
            .unwrap();
        let (rid_b, uri_b) = read_set_next_commands(&mut conn, Duration::from_secs(2)).await;
        conn.send_load_accepted(rid_b, Some(2)).await;
        assert_eq!(manifest_status(&uri_b).await, reqwest::StatusCode::OK);

        // mpv ya avanzó A→B (sus eventos están encolados en el IPC), pero el
        // worker procesa ClearNext primero: B pasa a lingering y NO se revoca.
        handle.cmds.send(PlayerCmd::ClearNext).unwrap();
        conn.expect_command(Duration::from_secs(2), |value| {
            value["command"] == json!(["playlist-clear"])
        })
        .await;
        assert!(manifest_file_named(&cache_path, &uri_b).is_some());
        assert_eq!(
            manifest_status(&uri_b).await,
            reqwest::StatusCode::OK,
            "B lingering sigue servida: mpv pudo haberla hecho actual"
        );
        assert_eq!(manifest_status(&uri_a).await, reqwest::StatusCode::OK);

        // Llegan los eventos encolados: EOF de A (entry 1) → TrackEnded; se
        // retira A pero B (lingering) sigue servida (sin 404 en el handoff).
        conn.send_end_file_for("eof", Some(1), None).await;
        let got = wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(event, PlayerEvent::TrackEnded | PlayerEvent::Error(_))
        })
        .await;
        assert_eq!(got, PlayerEvent::TrackEnded);
        assert_eq!(
            manifest_status(&uri_a).await,
            reqwest::StatusCode::NOT_FOUND
        );
        assert_eq!(
            manifest_status(&uri_b).await,
            reqwest::StatusCode::OK,
            "B no debe dar 404 durante el handoff"
        );

        // `start-file` de B (entry 2) la promueve de lingering a actual; su
        // `file-loaded` emite Started.
        conn.send_start_file(2).await;
        conn.send_event("file-loaded").await;
        let got = wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(
                event,
                PlayerEvent::Started { token: 0 } | PlayerEvent::Error(_) | PlayerEvent::TrackEnded
            )
        })
        .await;
        assert_eq!(got, PlayerEvent::Started { token: 0 });
        assert_eq!(manifest_status(&uri_b).await, reqwest::StatusCode::OK);

        // El EOF de B (entry 2) sí se acepta: TrackEnded y se retira su registro.
        conn.send_end_file_for("eof", Some(2), None).await;
        let got = wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(event, PlayerEvent::TrackEnded | PlayerEvent::Error(_))
        })
        .await;
        assert_eq!(got, PlayerEvent::TrackEnded);
        assert_eq!(
            manifest_status(&uri_b).await,
            reqwest::StatusCode::NOT_FOUND
        );
        assert!(manifest_file_named(&cache_path, &uri_b).is_none());

        // Segunda parte: un lingering que mpv descartó se purga en Stop.
        handle
            .cmds
            .send(PlayerCmd::Play {
                token: 0,
                track_id: 3,
                source: multipart_source("c"),
            })
            .unwrap();
        let (rid_c, uri_c) = read_play_commands(&mut conn, Duration::from_secs(2)).await;
        conn.send_load_accepted(rid_c, Some(3)).await;
        conn.send_start_file(3).await;
        conn.send_event("file-loaded").await;
        wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(event, PlayerEvent::Started { token: 0 })
        })
        .await;
        handle
            .cmds
            .send(PlayerCmd::SetNext {
                token: 0,
                track_id: 4,
                source: multipart_source("d"),
            })
            .unwrap();
        let (rid_d, uri_d) = read_set_next_commands(&mut conn, Duration::from_secs(2)).await;
        conn.send_load_accepted(rid_d, Some(4)).await;
        handle.cmds.send(PlayerCmd::ClearNext).unwrap();
        conn.expect_command(Duration::from_secs(2), |value| {
            value["command"] == json!(["playlist-clear"])
        })
        .await;
        assert_eq!(
            manifest_status(&uri_d).await,
            reqwest::StatusCode::OK,
            "D queda lingering tras ClearNext"
        );
        assert_eq!(manifest_status(&uri_c).await, reqwest::StatusCode::OK);

        handle.cmds.send(PlayerCmd::Stop).unwrap();
        conn.expect_command(Duration::from_secs(2), |value| {
            value["command"] == json!(["stop"])
        })
        .await;
        wait_manifest_gone(&cache_path, &uri_d).await;
        assert_eq!(
            manifest_status(&uri_d).await,
            reqwest::StatusCode::NOT_FOUND,
            "Stop purga los lingering"
        );
        assert_eq!(
            manifest_status(&uri_c).await,
            reqwest::StatusCode::NOT_FOUND
        );

        let outcome = handle.shutdown_blocking(Duration::from_secs(3));
        assert_eq!(outcome, Ok(()));
        assert!(manifest_files_under(&cache_path).is_empty());
    }

    #[cfg(any(windows, unix))]
    #[tokio::test]
    async fn set_next_after_mpv_advanced_lingers_replaced_entry_and_promotes_it() {
        let cache = tempfile::tempdir().unwrap();
        let cache_path = cache.path().to_path_buf();
        let fake = FakePipe::new("setnext-linger");
        let (handle, mut events) = spawn_player_with_options(
            fake_child_exe(),
            fake.pipe.clone(),
            Duration::from_secs(2),
            cache_path.clone(),
            egui::Context::default(),
        );

        // Play A multiparte (entry 1) y SetNext B multiparte (entry 2).
        handle
            .cmds
            .send(PlayerCmd::Play {
                token: 0,
                track_id: 1,
                source: multipart_source("a"),
            })
            .unwrap();
        let mut conn = fake.accept().await;
        let (rid_a, uri_a) = read_play_commands(&mut conn, Duration::from_secs(2)).await;
        conn.send_load_accepted(rid_a, Some(1)).await;
        conn.send_start_file(1).await;
        conn.send_event("file-loaded").await;
        wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(event, PlayerEvent::Started { token: 0 })
        })
        .await;
        handle
            .cmds
            .send(PlayerCmd::SetNext {
                token: 0,
                track_id: 2,
                source: multipart_source("b"),
            })
            .unwrap();
        let (rid_b, uri_b) = read_set_next_commands(&mut conn, Duration::from_secs(2)).await;
        conn.send_load_accepted(rid_b, Some(2)).await;

        // mpv ya avanzó a B, pero el worker procesa SetNext C antes que el EOF
        // de A: B pasa a lingering (sigue servida) y C queda como siguiente.
        handle
            .cmds
            .send(PlayerCmd::SetNext {
                token: 0,
                track_id: 3,
                source: multipart_source("c"),
            })
            .unwrap();
        let (rid_c, uri_c) = read_set_next_commands(&mut conn, Duration::from_secs(2)).await;
        conn.send_load_accepted(rid_c, Some(4)).await;
        assert!(manifest_file_named(&cache_path, &uri_b).is_some());
        assert_eq!(
            manifest_status(&uri_b).await,
            reqwest::StatusCode::OK,
            "B reemplazada queda lingering (mpv pudo haberla hecho actual)"
        );
        assert_eq!(manifest_status(&uri_c).await, reqwest::StatusCode::OK);
        assert_eq!(manifest_status(&uri_a).await, reqwest::StatusCode::OK);

        // Eventos encolados de mpv: EOF de A (entry 1) → TrackEnded; A se
        // retira, B sigue servida y C sigue esperando en `next` (no se promueve
        // a ciegas porque hay lingering).
        conn.send_end_file_for("eof", Some(1), None).await;
        let got = wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(event, PlayerEvent::TrackEnded | PlayerEvent::Error(_))
        })
        .await;
        assert_eq!(got, PlayerEvent::TrackEnded);
        assert_eq!(
            manifest_status(&uri_a).await,
            reqwest::StatusCode::NOT_FOUND
        );
        assert_eq!(manifest_status(&uri_b).await, reqwest::StatusCode::OK);
        assert_eq!(manifest_status(&uri_c).await, reqwest::StatusCode::OK);

        // `start-file` de B (entry 2) la promueve a actual; C queda como siguiente.
        conn.send_start_file(2).await;
        conn.send_event("file-loaded").await;
        let got = wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(
                event,
                PlayerEvent::Started { token: 0 } | PlayerEvent::Error(_) | PlayerEvent::TrackEnded
            )
        })
        .await;
        assert_eq!(got, PlayerEvent::Started { token: 0 });
        assert_eq!(manifest_status(&uri_b).await, reqwest::StatusCode::OK);

        // EOF de B (entry 2) → TrackEnded; recién ahora se retira B y C pasa a
        // ser la actual (sigue servida).
        conn.send_end_file_for("eof", Some(2), None).await;
        let got = wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(event, PlayerEvent::TrackEnded | PlayerEvent::Error(_))
        })
        .await;
        assert_eq!(got, PlayerEvent::TrackEnded);
        assert_eq!(
            manifest_status(&uri_b).await,
            reqwest::StatusCode::NOT_FOUND
        );
        assert!(manifest_file_named(&cache_path, &uri_b).is_none());
        assert_eq!(
            manifest_status(&uri_c).await,
            reqwest::StatusCode::OK,
            "C queda como actual al terminar B"
        );

        // `start-file` de C (entry 4) + file-loaded → Started; su EOF la retira.
        conn.send_start_file(4).await;
        conn.send_event("file-loaded").await;
        let got = wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(
                event,
                PlayerEvent::Started { token: 0 } | PlayerEvent::Error(_) | PlayerEvent::TrackEnded
            )
        })
        .await;
        assert_eq!(got, PlayerEvent::Started { token: 0 });
        conn.send_end_file_for("eof", Some(4), None).await;
        let got = wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(event, PlayerEvent::TrackEnded | PlayerEvent::Error(_))
        })
        .await;
        assert_eq!(got, PlayerEvent::TrackEnded);
        assert_eq!(
            manifest_status(&uri_c).await,
            reqwest::StatusCode::NOT_FOUND
        );
        assert!(manifest_files_under(&cache_path).is_empty());

        let outcome = handle.shutdown_blocking(Duration::from_secs(3));
        assert_eq!(outcome, Ok(()));
    }

    #[cfg(any(windows, unix))]
    #[tokio::test]
    async fn play_attempt_replies_are_matched_to_their_own_attempt() {
        let cache = tempfile::tempdir().unwrap();
        let cache_path = cache.path().to_path_buf();
        let fake = FakePipe::new("play-attempts");
        let (handle, mut events) = spawn_player_with_options(
            fake_child_exe(),
            fake.pipe.clone(),
            Duration::from_secs(2),
            cache_path.clone(),
            egui::Context::default(),
        );

        // Play A (multiparte) sin reply todavía.
        handle
            .cmds
            .send(PlayerCmd::Play {
                token: 0,
                track_id: 1,
                source: multipart_source("a"),
            })
            .unwrap();
        let mut conn = fake.accept().await;
        let (rid_a, uri_a) = read_play_commands(&mut conn, Duration::from_secs(2)).await;

        // Play B antes del reply de A: cada intento tiene su propio request_id.
        handle
            .cmds
            .send(PlayerCmd::Play {
                token: 0,
                track_id: 2,
                source: multipart_source("b"),
            })
            .unwrap();
        let (rid_b, uri_b) = read_play_commands(&mut conn, Duration::from_secs(2)).await;
        assert_ne!(rid_a, rid_b);
        assert_eq!(
            manifest_status(&uri_a).await,
            reqwest::StatusCode::NOT_FOUND
        );
        assert_eq!(manifest_status(&uri_b).await, reqwest::StatusCode::OK);

        // Reply TARDÍO de A (aceptado con entry 1) y su EOF: no deben tocar a B.
        conn.send_load_accepted(rid_a, Some(1)).await;
        conn.send_end_file_for("eof", Some(1), None).await;
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(
            events.try_recv().is_err(),
            "el reply/EOF viejos de A no deben emitir eventos sobre B"
        );
        assert_eq!(
            manifest_status(&uri_b).await,
            reqwest::StatusCode::OK,
            "el EOF viejo de A no debe retirar el manifiesto de B"
        );

        // Recién el reply de B (entry 2) acepta la carga actual.
        conn.send_load_accepted(rid_b, Some(2)).await;
        conn.send_start_file(2).await;
        conn.send_event("file-loaded").await;
        let got = wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(
                event,
                PlayerEvent::Started { token: 0 } | PlayerEvent::Error(_) | PlayerEvent::TrackEnded
            )
        })
        .await;
        assert_eq!(got, PlayerEvent::Started { token: 0 });
        assert_eq!(manifest_status(&uri_b).await, reqwest::StatusCode::OK);

        // Otro EOF tardío de A (entry 1) se ignora; el de B (entry 2) termina.
        conn.send_end_file_for("eof", Some(1), None).await;
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert!(events.try_recv().is_err());
        assert_eq!(manifest_status(&uri_b).await, reqwest::StatusCode::OK);
        conn.send_end_file_for("eof", Some(2), None).await;
        let got = wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(event, PlayerEvent::TrackEnded | PlayerEvent::Error(_))
        })
        .await;
        assert_eq!(got, PlayerEvent::TrackEnded);
        assert_eq!(
            manifest_status(&uri_b).await,
            reqwest::StatusCode::NOT_FOUND
        );

        // Segunda parte: un rechazo TARDÍO de C no debe afectar a D.
        handle
            .cmds
            .send(PlayerCmd::Play {
                token: 0,
                track_id: 3,
                source: multipart_source("c"),
            })
            .unwrap();
        let (rid_c, _uri_c) = read_play_commands(&mut conn, Duration::from_secs(2)).await;
        handle
            .cmds
            .send(PlayerCmd::Play {
                token: 0,
                track_id: 4,
                source: multipart_source("d"),
            })
            .unwrap();
        let (rid_d, uri_d) = read_play_commands(&mut conn, Duration::from_secs(2)).await;
        conn.send_command_error(rid_c, "stale rejection").await;
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(
            events.try_recv().is_err(),
            "el rechazo tardío de C no debe emitir Error ni tocar D"
        );
        assert_eq!(manifest_status(&uri_d).await, reqwest::StatusCode::OK);

        conn.send_load_accepted(rid_d, Some(5)).await;
        conn.send_start_file(5).await;
        conn.send_event("file-loaded").await;
        let got = wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(
                event,
                PlayerEvent::Started { token: 0 } | PlayerEvent::Error(_) | PlayerEvent::TrackEnded
            )
        })
        .await;
        assert_eq!(got, PlayerEvent::Started { token: 0 });
        conn.send_end_file_for("eof", Some(5), None).await;
        let got = wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(event, PlayerEvent::TrackEnded | PlayerEvent::Error(_))
        })
        .await;
        assert_eq!(got, PlayerEvent::TrackEnded);

        let outcome = handle.shutdown_blocking(Duration::from_secs(3));
        assert_eq!(outcome, Ok(()));
        assert!(manifest_files_under(&cache_path).is_empty());
    }

    #[cfg(any(windows, unix))]
    #[tokio::test]
    async fn worker_ignores_delayed_file_loaded_of_superseded_entry() {
        let cache = tempfile::tempdir().unwrap();
        let fake = FakePipe::new("delayed-loaded");
        let (handle, mut events) = spawn_player_with_options(
            fake_child_exe(),
            fake.pipe.clone(),
            Duration::from_secs(2),
            cache.path().to_path_buf(),
            egui::Context::default(),
        );

        // Play A: su `start-file` (entry 1) llega, pero su `file-loaded` queda
        // encolado/demorado.
        handle
            .cmds
            .send(PlayerCmd::Play {
                token: 0,
                track_id: 1,
                source: PlaySource::Local(PathBuf::from(r"C:\music\a.wav")),
            })
            .unwrap();
        let mut conn = fake.accept().await;
        let (rid_a, uri_a) = read_play_commands(&mut conn, Duration::from_secs(2)).await;
        assert_eq!(uri_a, r"C:\music\a.wav");
        conn.send_load_accepted(rid_a, Some(1)).await;
        conn.send_start_file(1).await;

        // Play B reemplaza a A antes de que llegue el `file-loaded` de A.
        handle
            .cmds
            .send(PlayerCmd::Play {
                token: 0,
                track_id: 2,
                source: PlaySource::Local(PathBuf::from(r"C:\music\b.wav")),
            })
            .unwrap();
        let (rid_b, uri_b) = read_play_commands(&mut conn, Duration::from_secs(2)).await;
        assert_eq!(uri_b, r"C:\music\b.wav");

        // Llega el `file-loaded` viejo de A (sin id propio): el worker lo
        // asocia al `start-file` de A (entry 1, superado) y NO emite Started.
        conn.send_event("file-loaded").await;
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(
            events.try_recv().is_err(),
            "el file-loaded demorado de A no debe emitirse como Started de B"
        );

        // Reply de B (entry 2) + su `start-file` + `file-loaded` → Started de B.
        conn.send_load_accepted(rid_b, Some(2)).await;
        conn.send_start_file(2).await;
        conn.send_event("file-loaded").await;
        let got = wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(
                event,
                PlayerEvent::Started { token: 0 } | PlayerEvent::Error(_)
            )
        })
        .await;
        assert_eq!(got, PlayerEvent::Started { token: 0 });
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(events.try_recv().is_err(), "un solo Started para B");

        // El EOF de B (entry 2) se acepta normalmente.
        conn.send_end_file_for("eof", Some(2), None).await;
        let got = wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(event, PlayerEvent::TrackEnded | PlayerEvent::Error(_))
        })
        .await;
        assert_eq!(got, PlayerEvent::TrackEnded);

        let outcome = handle.shutdown_blocking(Duration::from_secs(3));
        assert_eq!(outcome, Ok(()));
    }

    #[cfg(any(windows, unix))]
    #[tokio::test]
    async fn worker_ignores_stale_start_file_arriving_after_play_replacement() {
        let cache = tempfile::tempdir().unwrap();
        let fake = FakePipe::new("stale-start");
        let (handle, mut events) = spawn_player_with_options(
            fake_child_exe(),
            fake.pipe.clone(),
            Duration::from_secs(2),
            cache.path().to_path_buf(),
            egui::Context::default(),
        );

        // Play A: reply con entry 1, pero su `start-file` todavía no llegó.
        handle
            .cmds
            .send(PlayerCmd::Play {
                token: 0,
                track_id: 1,
                source: PlaySource::Local(PathBuf::from(r"C:\music\a.wav")),
            })
            .unwrap();
        let mut conn = fake.accept().await;
        let (rid_a, _) = read_play_commands(&mut conn, Duration::from_secs(2)).await;
        conn.send_load_accepted(rid_a, Some(1)).await;

        // Play B reemplaza a A antes de que el worker lea el `start-file` de A.
        handle
            .cmds
            .send(PlayerCmd::Play {
                token: 0,
                track_id: 2,
                source: PlaySource::Local(PathBuf::from(r"C:\music\b.wav")),
            })
            .unwrap();
        let (rid_b, uri_b) = read_play_commands(&mut conn, Duration::from_secs(2)).await;
        assert_eq!(uri_b, r"C:\music\b.wav");

        // El `start-file` viejo de A llega tarde (entry 1 ya superada) y luego
        // su `file-loaded` sin id: ninguno debe emitir Started.
        conn.send_start_file(1).await;
        conn.send_event("file-loaded").await;
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert!(
            events.try_recv().is_err(),
            "eventos tardíos de A no deben emitirse como Started de B"
        );

        // B sigue arrancando normalmente.
        conn.send_load_accepted(rid_b, Some(2)).await;
        conn.send_start_file(2).await;
        conn.send_event("file-loaded").await;
        let got = wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(
                event,
                PlayerEvent::Started { token: 0 } | PlayerEvent::Error(_)
            )
        })
        .await;
        assert_eq!(got, PlayerEvent::Started { token: 0 });
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(events.try_recv().is_err(), "un solo Started para B");

        let outcome = handle.shutdown_blocking(Duration::from_secs(3));
        assert_eq!(outcome, Ok(()));
    }

    #[cfg(any(windows, unix))]
    #[tokio::test]
    async fn worker_keeps_stale_start_hint_across_another_play_replacement() {
        let cache = tempfile::tempdir().unwrap();
        let fake = FakePipe::new("stale-start-c");
        let (handle, mut events) = spawn_player_with_options(
            fake_child_exe(),
            fake.pipe.clone(),
            Duration::from_secs(2),
            cache.path().to_path_buf(),
            egui::Context::default(),
        );

        // Play A (entry 1) then Play B replaces it.
        handle
            .cmds
            .send(PlayerCmd::Play {
                token: 0,
                track_id: 1,
                source: PlaySource::Local(PathBuf::from(r"C:\music\a.wav")),
            })
            .unwrap();
        // IPC barrier: a `pause` property reply (PROP_PAUSE = 3) is emitted as
        // `Paused(true)` only after the worker has processed every earlier pipe
        // line (FIFO), so tests can order pipe lines vs commands without sleeps.
        async fn pause_ipc_barrier(
            conn: &mut FakeConn,
            events: &mut UnboundedReceiver<PlayerEvent>,
        ) {
            conn.send_property(3, serde_json::json!(true)).await;
            let got = wait_event(events, Duration::from_secs(2), |event| {
                matches!(event, PlayerEvent::Paused(_))
            })
            .await;
            assert_eq!(got, PlayerEvent::Paused(true));
        }

        let mut conn = fake.accept().await;
        let (rid_a, _) = read_play_commands(&mut conn, Duration::from_secs(2)).await;
        conn.send_load_accepted(rid_a, Some(1)).await;
        // Barrier: entry 1 is adopted as current before Play B replaces it.
        pause_ipc_barrier(&mut conn, &mut events).await;
        handle
            .cmds
            .send(PlayerCmd::Play {
                token: 0,
                track_id: 2,
                source: PlaySource::Local(PathBuf::from(r"C:\music\b.wav")),
            })
            .unwrap();
        let (_rid_b, uri_b) = read_play_commands(&mut conn, Duration::from_secs(2)).await;
        assert_eq!(uri_b, r"C:\music\b.wav");

        // A's stale `start-file` arrives late (entry 1 is superseded).
        conn.send_start_file(1).await;
        // Barrier: the stale `start-file` is processed BEFORE Play C is sent.
        pause_ipc_barrier(&mut conn, &mut events).await;
        // Before A's stale `file-loaded` reaches the worker, Play C replaces B.
        handle
            .cmds
            .send(PlayerCmd::Play {
                token: 0,
                track_id: 3,
                source: PlaySource::Local(PathBuf::from(r"C:\music\c.wav")),
            })
            .unwrap();
        let (_rid_c, uri_c) = read_play_commands(&mut conn, Duration::from_secs(2)).await;
        assert_eq!(uri_c, r"C:\music\c.wav");

        // The stale `file-loaded` (no id, no start-file of its own) belongs to
        // A and must not be emitted as Started for C. The next event must be the
        // FIFO barrier itself, proving the stale `file-loaded` produced nothing.
        conn.send_event("file-loaded").await;
        conn.send_property(3, serde_json::json!(true)).await;
        let next = tokio::time::timeout(Duration::from_secs(2), events.recv())
            .await
            .expect("timeout esperando barrera tras file-loaded viejo")
            .expect("canal de eventos cerrado");
        assert_eq!(
            next,
            PlayerEvent::Paused(true),
            "el file-loaded viejo de A no debe emitirse como Started de C"
        );

        // C's real reply + start-file + file-loaded still emit one Started.
        conn.send_load_accepted(_rid_c, Some(3)).await;
        conn.send_start_file(3).await;
        conn.send_event("file-loaded").await;
        let got = wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(
                event,
                PlayerEvent::Started { token: 0 } | PlayerEvent::Error(_)
            )
        })
        .await;
        assert_eq!(got, PlayerEvent::Started { token: 0 });
        // FIFO barrier: no second Started was queued before it.
        conn.send_property(3, serde_json::json!(true)).await;
        let next = tokio::time::timeout(Duration::from_secs(2), events.recv())
            .await
            .expect("timeout esperando barrera tras Started de C")
            .expect("canal de eventos cerrado");
        assert_eq!(next, PlayerEvent::Paused(true), "un solo Started para C");

        let outcome = handle.shutdown_blocking(Duration::from_secs(3));
        assert_eq!(outcome, Ok(()));
    }

    #[cfg(any(windows, unix))]
    #[tokio::test]
    async fn worker_follows_redirect_of_current_entry_and_ignores_stale_redirect() {
        let cache = tempfile::tempdir().unwrap();
        let fake = FakePipe::new("redirect");
        let (handle, mut events) = spawn_player_with_options(
            fake_child_exe(),
            fake.pipe.clone(),
            Duration::from_secs(2),
            cache.path().to_path_buf(),
            egui::Context::default(),
        );

        // Play de un .m3u local: entry 1; mpv la reemplaza por la entry 2.
        handle
            .cmds
            .send(PlayerCmd::Play {
                token: 0,
                track_id: 1,
                source: PlaySource::Local(PathBuf::from(r"C:\music\lista.m3u")),
            })
            .unwrap();
        let mut conn = fake.accept().await;
        let (rid_a, _uri_a) = read_play_commands(&mut conn, Duration::from_secs(2)).await;
        conn.send_load_accepted(rid_a, Some(1)).await;

        // Redirect de una entrada ajena: se ignora.
        conn.send_redirect(99, 100).await;
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(events.try_recv().is_err());

        // Redirect real de la entry 1 → entry 2: no emite TrackEnded ni Started,
        // pero actualiza la identidad actual a la entry 2.
        conn.send_redirect(1, 2).await;
        conn.send_start_file(2).await;
        conn.send_event("file-loaded").await;
        let got = wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(
                event,
                PlayerEvent::Started { token: 0 } | PlayerEvent::Error(_) | PlayerEvent::TrackEnded
            )
        })
        .await;
        assert_eq!(
            got,
            PlayerEvent::Started { token: 0 },
            "un redirect no emite TrackEnded"
        );

        // El EOF de la entry reemplazada (1) se ignora; el de la entry 2 cierra.
        conn.send_end_file_for("eof", Some(1), None).await;
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert!(
            events.try_recv().is_err(),
            "el EOF de la entry original reemplazada por el redirect se ignora"
        );
        conn.send_end_file_for("eof", Some(2), None).await;
        let got = wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(event, PlayerEvent::TrackEnded | PlayerEvent::Error(_))
        })
        .await;
        assert_eq!(got, PlayerEvent::TrackEnded);

        let outcome = handle.shutdown_blocking(Duration::from_secs(3));
        assert_eq!(outcome, Ok(()));
    }

    #[cfg(any(windows, unix))]
    #[tokio::test]
    async fn write_deadline_governs_success_and_expired_batch_never_succeeds() {
        let fake = FakePipe::new("write-deadline");
        let pipe = fake.pipe.clone();
        let (client, _conn) = tokio::join!(
            mpv::connect_pipe(&pipe, Duration::from_secs(1)),
            fake.accept()
        );
        let client = client.expect("conectar pipe de prueba");
        let (_read_half, mut writer) = tokio::io::split(client);
        let control = ShutdownControl::default();
        let line = "{\"command\":[\"get_property\",\"time-pos\"],\"request_id\":1}\n".to_owned();

        // Un lote con deadline ya vencido no puede devolver Ok aunque el pipe
        // tenga espacio para escribir de inmediato.
        let expired = tokio::time::Instant::now() - Duration::from_millis(1);
        let result =
            write_all_lines_until(&mut writer, std::slice::from_ref(&line), &control, expired)
                .await;
        assert!(
            matches!(result, Err(WriteFailure::TimedOut)),
            "un lote vencido debe devolver TimedOut, llegó {result:?}"
        );

        // Un lote que completa antes del deadline sí devuelve Ok.
        let ok_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let result = write_all_lines_until(&mut writer, &[line], &control, ok_deadline).await;
        assert!(
            result.is_ok(),
            "un lote dentro del deadline debe escribir: {result:?}"
        );
    }

    #[cfg(any(windows, unix))]
    #[tokio::test]
    async fn play_canceled_by_shutdown_is_not_retried() {
        let cache = tempfile::tempdir().unwrap();
        let fake = FakePipe::new("cancel-play");
        let pipe_name = fake.pipe.clone();
        let (event_tx, mut events) = unbounded_channel();
        let control = Arc::new(ShutdownControl::default());
        let mut worker = Worker::new(
            fake_child_exe(),
            pipe_name,
            Duration::from_millis(200),
            cache.path().to_path_buf(),
            event_tx,
            egui::Context::default(),
            Arc::clone(&control),
        );

        // Apagado ya pedido: el Play lanza mpv, su escritura se cancela en el
        // acto y el intento NO debe reintentarse con otro lanzamiento.
        control.request();
        assert!(
            worker
                .handle_cmd(PlayerCmd::Play {
                    token: 0,
                    track_id: 1,
                    source: PlaySource::Local(PathBuf::from(r"C:\music\a.wav")),
                })
                .await
        );
        assert_eq!(
            worker.launch_attempts, 1,
            "un Play cancelado por apagado no debe relanzar mpv"
        );
        assert!(worker.session.is_none());
        assert!(
            events.try_recv().is_err(),
            "la cancelación por apagado no emite eventos"
        );
        assert_eq!(worker.cleanup().await, Ok(()));
    }

    #[cfg(any(windows, unix))]
    #[tokio::test]
    async fn failed_startup_child_exit_is_retained_until_confirmed() {
        let cache = tempfile::tempdir().unwrap();
        let fake = FakePipe::new("startup-child");
        let pipe_name = fake.pipe.clone();
        drop(fake); // sin servidor: `connect_pipe` agota el timeout de 150 ms
        let (event_tx, _events) = unbounded_channel();
        let mut worker = Worker::new(
            fake_child_exe(),
            pipe_name,
            Duration::from_millis(150),
            cache.path().to_path_buf(),
            event_tx,
            egui::Context::default(),
            Arc::new(ShutdownControl::default()),
        );

        // 1) Fallo de conexión en `launch_session`: el hijo lanzado se termina
        // con el helper acotado; si la confirmación falla, se retiene.
        worker.fail_next_termination.store(true, Ordering::SeqCst);
        let error = worker
            .ensure_session()
            .await
            .expect_err("sin pipe el lanzamiento debe fallar");
        assert!(
            error.contains("no se pudo conectar"),
            "mensaje inesperado: {error}"
        );
        assert_eq!(
            worker.unconfirmed_children.len(),
            1,
            "el hijo del lanzamiento fallido debe retenerse"
        );
        assert!(
            worker.unconfirmed_children[0]
                .error
                .contains("fallo simulado")
        );
        // El apagado verificado confirma la salida y limpia el error retenido.
        assert_eq!(worker.cleanup().await, Ok(()));
        assert!(worker.unconfirmed_children.is_empty());

        // 2) `dispose_failed_child` (ruta de fallo de volumen inicial): retiene
        // el hijo si no se confirma y lo confirma/limpia en el chequeo siguiente.
        worker.fail_next_termination.store(true, Ordering::SeqCst);
        let child = spawn_sleeper_child();
        let first = worker.dispose_failed_child(child).await;
        assert!(
            first
                .expect_err("debe informar el fallo")
                .contains("fallo simulado")
        );
        assert_eq!(worker.unconfirmed_children.len(), 1);
        assert_eq!(worker.cleanup().await, Ok(()));
        assert!(worker.unconfirmed_children.is_empty());
    }

    #[cfg(any(windows, unix))]
    #[tokio::test]
    async fn worker_bounds_pipe_writes_on_shutdown() {
        let cache = tempfile::tempdir().unwrap();
        let fake = FakePipe::new_with_in_buffer("blocked-shutdown", 1024);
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
                token: 0,
                track_id: 1,
                source: PlaySource::Local(PathBuf::from(r"C:\music\a.wav")),
            })
            .unwrap();
        // Se acepta la conexión pero no se lee nunca: el buffer del pipe se
        // llena y la escritura siguiente del worker queda bloqueada.
        let _conn = fake.accept().await;
        // Sin leer el pipe, mandar tandas de comandos hasta que el hook de test
        // confirme que una escritura quedó efectivamente pendiente (buffer lleno).
        let fill_started = Instant::now();
        while handle.shutdown_control.pending_writes() == 0 {
            for _ in 0..256 {
                let _ = handle.cmds.send(PlayerCmd::SetVolume(50));
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
            assert!(
                fill_started.elapsed() < Duration::from_secs(3),
                "ninguna escritura del worker quedó pendiente con el pipe sin leer"
            );
        }

        let started = Instant::now();
        let outcome = handle.shutdown_blocking(Duration::from_secs(2));
        let elapsed = started.elapsed();
        assert_eq!(
            outcome,
            Ok(()),
            "el apagado debe cancelar la escritura bloqueada y confirmar la limpieza"
        );
        assert!(
            elapsed < Duration::from_secs(1),
            "el apagado debe ser acotado pese al pipe bloqueado, tardó {elapsed:?}"
        );
        assert!(
            events.try_recv().is_err(),
            "el apagado cancelado no debe emitir Error de sesión"
        );
    }

    #[cfg(any(windows, unix))]
    #[tokio::test]
    async fn worker_times_out_blocked_pipe_write_and_reports_error() {
        let cache = tempfile::tempdir().unwrap();
        let fake = FakePipe::new_with_in_buffer("blocked-timeout", 1024);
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
                token: 0,
                track_id: 1,
                source: PlaySource::Local(PathBuf::from(r"C:\music\a.wav")),
            })
            .unwrap();
        let _conn = fake.accept().await;
        // Esperar (con hook) a que una escritura quede realmente pendiente.
        let fill_started = Instant::now();
        while handle.shutdown_control.pending_writes() == 0 {
            for _ in 0..256 {
                let _ = handle.cmds.send(PlayerCmd::SetVolume(50));
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
            assert!(
                fill_started.elapsed() < Duration::from_secs(3),
                "ninguna escritura del worker quedó pendiente con el pipe sin leer"
            );
        }

        let started = Instant::now();
        let got = wait_event(&mut events, Duration::from_secs(4), |event| {
            matches!(event, PlayerEvent::Error(_) | PlayerEvent::Unavailable(_))
        })
        .await;
        assert_eq!(
            got,
            PlayerEvent::Error("mpv closed unexpectedly".to_owned())
        );
        let elapsed = started.elapsed();
        assert!(
            elapsed >= Duration::from_millis(1500),
            "debe agotar el deadline de escritura antes de rendirse: {elapsed:?}"
        );
        assert!(elapsed < Duration::from_secs(4));

        let outcome = handle.shutdown_blocking(Duration::from_secs(3));
        assert_eq!(outcome, Ok(()));
    }

    #[cfg(any(windows, unix))]
    #[tokio::test]
    async fn unconfirmed_child_exit_is_carried_into_checked_shutdown() {
        let cache = tempfile::tempdir().unwrap();
        let fake = FakePipe::new("child-exit");
        let pipe_name = fake.pipe.clone();
        let (event_tx, mut events) = unbounded_channel();
        let mut worker = Worker::new(
            fake_child_exe(),
            pipe_name,
            Duration::from_millis(200),
            cache.path().to_path_buf(),
            event_tx,
            egui::Context::default(),
            Arc::new(ShutdownControl::default()),
        );
        let (_ipc_tx, ipc_rx) = unbounded_channel();

        // 1) Cierre inesperado cuyo hijo no se puede confirmar: se retiene el
        // hijo y el error; el apagado verificado lo reintenta y confirma.
        worker.session = Some(Session {
            child: spawn_sleeper_child(),
            writer: disconnected_writer("child-exit-dead").await,
            ipc_rx,
        });
        worker.active = true;
        worker.fail_next_termination.store(true, Ordering::SeqCst);
        worker.close_unexpectedly().await;
        assert!(worker.session.is_none());
        assert_eq!(
            worker.unconfirmed_children.len(),
            1,
            "el hijo sin confirmar debe retenerse"
        );
        assert!(
            worker.unconfirmed_children[0]
                .error
                .contains("fallo simulado")
        );
        let got = wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(event, PlayerEvent::Error(_))
        })
        .await;
        assert_eq!(
            got,
            PlayerEvent::Error("mpv closed unexpectedly".to_owned())
        );
        assert_eq!(worker.cleanup().await, Ok(()));
        assert!(worker.unconfirmed_children.is_empty());

        // 2) Si la confirmación vuelve a fallar durante el apagado, el
        // resultado es Err y el hijo queda retenido; un chequeo posterior que
        // confirma la salida limpia el error retenido.
        let (_ipc_tx2, ipc_rx2) = unbounded_channel();
        worker.session = Some(Session {
            child: spawn_sleeper_child(),
            writer: disconnected_writer("child-exit-dead2").await,
            ipc_rx: ipc_rx2,
        });
        worker.fail_next_termination.store(true, Ordering::SeqCst);
        let first = worker.cleanup().await;
        let message = first.expect_err("una salida sin confirmar no puede dar Ok");
        assert!(message.contains("fallo simulado"), "{message}");
        assert_eq!(worker.unconfirmed_children.len(), 1);
        assert_eq!(worker.cleanup().await, Ok(()));
        assert!(worker.unconfirmed_children.is_empty());
    }

    #[cfg(any(windows, unix))]
    #[tokio::test]
    async fn worker_echoes_originating_play_and_setnext_tokens_on_started() {
        let cache = tempfile::tempdir().unwrap();
        let fake = FakePipe::new("tokens");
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
                token: 41,
                track_id: 1,
                source: PlaySource::Local(PathBuf::from(r"C:\music\a.wav")),
            })
            .unwrap();
        let mut conn = fake.accept().await;
        let (rid_a, uri_a) = read_play_commands(&mut conn, Duration::from_secs(2)).await;
        assert_eq!(uri_a, r"C:\music\a.wav");
        conn.send_load_accepted(rid_a, Some(1)).await;
        conn.send_start_file(1).await;
        conn.send_event("file-loaded").await;
        let got = wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(event, PlayerEvent::Started { .. } | PlayerEvent::Error(_))
        })
        .await;
        assert_eq!(
            got,
            PlayerEvent::Started { token: 41 },
            "Started must echo the token of the Play that originated it"
        );

        // Queue the next entry with a different token.
        handle
            .cmds
            .send(PlayerCmd::SetNext {
                token: 42,
                track_id: 2,
                source: PlaySource::Local(PathBuf::from(r"C:\music\b.wav")),
            })
            .unwrap();
        let (rid_b, uri_b) = read_set_next_commands(&mut conn, Duration::from_secs(2)).await;
        assert_eq!(uri_b, r"C:\music\b.wav");
        conn.send_load_accepted(rid_b, Some(2)).await;

        // Gapless advance: A ends, B is promoted and its Started carries B's
        // SetNext token (42), never A's Play token (41).
        conn.send_end_file_for("eof", Some(1), None).await;
        let got = wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(event, PlayerEvent::TrackEnded | PlayerEvent::Error(_))
        })
        .await;
        assert_eq!(got, PlayerEvent::TrackEnded);
        conn.send_start_file(2).await;
        conn.send_event("file-loaded").await;
        let got = wait_event(&mut events, Duration::from_secs(2), |event| {
            matches!(event, PlayerEvent::Started { .. } | PlayerEvent::Error(_))
        })
        .await;
        assert_eq!(
            got,
            PlayerEvent::Started { token: 42 },
            "Started for the promoted SetNext entry must echo its own token"
        );

        let outcome = handle.shutdown_blocking(Duration::from_secs(3));
        assert_eq!(outcome, Ok(()));
    }
}
