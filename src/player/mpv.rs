//! Integración con el proceso `mpv`: búsqueda del ejecutable, transporte IPC
//! (named pipe en Windows; socket Unix en Linux/macOS), argumentos de
//! lanzamiento y codificación/decodificación de mensajes JSON por línea.

#[cfg(unix)]
use std::ffi::CString;
use std::ffi::OsStr;
#[cfg(unix)]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::player::PlayerEvent;

/// Cliente IPC de mpv: `NamedPipeClient` de tokio en Windows y `UnixStream`
/// en Linux/macOS (ambos implementan `AsyncRead + AsyncWrite + Unpin`).
#[cfg(windows)]
pub(crate) type PipeClient = tokio::net::windows::named_pipe::NamedPipeClient;

#[cfg(unix)]
pub(crate) type PipeClient = tokio::net::UnixStream;

/// Fallback compilable para plataformas exóticas distintas de Windows/Unix.
#[cfg(not(any(windows, unix)))]
pub(crate) type PipeClient = tokio::io::DuplexStream;

/// Nombre del ejecutable de mpv en la plataforma actual (`mpv.exe` en Windows,
/// `mpv` en Unix). Se usa en la búsqueda y en los mensajes de error.
pub(crate) fn mpv_binary_name() -> &'static str {
    #[cfg(windows)]
    {
        "mpv.exe"
    }
    #[cfg(not(windows))]
    {
        "mpv"
    }
}

/// Property ids usados como `request_id` en las consultas `get_property`.
pub(crate) const PROP_TIME_POS: u64 = 1;
pub(crate) const PROP_DURATION: u64 = 2;
pub(crate) const PROP_PAUSE: u64 = 3;
pub(crate) const PROP_AUDIO_PARAMS: u64 = 4;
pub(crate) const PROP_AUDIO_CODEC: u64 = 5;
pub(crate) const PROP_VOLUME: u64 = 6;
/// Primer `request_id` de los comandos `loadfile` (cada intento de `Play` y de
/// `SetNext` recibe uno incremental propio; no colisiona con las propiedades
/// 1..6 ni con los ids viejos 7/8, que se ignoran).
pub(crate) const CMD_LOAD_BASE: u64 = 9;

/// Mensaje IPC ya interpretado. Además del [`PlayerEvent`] público conserva
/// los datos que el worker necesita para correlacionar la cola de mpv:
/// `playlist_entry_id` de eventos y replies de `loadfile`, la identidad de
/// `start-file`, los redirects de playlists y el `request_id` de cada intento.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum IpcMessage {
    /// Evento de mpv mapeado a [`PlayerEvent`], con `playlist_entry_id` si vino.
    Event {
        event: PlayerEvent,
        playlist_entry_id: Option<u64>,
    },
    /// `start-file`: mpv identifica con `playlist_entry_id` la entrada que está
    /// por cargar; el siguiente `file-loaded` (que en mpv 0.41/0.42 no trae id)
    /// pertenece a esa entrada.
    StartFile { playlist_entry_id: Option<u64> },
    /// `end-file` con `reason == "redirect"` (mpv expandió una playlist, p. ej.
    /// un `.m3u`): la entrada original (`playlist_entry_id`) fue reemplazada por
    /// la primera entrada insertada (`playlist_insert_id`).
    Redirect {
        playlist_entry_id: Option<u64>,
        playlist_insert_id: Option<u64>,
    },
    /// `loadfile` aceptado (`error == "success"`): `data.playlist_entry_id`
    /// identifica la entrada creada en la playlist de mpv.
    LoadAccepted {
        request_id: u64,
        playlist_entry_id: Option<u64>,
    },
    /// `loadfile` rechazado (`error != "success"`).
    LoadRejected { request_id: u64, error: String },
}

fn is_load_request_id(request_id: u64) -> bool {
    request_id >= CMD_LOAD_BASE
}

/// Nombre/ruta por defecto del endpoint IPC de mpv. Incluye el PID de la app
/// para permitir varias instancias simultáneas.
///
/// - Windows: `\\.\pipe\tidal-desktop-mpv-{pid}` (contrato existente).
/// - Unix (Linux/macOS): socket Unix dentro de un directorio privado del
///   usuario (0700). Se prefiere `$XDG_RUNTIME_DIR/tidal-desktop/mpv-{pid}.sock`
///   si `XDG_RUNTIME_DIR` está definido y la ruta entra en el límite de
///   `sockaddr_un` (se usa un tope conservador de 100 bytes). Si no, se usa un
///   directorio privado por proceso bajo `std::env::temp_dir()` (modo 0700)
///   con el socket `mpv.sock` (o nombres más cortos si el `TMPDIR` de macOS es
///   largo).
///
/// Modelo de amenaza (v1):
/// - Windows: el aislamiento del named pipe NO depende del DACL por defecto
///   (que no está restringido a la cuenta creadora), ni del nombre basado en
///   PID, ni de cuán rápido el worker abra el pipe. Depende de los controles de
///   seguridad que aplique el binario de mpv seleccionado al crear el servidor
///   de named pipe (mpv 0.41+ usa un descriptor restringido y rechaza clientes
///   remotos). El worker sólo lanza el mpv elegido y se conecta como cliente
///   local; si se reemplaza `mpv.exe` por otro binario, esa garantía pasa a ser
///   responsabilidad de ese binario.
/// - Unix: el aislamiento depende de que el socket viva en un directorio
///   privado del usuario con permisos 0700 (`XDG_RUNTIME_DIR/tidal-desktop` o
///   un directorio temporal creado por nosotros con
///   `DirBuilderExt::mode(0o700)`), de modo que otros usuarios no puedan
///   conectarse al socket. Se mantiene el mismo requisito de binario mpv
///   >= 0.41 verificado por el packaging.
pub(crate) fn default_pipe_name() -> String {
    pipe_name_for(std::process::id())
}

#[cfg(windows)]
pub(crate) fn pipe_name_for(pid: u32) -> String {
    format!(r"\\.\pipe\tidal-desktop-mpv-{pid}")
}

#[cfg(unix)]
pub(crate) fn pipe_name_for(pid: u32) -> String {
    unix_endpoint_path(pid).to_string_lossy().into_owned()
}

#[cfg(not(any(windows, unix)))]
pub(crate) fn pipe_name_for(pid: u32) -> String {
    format!("tidal-desktop-mpv-{pid}")
}

#[cfg(unix)]
const UNIX_SOCKET_PATH_LIMIT: usize = 100;

#[cfg(unix)]
fn unix_path_len(path: &Path) -> usize {
    use std::os::unix::ffi::OsStrExt;
    path.as_os_str().as_bytes().len()
}

#[cfg(unix)]
fn unix_process_token() -> &'static str {
    static TOKEN: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    TOKEN.get_or_init(|| format!("{:08x}", rand::random::<u32>()))
}

#[cfg(unix)]
fn choose_unix_endpoint(
    pid: u32,
    xdg_runtime_dir: Option<&Path>,
    temp_dir: &Path,
    token: &str,
) -> PathBuf {
    if let Some(xdg) = xdg_runtime_dir {
        if !xdg.as_os_str().is_empty() {
            let candidate = xdg.join("tidal-desktop").join(format!("mpv-{pid}.sock"));
            if unix_path_len(&candidate) <= UNIX_SOCKET_PATH_LIMIT {
                return candidate;
            }
        }
    }
    let candidates = [
        temp_dir
            .join(format!("tidal-desktop-mpv-{pid}-{token}"))
            .join("mpv.sock"),
        temp_dir.join(format!("td-mpv-{pid}-{token}")).join("s"),
        PathBuf::from("/tmp")
            .join(format!("td-mpv-{pid}-{token}"))
            .join("s"),
    ];
    for candidate in &candidates {
        if unix_path_len(candidate) <= UNIX_SOCKET_PATH_LIMIT {
            return candidate.clone();
        }
    }
    candidates[2].clone()
}

#[cfg(unix)]
fn unix_endpoint_path(pid: u32) -> PathBuf {
    let xdg = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    choose_unix_endpoint(
        pid,
        xdg.as_deref(),
        &std::env::temp_dir(),
        unix_process_token(),
    )
}

/// Identidad del directorio privado preparado para el endpoint IPC Unix.
/// Las operaciones posteriores (cleanup/retiro del directorio) verifican esta
/// identidad abriendo el directorio con `O_NOFOLLOW` y operando por descriptor,
/// de modo que nunca actúan sobre otro socket si un componente de la ruta fue
/// reemplazado tras la preparación.
#[cfg(unix)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PreparedIpcDir {
    dev: u64,
    ino: u64,
}

#[cfg(not(unix))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PreparedIpcDir;

#[cfg(unix)]
fn cstring_from_bytes(bytes: &[u8]) -> Option<CString> {
    if bytes.is_empty() || bytes.contains(&0) {
        return None;
    }
    CString::new(bytes).ok()
}

#[cfg(unix)]
fn open_dir_nofollow(path: &Path) -> std::io::Result<OwnedFd> {
    let c_path = cstring_from_bytes(path.as_os_str().as_bytes())
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "ruta inválida"))?;
    let fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Abre un directorio permitiendo symlinks en componentes ancestros (por
/// ejemplo `/tmp` -> `/private/tmp` en macOS). La identidad del objetivo se
/// valida siempre por `fstatat(..., AT_SYMLINK_NOFOLLOW)` antes de operar.
#[cfg(unix)]
fn open_dir_following_ancestors(path: &Path) -> std::io::Result<OwnedFd> {
    let c_path = cstring_from_bytes(path.as_os_str().as_bytes())
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "ruta inválida"))?;
    let fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

#[cfg(unix)]
fn stat_is_dir_owned_by_us(stat: &libc::stat) -> bool {
    let expected_uid = unsafe { libc::geteuid() } as u32;
    (stat.st_uid as u32) == expected_uid
        && (stat.st_mode as u32 & libc::S_IFMT as u32) == libc::S_IFDIR as u32
}

#[cfg(unix)]
fn stat_is_socket(stat: &libc::stat) -> bool {
    (stat.st_mode as u32 & libc::S_IFMT as u32) == libc::S_IFSOCK as u32
}

#[cfg(unix)]
fn stat_prepared_dir(stat: &libc::stat) -> PreparedIpcDir {
    PreparedIpcDir {
        dev: stat.st_dev as u64,
        ino: stat.st_ino as u64,
    }
}

/// Abre el directorio padre real del endpoint sin seguir symlinks y verifica que
/// sea el mismo directorio (dev+ino) que se preparó y que pertenezca al usuario.
#[cfg(unix)]
fn open_prepared_parent(endpoint: &str, expected: &PreparedIpcDir) -> Option<(OwnedFd, CString)> {
    let path = Path::new(endpoint);
    let file_name = path.file_name()?;
    let name_bytes = file_name.as_bytes();
    if name_bytes == b"." || name_bytes == b".." || name_bytes.contains(&b'/') {
        return None;
    }
    let c_name = cstring_from_bytes(name_bytes)?;
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())?;
    let fd = open_dir_nofollow(parent).ok()?;
    let mut stat = unsafe { std::mem::zeroed::<libc::stat>() };
    if unsafe { libc::fstat(fd.as_raw_fd(), &mut stat) } != 0 {
        return None;
    }
    if !stat_is_dir_owned_by_us(&stat) || stat_prepared_dir(&stat) != *expected {
        return None;
    }
    Some((fd, c_name))
}

/// Prepara el endpoint IPC antes de lanzar mpv. En Windows es no-op.
/// En Unix crea (0700) el directorio privado si falta, asegura sus permisos y
/// elimina un socket viejo en el endpoint (sólo si es un socket; nunca borra un
/// archivo común ajeno). Devuelve la identidad del directorio preparado para
/// que cleanup y el retiro del directorio operen sólo sobre ese directorio.
#[cfg(windows)]
pub(crate) fn prepare_ipc_endpoint(_endpoint: &str) -> Result<PreparedIpcDir, String> {
    Ok(PreparedIpcDir)
}

#[cfg(unix)]
pub(crate) fn prepare_ipc_endpoint(endpoint: &str) -> Result<PreparedIpcDir, String> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};

    let path = Path::new(endpoint);
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| format!("endpoint IPC inválido para mpv (sin carpeta): '{endpoint}'"))?;
    let file_name = path
        .file_name()
        .and_then(|name| cstring_from_bytes(name.as_bytes()))
        .ok_or_else(|| format!("endpoint IPC inválido para mpv: '{endpoint}'"))?;
    let expected_uid = unsafe { libc::geteuid() };
    let parent_meta = match std::fs::symlink_metadata(parent) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let mut builder = std::fs::DirBuilder::new();
            builder.recursive(true).mode(0o700);
            builder.create(parent).map_err(|err| {
                format!(
                    "no se pudo crear la carpeta privada del endpoint IPC '{}': {err}",
                    parent.display()
                )
            })?;
            std::fs::symlink_metadata(parent).map_err(|err| {
                format!(
                    "no se pudo inspeccionar la carpeta del endpoint IPC '{}': {err}",
                    parent.display()
                )
            })?
        }
        Err(err) => {
            return Err(format!(
                "no se pudo inspeccionar la carpeta del endpoint IPC '{}': {err}",
                parent.display()
            ));
        }
    };
    if parent_meta.file_type().is_symlink() || !parent_meta.is_dir() {
        return Err(format!(
            "la carpeta del endpoint IPC '{}' debe ser un directorio real (se rechazan symlinks)",
            parent.display()
        ));
    }
    if parent_meta.uid() != expected_uid {
        return Err(format!(
            "la carpeta del endpoint IPC '{}' pertenece al uid {}, se esperaba {}",
            parent.display(),
            parent_meta.uid(),
            expected_uid
        ));
    }
    if (parent_meta.permissions().mode() & 0o777) != 0o700 {
        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700)).map_err(
            |err| {
                format!(
                    "no se pudo asegurar el modo 0700 en la carpeta IPC '{}': {err}",
                    parent.display()
                )
            },
        )?;
    }
    let dir_fd = open_dir_nofollow(parent).map_err(|err| {
        format!(
            "no se pudo abrir la carpeta del endpoint IPC '{}' sin seguir symlinks: {err}",
            parent.display()
        )
    })?;
    let mut dir_stat = unsafe { std::mem::zeroed::<libc::stat>() };
    if unsafe { libc::fstat(dir_fd.as_raw_fd(), &mut dir_stat) } != 0 {
        return Err(format!(
            "no se pudo inspeccionar la carpeta del endpoint IPC '{}': {}",
            parent.display(),
            std::io::Error::last_os_error()
        ));
    }
    if !stat_is_dir_owned_by_us(&dir_stat) {
        return Err(format!(
            "la carpeta del endpoint IPC '{}' debe ser un directorio propio",
            parent.display()
        ));
    }
    if (dir_stat.st_mode as u32 & 0o777) != 0o700 {
        if unsafe { libc::fchmod(dir_fd.as_raw_fd(), 0o700) } != 0 {
            return Err(format!(
                "no se pudo asegurar el modo 0700 en la carpeta IPC '{}': {}",
                parent.display(),
                std::io::Error::last_os_error()
            ));
        }
        if unsafe { libc::fstat(dir_fd.as_raw_fd(), &mut dir_stat) } != 0 {
            return Err(format!(
                "no se pudo revalidar la carpeta del endpoint IPC '{}': {}",
                parent.display(),
                std::io::Error::last_os_error()
            ));
        }
    }
    let mut entry = unsafe { std::mem::zeroed::<libc::stat>() };
    let rc = unsafe {
        libc::fstatat(
            dir_fd.as_raw_fd(),
            file_name.as_ptr(),
            &mut entry,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc == 0 {
        if !stat_is_socket(&entry) {
            return Err(format!(
                "el endpoint IPC '{}' existe pero no es un socket Unix",
                path.display()
            ));
        }
        if unsafe { libc::unlinkat(dir_fd.as_raw_fd(), file_name.as_ptr(), 0) } != 0 {
            return Err(format!(
                "no se pudo eliminar el socket IPC viejo '{}': {}",
                path.display(),
                std::io::Error::last_os_error()
            ));
        }
    } else {
        let err = std::io::Error::last_os_error();
        if err.kind() != std::io::ErrorKind::NotFound {
            return Err(format!(
                "no se pudo inspeccionar el endpoint IPC '{}': {err}",
                path.display()
            ));
        }
    }
    Ok(stat_prepared_dir(&dir_stat))
}

/// Limpia el socket IPC de la sesión actual (mejor esfuerzo). En Windows es
/// no-op. En Unix opera por descriptor sobre el directorio previamente
/// preparado (verificando su identidad dev+ino) y desenlaza el socket sólo si
/// sigue siendo un socket; no borra el directorio privado (eso lo hace
/// `remove_ipc_endpoint_dir` al apagar el worker) ni la carpeta XDG compartida.
#[cfg(windows)]
pub(crate) fn cleanup_ipc_endpoint(_endpoint: &str, _prepared: Option<&PreparedIpcDir>) {}

#[cfg(unix)]
pub(crate) fn cleanup_ipc_endpoint(endpoint: &str, prepared: Option<&PreparedIpcDir>) {
    let Some(expected) = prepared else {
        return;
    };
    let Some((dir_fd, c_name)) = open_prepared_parent(endpoint, expected) else {
        return;
    };
    let mut entry = unsafe { std::mem::zeroed::<libc::stat>() };
    if unsafe {
        libc::fstatat(
            dir_fd.as_raw_fd(),
            c_name.as_ptr(),
            &mut entry,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } == 0
        && stat_is_socket(&entry)
    {
        let _ = unsafe { libc::unlinkat(dir_fd.as_raw_fd(), c_name.as_ptr(), 0) };
    }
}

/// Retira el directorio privado por proceso al apagar el worker (Windows no-op).
/// Verifica por descriptor que sea el mismo directorio preparado (dev+ino) y
/// nunca elimina la carpeta compartida de XDG (`tidal-desktop`).
#[cfg(windows)]
pub(crate) fn remove_ipc_endpoint_dir(_endpoint: &str, _prepared: Option<&PreparedIpcDir>) {}

#[cfg(unix)]
pub(crate) fn remove_ipc_endpoint_dir(endpoint: &str, prepared: Option<&PreparedIpcDir>) {
    let Some(expected) = prepared else {
        return;
    };
    let path = Path::new(endpoint);
    let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    else {
        return;
    };
    let Some(dir_name) = parent.file_name() else {
        return;
    };
    let name_bytes = dir_name.as_bytes();
    let Some(c_dir_name) = cstring_from_bytes(name_bytes) else {
        return;
    };
    let Some(dir_name_str) = dir_name.to_str() else {
        return;
    };
    let per_process =
        dir_name_str.starts_with("tidal-desktop-mpv-") || dir_name_str.starts_with("td-mpv-");
    if !per_process {
        return;
    }
    let Some(grandparent) = parent
        .parent()
        .filter(|grand| !grand.as_os_str().is_empty())
    else {
        return;
    };
    let Ok(grand_fd) = open_dir_following_ancestors(grandparent) else {
        return;
    };
    let mut entry = unsafe { std::mem::zeroed::<libc::stat>() };
    if unsafe {
        libc::fstatat(
            grand_fd.as_raw_fd(),
            c_dir_name.as_ptr(),
            &mut entry,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
    {
        return;
    }
    if !stat_is_dir_owned_by_us(&entry) || stat_prepared_dir(&entry) != *expected {
        return;
    }
    let _ = unsafe {
        libc::unlinkat(
            grand_fd.as_raw_fd(),
            c_dir_name.as_ptr(),
            libc::AT_REMOVEDIR,
        )
    };
}

/// Verifica que el extremo servidor del socket Unix pertenezca al proceso hijo
/// mpv que acabamos de lanzar (PID y UID efectivo). Linux y macOS exponen el
/// PID vía `peer_cred` (SO_PEERCRED / LOCAL_PEEREPID).
///
/// Requiere que mpv se lance directo (o mediante un wrapper que haga `exec`):
/// si un wrapper lanza a mpv como proceso hijo separado, el PID del listener no
/// coincide con el hijo y la conexión se rechaza (el grupo de procesos del hijo
/// se mata al fallar para no dejar mpv huérfano).
#[cfg(unix)]
pub(crate) fn verify_socket_peer_is_pid(
    stream: &tokio::net::UnixStream,
    expected_pid: u32,
) -> Result<(), String> {
    let cred = stream.peer_cred().map_err(|err| {
        format!("no se pudieron leer las credenciales del socket IPC de mpv: {err}")
    })?;
    let expected_uid = unsafe { libc::geteuid() };
    if cred.uid() != expected_uid {
        return Err(format!(
            "el socket IPC de mpv pertenece al uid {}, se esperaba {}",
            cred.uid(),
            expected_uid
        ));
    }
    match cred.pid() {
        Some(pid) if u32::try_from(pid).ok() == Some(expected_pid) => Ok(()),
        Some(pid) => Err(format!(
            "el socket IPC de mpv pertenece al PID {pid}, se esperaba el hijo lanzado {expected_pid}"
        )),
        None => {
            Err("no se pudo verificar el PID del proceso mpv conectado al socket IPC".to_owned())
        }
    }
}

/// Solo en tests: los listeners falsos corren en el proceso de test (no en el
/// hijo `fake_child_exe`), así que se exime la verificación de PID a esos
/// endpoints sintéticos de `fake_mpv`. Los tests con mpv real sí la ejercitan.
#[cfg(all(unix, test))]
pub(crate) fn is_fake_test_endpoint(endpoint: &str) -> bool {
    endpoint.contains("/td-mpv-test-") || endpoint.contains("/td-mpv-t-")
}

#[cfg(not(any(windows, unix)))]
pub(crate) fn prepare_ipc_endpoint(_endpoint: &str) -> Result<PreparedIpcDir, String> {
    Err("el IPC de mpv sólo está soportado en Windows y Unix".to_owned())
}

#[cfg(not(any(windows, unix)))]
pub(crate) fn cleanup_ipc_endpoint(_endpoint: &str, _prepared: Option<&PreparedIpcDir>) {}

#[cfg(not(any(windows, unix)))]
pub(crate) fn remove_ipc_endpoint_dir(_endpoint: &str, _prepared: Option<&PreparedIpcDir>) {}

/// True si `path` es un archivo regular y, en Unix, tiene algún bit de
/// ejecución (los candidatos de `PATH` no ejecutables se ignoran).
pub(crate) fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o111 == 0 {
            return false;
        }
    }
    true
}

/// Busca el ejecutable de mpv.
///
/// Windows (orden fijado por contrato): `<exe_dir>\mpv\mpv.exe`,
/// `<exe_dir>\mpv.exe`, `%LOCALAPPDATA%\tidal-desktop\mpv\mpv.exe` y `PATH`.
///
/// Unix (Linux/macOS): `<exe_dir>/mpv/mpv`, `<exe_dir>/mpv`,
/// `<data_local_dir>/tidal-desktop/mpv/mpv` (p. ej. `~/.local/share` o
/// `~/Library/Application Support`), `PATH` (ignorando entradas vacías) y,
/// como fallback para apps macOS lanzadas con `PATH` mínimo,
/// `/opt/homebrew/bin/mpv`, `/usr/local/bin/mpv` y `/usr/bin/mpv`.
pub fn find_mpv() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok();
    let exe_dir = exe.as_deref().and_then(Path::parent);
    #[cfg(windows)]
    let managed_root = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
    #[cfg(unix)]
    let managed_root = dirs::data_local_dir();
    #[cfg(not(any(windows, unix)))]
    let managed_root: Option<PathBuf> = None;
    let path_var = std::env::var_os("PATH");
    find_mpv_search(exe_dir, managed_root.as_deref(), path_var.as_deref())
}

#[allow(dead_code)] // Seam testeable de `find_mpv`; lo ejercitan los tests unitarios.
pub(crate) fn find_mpv_in(
    exe_dir: &Path,
    managed_root: Option<&Path>,
    path_var: Option<&OsStr>,
) -> Option<PathBuf> {
    find_mpv_search_in(Some(exe_dir), managed_root, path_var, &[])
}

#[cfg(unix)]
const UNIX_FALLBACK_DIRS: &[&str] = &["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"];

fn platform_fallback_dirs() -> &'static [&'static str] {
    #[cfg(unix)]
    {
        UNIX_FALLBACK_DIRS
    }
    #[cfg(not(unix))]
    {
        &[]
    }
}

fn find_mpv_search(
    exe_dir: Option<&Path>,
    managed_root: Option<&Path>,
    path_var: Option<&OsStr>,
) -> Option<PathBuf> {
    find_mpv_search_in(exe_dir, managed_root, path_var, platform_fallback_dirs())
}

fn find_mpv_search_in(
    exe_dir: Option<&Path>,
    managed_root: Option<&Path>,
    path_var: Option<&OsStr>,
    fallback_dirs: &[&str],
) -> Option<PathBuf> {
    let binary = mpv_binary_name();
    if let Some(dir) = exe_dir {
        let bundled = dir.join("mpv").join(binary);
        if is_executable_file(&bundled) {
            return Some(bundled);
        }
        let beside = dir.join(binary);
        if is_executable_file(&beside) {
            return Some(beside);
        }
    }
    if let Some(root) = managed_root {
        let managed = root.join("tidal-desktop").join("mpv").join(binary);
        if is_executable_file(&managed) {
            return Some(managed);
        }
    }
    if let Some(path) = path_var {
        for entry in std::env::split_paths(path) {
            // Una entrada vacía en PATH resolvería relativo al cwd; se ignora.
            if entry.as_os_str().is_empty() {
                continue;
            }
            let candidate = entry.join(binary);
            if is_executable_file(&candidate) {
                return Some(candidate);
            }
        }
    }
    for dir in fallback_dirs {
        let candidate = Path::new(dir).join(binary);
        if is_executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

/// Argumentos exactos de lanzamiento de mpv (uno por argumento).
pub(crate) fn mpv_args(pipe_name: &str) -> Vec<String> {
    vec![
        "--no-video".to_owned(),
        "--idle=yes".to_owned(),
        "--keep-open=no".to_owned(),
        format!("--input-ipc-server={pipe_name}"),
        "--really-quiet".to_owned(),
        "--prefetch-playlist=yes".to_owned(),
        "--load-scripts=no".to_owned(),
        "--volume-max=100".to_owned(),
        "--cache=yes".to_owned(),
        "--demuxer-max-bytes=150MiB".to_owned(),
        "--demuxer-readahead-secs=60".to_owned(),
        "--force-window=no".to_owned(),
        "--audio-display=no".to_owned(),
        "--osc=no".to_owned(),
    ]
}

/// Conecta al named pipe (Windows) o socket Unix de mpv reintentando cada
/// 100 ms hasta `total_timeout`.
#[cfg(windows)]
pub(crate) async fn connect_pipe(
    pipe: &str,
    total_timeout: Duration,
) -> Result<PipeClient, String> {
    use tokio::net::windows::named_pipe::ClientOptions;

    let deadline = tokio::time::Instant::now() + total_timeout;
    let mut last_error: String;
    loop {
        match ClientOptions::new().open(pipe) {
            Ok(client) => return Ok(client),
            Err(err) => last_error = err.to_string(),
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return Err(format!(
                "no se pudo conectar al pipe de mpv ({pipe}) en {} ms: {last_error}",
                total_timeout.as_millis()
            ));
        }
        tokio::time::sleep((deadline - now).min(Duration::from_millis(100))).await;
    }
}

#[cfg(unix)]
pub(crate) async fn connect_pipe(
    pipe: &str,
    total_timeout: Duration,
) -> Result<PipeClient, String> {
    let deadline = tokio::time::Instant::now() + total_timeout;
    let mut last_error: String;
    loop {
        match tokio::net::UnixStream::connect(pipe).await {
            Ok(client) => return Ok(client),
            Err(err) => last_error = err.to_string(),
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return Err(format!(
                "no se pudo conectar al socket IPC de mpv ({pipe}) en {} ms: {last_error}",
                total_timeout.as_millis()
            ));
        }
        tokio::time::sleep((deadline - now).min(Duration::from_millis(100))).await;
    }
}

#[cfg(not(any(windows, unix)))]
pub(crate) async fn connect_pipe(
    _pipe: &str,
    _total_timeout: Duration,
) -> Result<PipeClient, String> {
    Err("el IPC de mpv sólo está soportado en Windows y Unix".to_owned())
}

fn encode_command(command: serde_json::Value) -> String {
    let mut line = serde_json::json!({ "command": command }).to_string();
    line.push('\n');
    line
}

/// mpv exige `request_id` como campo hermano de `command`
/// (`{"command":[...],"request_id":N}`), nunca dentro del array de comando.
fn encode_command_with_request_id(command: serde_json::Value, request_id: u64) -> String {
    let mut line = serde_json::json!({
        "command": command,
        "request_id": request_id,
    })
    .to_string();
    line.push('\n');
    line
}

fn get_property_line(property: &str, request_id: u64) -> String {
    encode_command_with_request_id(serde_json::json!(["get_property", property]), request_id)
}

/// `Play`: carga reemplazando lo actual, con el `request_id` incremental del
/// intento (para correlacionar su reply), y despausa.
pub(crate) fn play_lines(uri: &str, request_id: u64) -> Vec<String> {
    vec![
        encode_command_with_request_id(serde_json::json!(["loadfile", uri, "replace"]), request_id),
        encode_command(serde_json::json!(["set_property", "pause", false])),
    ]
}

/// `SetNext`: limpia la cola y agrega la pista como siguiente, con el
/// `request_id` incremental del intento (`>= CMD_LOAD_BASE`) para poder
/// ignorar replies viejos y reportar el fallo como `NextFailed`.
pub(crate) fn set_next_lines(uri: &str, request_id: u64) -> Vec<String> {
    vec![
        clear_next_line(),
        encode_command_with_request_id(serde_json::json!(["loadfile", uri, "append"]), request_id),
    ]
}

pub(crate) fn clear_next_line() -> String {
    encode_command(serde_json::json!(["playlist-clear"]))
}

/// `TogglePause`: alterna pausa y consulta el estado inmediatamente.
pub(crate) fn toggle_pause_lines() -> Vec<String> {
    vec![
        encode_command(serde_json::json!(["cycle", "pause"])),
        get_property_line("pause", PROP_PAUSE),
    ]
}

/// `SetPaused`: fija pausa y consulta el estado inmediatamente.
pub(crate) fn set_paused_lines(paused: bool) -> Vec<String> {
    vec![
        encode_command(serde_json::json!(["set_property", "pause", paused])),
        get_property_line("pause", PROP_PAUSE),
    ]
}

/// `Seek`: salto absoluto en segundos y consulta inmediata de `time-pos`.
pub(crate) fn seek_lines(secs: f64) -> Vec<String> {
    vec![
        encode_command(serde_json::json!(["seek", secs, "absolute"])),
        get_property_line("time-pos", PROP_TIME_POS),
    ]
}

pub(crate) fn change_volume_line(delta: i8) -> String {
    encode_command(serde_json::json!(["add", "volume", delta]))
}

pub(crate) fn set_volume_line(volume: u8) -> String {
    encode_command(serde_json::json!(["set_property", "volume", volume]))
}

pub(crate) fn stop_line() -> String {
    encode_command(serde_json::json!(["stop"]))
}

/// Consultas de polling: sólo con pista activa y sin pausa.
pub(crate) fn poll_lines(active: bool, paused: bool) -> Vec<String> {
    if !active || paused {
        return Vec::new();
    }
    [
        ("time-pos", PROP_TIME_POS),
        ("duration", PROP_DURATION),
        ("pause", PROP_PAUSE),
        ("audio-params", PROP_AUDIO_PARAMS),
        ("audio-codec", PROP_AUDIO_CODEC),
        ("volume", PROP_VOLUME),
    ]
    .into_iter()
    .map(|(property, request_id)| get_property_line(property, request_id))
    .collect()
}

/// Traduce una línea JSON de mpv a un [`IpcMessage`]. Líneas malformadas,
/// eventos desconocidos, respuestas de error de propiedades o `request_id`
/// desconocidos → `None`.
///
/// `end-file` lee el detalle de fallo de `file_error` (mpv 0.41/0.42); el
/// campo `error` es sólo para replies de comandos.
pub(crate) fn parse_ipc_message(line: &str) -> Option<IpcMessage> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let value: serde_json::Value = serde_json::from_str(trimmed).ok()?;
    let object = value.as_object()?;

    if let Some(event) = object.get("event").and_then(|value| value.as_str()) {
        let playlist_entry_id = object
            .get("playlist_entry_id")
            .and_then(|value| value.as_u64());
        return match event {
            "start-file" => Some(IpcMessage::StartFile { playlist_entry_id }),
            // Placeholder token 0: the worker replaces it with the token of the
            // entry that actually started before emitting `PlayerEvent::Started { token: 0 }`.
            "file-loaded" => Some(IpcMessage::Event {
                event: PlayerEvent::Started { token: 0 },
                playlist_entry_id,
            }),
            "end-file" => match object.get("reason").and_then(|value| value.as_str()) {
                Some("eof") => Some(IpcMessage::Event {
                    event: PlayerEvent::TrackEnded,
                    playlist_entry_id,
                }),
                Some("error") | Some("unknown") => Some(IpcMessage::Event {
                    event: PlayerEvent::Error(
                        match object
                            .get("file_error")
                            .and_then(|value| value.as_str())
                            .filter(|detail| !detail.is_empty())
                        {
                            Some(detail) => format!("mpv failed to play the track: {detail}"),
                            None => "mpv failed to play the track".to_owned(),
                        },
                    ),
                    playlist_entry_id,
                }),
                // mpv expandió una playlist (.m3u): la entrada original fue
                // reemplazada por `playlist_insert_id` (y siguientes).
                Some("redirect") => Some(IpcMessage::Redirect {
                    playlist_entry_id,
                    playlist_insert_id: object
                        .get("playlist_insert_id")
                        .and_then(|value| value.as_u64()),
                }),
                // `stop`/`quit` y cualquier otro motivo se ignoran.
                _ => None,
            },
            // Otros eventos (idle, seek, etc.) no se usan.
            _ => None,
        };
    }

    let request_id = object.get("request_id")?.as_u64()?;
    let error = object.get("error").and_then(|value| value.as_str());
    if is_load_request_id(request_id) {
        return match error {
            Some("success") => Some(IpcMessage::LoadAccepted {
                request_id,
                playlist_entry_id: object
                    .get("data")
                    .and_then(|data| data.get("playlist_entry_id"))
                    .and_then(|value| value.as_u64()),
            }),
            Some(detail) => Some(IpcMessage::LoadRejected {
                request_id,
                error: detail.to_owned(),
            }),
            None => None,
        };
    }
    if let Some(error) = error
        && error != "success"
    {
        return None;
    }
    let data = object.get("data")?;
    let event = match request_id {
        PROP_TIME_POS => PlayerEvent::Position(data.as_f64()?),
        PROP_DURATION => PlayerEvent::Duration(data.as_f64()?),
        PROP_PAUSE => PlayerEvent::Paused(data.as_bool()?),
        PROP_AUDIO_PARAMS => {
            let samplerate = data.get("samplerate")?;
            let samplerate = samplerate.as_u64().or_else(|| {
                samplerate
                    .as_f64()
                    .filter(|rate| *rate >= 0.0)
                    .map(|rate| rate as u64)
            })?;
            PlayerEvent::SampleRate(u32::try_from(samplerate).ok()?)
        }
        PROP_AUDIO_CODEC => PlayerEvent::Codec(data.as_str()?.to_owned()),
        PROP_VOLUME => {
            let volume = data.as_f64()?;
            if !volume.is_finite() {
                return None;
            }
            PlayerEvent::Volume(volume.round().clamp(0.0, 100.0) as u8)
        }
        _ => return None,
    };
    Some(IpcMessage::Event {
        event,
        playlist_entry_id: None,
    })
}

/// Traduce una línea JSON de mpv a un [`PlayerEvent`] (helper puro del
/// contrato): eventos mapeados y replies de propiedades 1..6. Los `loadfile`,
/// `start-file` y `redirect` no tienen `PlayerEvent` directo y devuelven `None`
/// (el worker usa `parse_ipc_message`).
#[allow(dead_code)] // Contrato de pruebas; el worker usa `parse_ipc_message`.
pub(crate) fn parse_ipc_line(line: &str) -> Option<PlayerEvent> {
    match parse_ipc_message(line)? {
        IpcMessage::Event { event, .. } => Some(event),
        IpcMessage::StartFile { .. }
        | IpcMessage::Redirect { .. }
        | IpcMessage::LoadAccepted { .. }
        | IpcMessage::LoadRejected { .. } => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::player::PlayerEvent;
    use std::ffi::{OsStr, OsString};
    use std::fs;
    use std::path::Path;
    #[cfg(unix)]
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    fn touch(path: &Path) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, b"").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = fs::metadata(path).unwrap().permissions();
            permissions.set_mode(0o755);
            fs::set_permissions(path, permissions).unwrap();
        }
    }

    #[test]
    fn find_mpv_in_prefers_exe_dir_then_localappdata_then_path() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let exe_dir = root.join("exe");
        let local = root.join("local");
        let path_dir_a = root.join("path_a");
        let path_dir_b = root.join("path_b");
        fs::create_dir_all(&exe_dir).unwrap();
        fs::create_dir_all(&local).unwrap();
        fs::create_dir_all(&path_dir_a).unwrap();
        fs::create_dir_all(&path_dir_b).unwrap();

        let binary = mpv_binary_name();
        let bundled = exe_dir.join("mpv").join(binary);
        let beside = exe_dir.join(binary);
        let managed = local.join("tidal-desktop").join("mpv").join(binary);
        let on_path = path_dir_b.join(binary);
        let path_var = std::env::join_paths([&path_dir_a, &path_dir_b]).unwrap();
        let path_os = path_var.as_os_str();

        assert_eq!(
            find_mpv_in(&exe_dir, Some(local.as_path()), Some(path_os)),
            None
        );

        touch(&on_path);
        assert_eq!(
            find_mpv_in(&exe_dir, Some(local.as_path()), Some(path_os)),
            Some(on_path.clone())
        );
        // PATH vacío no debe resolver el binario relativo al directorio actual.
        assert_eq!(
            find_mpv_in(&exe_dir, Some(local.as_path()), Some(OsStr::new(""))),
            None
        );

        touch(&managed);
        assert_eq!(
            find_mpv_in(&exe_dir, Some(local.as_path()), Some(path_os)),
            Some(managed.clone())
        );

        touch(&beside);
        assert_eq!(
            find_mpv_in(&exe_dir, Some(local.as_path()), Some(path_os)),
            Some(beside.clone())
        );

        #[cfg(unix)]
        {
            // En Unix `<exe_dir>/mpv` no puede ser a la vez el archivo de al
            // lado del ejecutable y la carpeta del mpv empaquetado; se prueba
            // primero el archivo y luego se reemplaza por la carpeta.
            fs::remove_file(&beside).unwrap();
        }
        touch(&bundled);
        assert_eq!(
            find_mpv_in(&exe_dir, Some(local.as_path()), Some(path_os)),
            Some(bundled.clone())
        );
        assert_eq!(find_mpv_in(&exe_dir, None, None), Some(bundled));
        assert_eq!(
            find_mpv_in(
                root,
                Some(local.as_path()),
                Some(OsString::new().as_os_str())
            ),
            Some(managed)
        );
    }

    #[test]
    fn parse_ipc_line_maps_events_and_property_ids() {
        assert_eq!(
            parse_ipc_line(r#"{"event":"file-loaded"}"#),
            Some(PlayerEvent::Started { token: 0 })
        );
        assert_eq!(
            parse_ipc_line(r#"{"event":"end-file","reason":"eof"}"#),
            Some(PlayerEvent::TrackEnded)
        );
        // `end-file` con reason error/unknown es un fallo de carga, no un fin normal.
        assert_eq!(
            parse_ipc_line(r#"{"event":"end-file","reason":"error"}"#),
            Some(PlayerEvent::Error(
                "mpv failed to play the track".to_owned()
            ))
        );
        assert_eq!(
            parse_ipc_line(
                r#"{"event":"end-file","reason":"error","file_error":"unrecognized file format"}"#
            ),
            Some(PlayerEvent::Error(
                "mpv failed to play the track: unrecognized file format".to_owned()
            ))
        );
        // El detalle se lee de `file_error`; `error` es sólo para replies de comandos.
        assert_eq!(
            parse_ipc_line(r#"{"event":"end-file","reason":"error","error":"no leer esto"}"#),
            Some(PlayerEvent::Error(
                "mpv failed to play the track".to_owned()
            ))
        );
        assert_eq!(
            parse_ipc_line(r#"{"event":"end-file","reason":"unknown"}"#),
            Some(PlayerEvent::Error(
                "mpv failed to play the track".to_owned()
            ))
        );
        for ignored in [
            r#"{"event":"end-file","reason":"stop"}"#,
            r#"{"event":"end-file","reason":"quit"}"#,
            r#"{"event":"end-file","reason":"redirect"}"#,
            r#"{"event":"end-file","reason":"redirect","playlist_entry_id":1,"playlist_insert_id":2,"playlist_insert_num_entries":1}"#,
            r#"{"event":"end-file"}"#,
            r#"{"event":"end-file","reason":""}"#,
            r#"{"event":"idle"}"#,
            r#"{"event":"pause"}"#,
            r#"{"event":"start-file","playlist_entry_id":4}"#,
        ] {
            assert_eq!(parse_ipc_line(ignored), None, "debe ignorar {ignored}");
        }

        // Las respuestas de `loadfile` (request_id incremental >= 9) y los
        // eventos sin PlayerEvent asociado (start-file/redirect) no salen por
        // `parse_ipc_line`; el worker usa `parse_ipc_message`.
        assert_eq!(
            parse_ipc_line(r#"{"data":null,"error":"success","request_id":9}"#),
            None
        );
        assert_eq!(
            parse_ipc_line(r#"{"data":null,"error":"loading failed","request_id":9}"#),
            None
        );
        assert_eq!(
            parse_ipc_line(r#"{"data":null,"error":"loading failed","request_id":10}"#),
            None
        );
        assert_eq!(
            parse_ipc_line(r#"{"data":{"playlist_entry_id":4},"request_id":9,"error":"success"}"#),
            None
        );
        // Ids viejos (7, 8) ya no se usan: se ignoran.
        assert_eq!(
            parse_ipc_line(r#"{"data":null,"error":"loading failed","request_id":7}"#),
            None
        );
        assert_eq!(
            parse_ipc_line(r#"{"data":null,"error":"loading failed","request_id":8}"#),
            None
        );

        assert_eq!(
            parse_ipc_line(r#"{"data":12.5,"error":"success","request_id":1}"#),
            Some(PlayerEvent::Position(12.5))
        );
        assert_eq!(
            parse_ipc_line(r#"{"data":240.0,"error":"success","request_id":2}"#),
            Some(PlayerEvent::Duration(240.0))
        );
        assert_eq!(
            parse_ipc_line(r#"{"data":true,"error":"success","request_id":3}"#),
            Some(PlayerEvent::Paused(true))
        );
        assert_eq!(
            parse_ipc_line(r#"{"data":false,"error":"success","request_id":3}"#),
            Some(PlayerEvent::Paused(false))
        );
        assert_eq!(
            parse_ipc_line(
                r#"{"data":{"channel-count":2,"format":"floatp","samplerate":44100},"error":"success","request_id":4}"#
            ),
            Some(PlayerEvent::SampleRate(44100))
        );
        assert_eq!(
            parse_ipc_line(r#"{"data":"flac","error":"success","request_id":5}"#),
            Some(PlayerEvent::Codec("flac".to_owned()))
        );
        assert_eq!(
            parse_ipc_line(r#"{"data":73.6,"error":"success","request_id":6}"#),
            Some(PlayerEvent::Volume(74))
        );
        assert_eq!(
            parse_ipc_line(r#"{"data":150.0,"error":"success","request_id":6}"#),
            Some(PlayerEvent::Volume(100))
        );
        assert_eq!(
            parse_ipc_line(r#"{"data":-3.0,"error":"success","request_id":6}"#),
            Some(PlayerEvent::Volume(0))
        );

        for none in [
            "",
            "   ",
            "no es json",
            "{",
            "[]",
            "\"texto\"",
            "{}",
            r#"{"data":1.0,"error":"success","request_id":0}"#,
            r#"{"data":1.0,"error":"success","request_id":7}"#,
            r#"{"error":"success"}"#,
            r#"{"request_id":1,"error":"property unavailable"}"#,
            r#"{"data":null,"error":"success","request_id":1}"#,
            r#"{"data":"x","error":"success","request_id":1}"#,
            r#"{"data":{"channel-count":2},"error":"success","request_id":4}"#,
            r#"{"data":null,"error":"success","request_id":5}"#,
            r#"{"data":null,"error":"success","request_id":6}"#,
        ] {
            assert_eq!(
                parse_ipc_line(none),
                None,
                "debe devolver None para {none:?}"
            );
        }
    }

    #[tokio::test]
    async fn connect_pipe_times_out_when_pipe_absent() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        #[cfg(windows)]
        let pipe = format!(
            r"\\.\pipe\tidal-desktop-inexistente-{}-{nanos}",
            std::process::id()
        );
        #[cfg(unix)]
        let pipe = {
            let candidate =
                std::env::temp_dir().join(format!("td-miss-{}-{nanos}.sock", std::process::id()));
            if unix_path_len(&candidate) <= UNIX_SOCKET_PATH_LIMIT {
                candidate.to_string_lossy().into_owned()
            } else {
                format!("/tmp/td-miss-{}-{nanos}.sock", std::process::id())
            }
        };
        let started = Instant::now();
        let result = connect_pipe(&pipe, Duration::from_millis(300)).await;
        let error = result.expect_err("un endpoint inexistente no debe conectar");
        assert!(
            error.contains(&pipe),
            "el error debe incluir el endpoint {pipe}: {error}"
        );
        let elapsed = started.elapsed();
        assert!(
            elapsed >= Duration::from_millis(250),
            "debe reintentar hasta agotar el timeout: {elapsed:?}"
        );
        assert!(
            elapsed < Duration::from_secs(3),
            "no debe colgarse más allá del timeout: {elapsed:?}"
        );
    }

    #[test]
    fn launch_args_match_the_mpv_contract() {
        let pipe = r"\\.\pipe\tidal-desktop-mpv-4242";
        let args = mpv_args(pipe);
        let expected: Vec<String> = vec![
            "--no-video",
            "--idle=yes",
            "--keep-open=no",
            r"--input-ipc-server=\\.\pipe\tidal-desktop-mpv-4242",
            "--really-quiet",
            "--prefetch-playlist=yes",
            "--load-scripts=no",
            "--volume-max=100",
            "--cache=yes",
            "--demuxer-max-bytes=150MiB",
            "--demuxer-readahead-secs=60",
            "--force-window=no",
            "--audio-display=no",
            "--osc=no",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        assert_eq!(args, expected);
        let default_endpoint = default_pipe_name();
        #[cfg(windows)]
        assert_eq!(
            default_endpoint,
            format!(r"\\.\pipe\tidal-desktop-mpv-{}", std::process::id())
        );
        #[cfg(unix)]
        {
            assert_eq!(default_endpoint, pipe_name_for(std::process::id()));
            assert!(
                default_endpoint.len() <= UNIX_SOCKET_PATH_LIMIT,
                "el socket Unix debe entrar en sockaddr_un: {} bytes ({default_endpoint})",
                default_endpoint.len()
            );
            let pid_text = std::process::id().to_string();
            assert!(
                default_endpoint.contains(pid_text.as_str()),
                "el endpoint debe incluir el PID: {default_endpoint}"
            );
        }
    }

    #[test]
    #[cfg(unix)]
    fn unix_choose_endpoint_prefers_xdg_and_shortens_long_paths() {
        let xdg = Path::new("/run/user/1000");
        let chosen = choose_unix_endpoint(4242, Some(xdg), Path::new("/tmp"), "deadbeef");
        assert_eq!(
            chosen.as_path(),
            Path::new("/run/user/1000/tidal-desktop/mpv-4242.sock")
        );
        assert!(unix_path_len(&chosen) <= UNIX_SOCKET_PATH_LIMIT);

        // Un XDG_RUNTIME_DIR demasiado largo cae al directorio temporal privado.
        let long_xdg = format!("/run/user/{}", "x".repeat(120));
        let chosen = choose_unix_endpoint(
            4242,
            Some(Path::new(long_xdg.as_str())),
            Path::new("/tmp"),
            "deadbeef",
        );
        assert_eq!(
            chosen.as_path(),
            Path::new("/tmp/tidal-desktop-mpv-4242-deadbeef/mpv.sock")
        );
        assert!(unix_path_len(&chosen) <= UNIX_SOCKET_PATH_LIMIT);

        // Un TMPDIR largo (p. ej. macOS) usa el nombre corto alternativo.
        let long_temp = format!("/var/folders/{}", "y".repeat(50));
        let chosen = choose_unix_endpoint(
            4242,
            Some(Path::new(long_xdg.as_str())),
            Path::new(long_temp.as_str()),
            "deadbeef",
        );
        assert_eq!(
            chosen,
            Path::new(long_temp.as_str()).join("td-mpv-4242-deadbeef/s")
        );
        assert!(unix_path_len(&chosen) <= UNIX_SOCKET_PATH_LIMIT);

        // Si hasta el nombre corto bajo temp_dir supera el limite, cae a /tmp.
        let huge_temp = format!("/var/folders/{}", "z".repeat(90));
        let chosen = choose_unix_endpoint(
            4242,
            Some(Path::new(long_xdg.as_str())),
            Path::new(huge_temp.as_str()),
            "deadbeef",
        );
        assert_eq!(chosen, Path::new("/tmp/td-mpv-4242-deadbeef/s"));
        assert!(unix_path_len(&chosen) <= UNIX_SOCKET_PATH_LIMIT);
        // Sin XDG_RUNTIME_DIR se usa temp_dir.
        let chosen = choose_unix_endpoint(4242, None, Path::new("/tmp"), "deadbeef");
        assert_eq!(
            chosen.as_path(),
            Path::new("/tmp/tidal-desktop-mpv-4242-deadbeef/mpv.sock")
        );
    }

    #[test]
    #[cfg(unix)]
    fn unix_prepare_and_cleanup_ipc_endpoint_private_socket_dir() {
        use std::os::unix::fs::{DirBuilderExt, FileTypeExt, PermissionsExt};
        use std::os::unix::net::UnixListener;

        // Directorio temporal aislado y corto (bajo /tmp) con limpieza
        // automática: nunca usa un PID/token fijo compartido entre checkouts.
        let base = tempfile::Builder::new()
            .prefix("td-ipc-")
            .tempdir_in("/tmp")
            .unwrap();
        let pid = 987_654_321u32;
        let token = format!("{:08x}", rand::random::<u32>());
        let endpoint = choose_unix_endpoint(pid, None, base.path(), &token)
            .to_string_lossy()
            .into_owned();
        assert!(endpoint.len() <= UNIX_SOCKET_PATH_LIMIT, "{endpoint}");
        let path = PathBuf::from(endpoint.as_str());
        let parent = path.parent().unwrap().to_path_buf();
        assert!(
            parent.starts_with(base.path()),
            "el endpoint debe quedar aislado bajo el tempdir del test: {endpoint}"
        );
        cleanup_ipc_endpoint(&endpoint, None);
        assert!(!parent.exists());

        let prepared = prepare_ipc_endpoint(&endpoint).unwrap();
        let meta = std::fs::symlink_metadata(&parent).unwrap();
        assert!(meta.is_dir());
        assert_eq!(
            meta.permissions().mode() & 0o777,
            0o700,
            "el directorio del socket debe ser privado 0700"
        );

        // Un socket viejo (simula un mpv caído) se elimina y permite re-bindear.
        let stale = UnixListener::bind(&path).unwrap();
        assert!(
            std::fs::symlink_metadata(&path)
                .unwrap()
                .file_type()
                .is_socket()
        );
        drop(stale);
        prepare_ipc_endpoint(&endpoint).unwrap();
        assert!(!path.exists(), "prepare debe borrar el socket viejo");
        let fresh = UnixListener::bind(&path).unwrap();
        drop(fresh);
        assert!(path.exists());

        cleanup_ipc_endpoint(&endpoint, Some(&prepared));
        assert!(!path.exists(), "cleanup debe borrar el socket");
        assert!(
            parent.exists(),
            "cleanup de sesión no debe liberar el directorio privado del worker"
        );
        remove_ipc_endpoint_dir(&endpoint, Some(&prepared));
        assert!(
            !parent.exists(),
            "remove_ipc_endpoint_dir debe retirar el directorio privado al apagar"
        );

        // Nunca se borra un archivo común que no sea un socket.
        let mut builder = std::fs::DirBuilder::new();
        builder.mode(0o700);
        builder.create(&parent).unwrap();
        std::fs::write(&path, b"no soy un socket").unwrap();
        assert!(prepare_ipc_endpoint(&endpoint).is_err());
        assert!(path.exists(), "prepare no debe borrar un archivo común");
        std::fs::remove_file(&path).unwrap();
        std::fs::remove_dir(&parent).unwrap();

        // Un directorio padre symlink se rechaza (no se sigue ni se cambia su modo).
        let real_parent = base.path().join("real-parent");
        let link_parent = base.path().join("link-parent");
        std::fs::create_dir(&real_parent).unwrap();
        std::os::unix::fs::symlink(&real_parent, &link_parent).unwrap();
        let link_endpoint = link_parent.join("mpv.sock");
        assert!(
            prepare_ipc_endpoint(&link_endpoint.to_string_lossy()).is_err(),
            "un padre symlink debe rechazarse"
        );
        assert!(
            std::fs::symlink_metadata(&link_parent)
                .unwrap()
                .file_type()
                .is_symlink()
        );

        // La carpeta compartida de XDG no se retira en cleanup; el socket sí.
        let xdg = tempfile::Builder::new()
            .prefix("td-xdg-")
            .tempdir_in(base.path())
            .unwrap();
        let xdg_endpoint = choose_unix_endpoint(pid, Some(xdg.path()), base.path(), &token)
            .to_string_lossy()
            .into_owned();
        let xdg_socket = PathBuf::from(xdg_endpoint.as_str());
        let xdg_shared_dir = xdg.path().join("tidal-desktop");
        let xdg_prepared = prepare_ipc_endpoint(&xdg_endpoint).unwrap();
        let listener = UnixListener::bind(&xdg_socket).unwrap();
        drop(listener);
        cleanup_ipc_endpoint(&xdg_endpoint, Some(&xdg_prepared));
        assert!(!xdg_socket.exists());
        assert!(
            xdg_shared_dir.is_dir(),
            "cleanup no debe borrar la carpeta XDG compartida"
        );
        remove_ipc_endpoint_dir(&xdg_endpoint, Some(&xdg_prepared));
        assert!(
            xdg_shared_dir.is_dir(),
            "el apagado final tampoco debe borrar la carpeta XDG compartida"
        );

        // Si el directorio preparado se reemplaza por otro en la misma ruta,
        // cleanup/retiro no deben tocar el socket ni el directorio ajenos:
        // la identidad dev+ino preparada no coincide.
        let swap_base = tempfile::Builder::new()
            .prefix("td-ipc-swap-")
            .tempdir_in("/tmp")
            .unwrap();
        let swap_endpoint = choose_unix_endpoint(pid, None, swap_base.path(), &token)
            .to_string_lossy()
            .into_owned();
        let swap_path = PathBuf::from(swap_endpoint.as_str());
        let swap_parent = swap_path.parent().unwrap().to_path_buf();
        let prepared_swap = prepare_ipc_endpoint(&swap_endpoint).unwrap();
        let displaced = swap_parent.with_extension("displaced");
        std::fs::rename(&swap_parent, &displaced).unwrap();
        std::fs::create_dir(&swap_parent).unwrap();
        std::fs::set_permissions(&swap_parent, std::fs::Permissions::from_mode(0o700)).unwrap();
        let replacement = UnixListener::bind(&swap_path).unwrap();
        drop(replacement);
        cleanup_ipc_endpoint(&swap_endpoint, Some(&prepared_swap));
        assert!(
            swap_path.exists(),
            "cleanup no debe borrar el socket de un directorio reemplazado"
        );
        remove_ipc_endpoint_dir(&swap_endpoint, Some(&prepared_swap));
        assert!(
            swap_parent.exists() && displaced.exists(),
            "el retiro no debe borrar ni el reemplazo ni el directorio desplazado"
        );
        std::fs::remove_file(&swap_path).unwrap();
        std::fs::remove_dir(&swap_parent).unwrap();
        std::fs::remove_dir(&displaced).unwrap();
    }

    #[tokio::test]
    #[cfg(unix)]
    async fn unix_socket_peer_pid_must_match_child_process() {
        let peer_dir = tempfile::Builder::new()
            .prefix("td-peer-")
            .tempdir_in("/tmp")
            .unwrap();
        let peer_socket = peer_dir.path().join("s");
        let listener = tokio::net::UnixListener::bind(&peer_socket).unwrap();
        let (client, accepted) = tokio::join!(
            tokio::net::UnixStream::connect(&peer_socket),
            listener.accept()
        );
        let client = client.unwrap();
        let _server = accepted.unwrap().0;
        verify_socket_peer_is_pid(&client, std::process::id()).unwrap();
        assert!(
            verify_socket_peer_is_pid(&client, std::process::id().wrapping_add(1)).is_err(),
            "un PID distinto debe rechazarse"
        );
        assert!(is_fake_test_endpoint("/tmp/td-mpv-test-x/s"));
        assert!(!is_fake_test_endpoint("/tmp/td-mpv-1234-deadbeef/s"));
    }

    #[test]
    #[cfg(unix)]
    fn unix_find_mpv_skips_non_executable_candidates() {
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let exe_dir = root.join("exe");
        let path_a = root.join("path_a");
        let path_b = root.join("path_b");
        fs::create_dir_all(&exe_dir).unwrap();
        fs::create_dir_all(&path_a).unwrap();
        fs::create_dir_all(&path_b).unwrap();
        let binary = mpv_binary_name();

        // Un archivo no ejecutable en una ruta anterior no debe seleccionarse.
        let non_exec = path_a.join(binary);
        fs::write(&non_exec, b"").unwrap();
        let mut permissions = fs::metadata(&non_exec).unwrap().permissions();
        permissions.set_mode(0o644);
        fs::set_permissions(&non_exec, permissions).unwrap();

        let executable = path_b.join(binary);
        touch(&executable);
        let path_var = std::env::join_paths([&path_a, &path_b]).unwrap();
        assert_eq!(
            find_mpv_in(&exe_dir, None, Some(path_var.as_os_str())),
            Some(executable)
        );

        // Si el único candidato no es ejecutable, el lanzamiento se rechaza y
        // la búsqueda no lo devuelve.
        assert!(!is_executable_file(&non_exec));
        assert_eq!(find_mpv_in(&exe_dir, None, Some(path_a.as_os_str())), None);
        assert!(is_executable_file(&touch_path(&exe_dir, binary)));
    }

    fn touch_path(dir: &Path, binary: &str) -> PathBuf {
        let path = dir.join(binary);
        touch(&path);
        path
    }

    #[test]
    #[cfg(unix)]
    fn unix_find_mpv_in_falls_back_to_standard_dirs_and_ignores_empty_path() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let exe_dir = root.join("exe");
        let managed = root.join("managed");
        let fallback = root.join("fallback");
        fs::create_dir_all(&exe_dir).unwrap();
        fs::create_dir_all(&managed).unwrap();
        fs::create_dir_all(&fallback).unwrap();
        let fallback_str = fallback.to_str().unwrap().to_owned();
        let fallbacks: Vec<&str> = vec![fallback_str.as_str()];

        assert_eq!(
            find_mpv_search_in(
                Some(&exe_dir),
                Some(&managed),
                Some(OsStr::new("")),
                &fallbacks
            ),
            None
        );
        let on_fallback = fallback.join("mpv");
        touch(&on_fallback);
        assert_eq!(
            find_mpv_search_in(
                Some(&exe_dir),
                Some(&managed),
                Some(OsStr::new("")),
                &fallbacks
            ),
            Some(on_fallback)
        );
    }

    #[test]
    fn command_lines_encode_expected_ipc_json() {
        let parse = |lines: Vec<String>| -> Vec<serde_json::Value> {
            lines
                .iter()
                .map(|line| {
                    assert!(line.ends_with('\n'), "cada comando termina en newline");
                    serde_json::from_str(line.trim_end()).unwrap()
                })
                .collect()
        };

        assert_eq!(
            parse(play_lines(r"C:\music\a.wav", 9)),
            vec![
                serde_json::json!({
                    "command": ["loadfile", r"C:\music\a.wav", "replace"],
                    "request_id": 9
                }),
                serde_json::json!({"command": ["set_property", "pause", false]}),
            ]
        );
        assert_eq!(
            parse(play_lines(r"C:\music\b.wav", 12)),
            vec![
                serde_json::json!({
                    "command": ["loadfile", r"C:\music\b.wav", "replace"],
                    "request_id": 12
                }),
                serde_json::json!({"command": ["set_property", "pause", false]}),
            ]
        );
        assert_eq!(
            parse(set_next_lines("https://cdn.example/x.flac", 10)),
            vec![
                serde_json::json!({"command": ["playlist-clear"]}),
                serde_json::json!({
                    "command": ["loadfile", "https://cdn.example/x.flac", "append"],
                    "request_id": 10
                }),
            ]
        );
        assert_eq!(
            parse(set_next_lines("https://cdn.example/y.flac", 11)),
            vec![
                serde_json::json!({"command": ["playlist-clear"]}),
                serde_json::json!({
                    "command": ["loadfile", "https://cdn.example/y.flac", "append"],
                    "request_id": 11
                }),
            ]
        );
        assert_eq!(
            parse(vec![clear_next_line()]),
            vec![serde_json::json!({"command": ["playlist-clear"]})]
        );
        // `request_id` va como campo hermano de `command` (no dentro del array).
        assert_eq!(
            parse(toggle_pause_lines()),
            vec![
                serde_json::json!({"command": ["cycle", "pause"]}),
                serde_json::json!({"command": ["get_property", "pause"], "request_id": 3}),
            ]
        );
        assert_eq!(
            parse(set_paused_lines(true)),
            vec![
                serde_json::json!({"command": ["set_property", "pause", true]}),
                serde_json::json!({"command": ["get_property", "pause"], "request_id": 3}),
            ]
        );
        assert_eq!(
            parse(seek_lines(42.5)),
            vec![
                serde_json::json!({"command": ["seek", 42.5, "absolute"]}),
                serde_json::json!({"command": ["get_property", "time-pos"], "request_id": 1}),
            ]
        );
        assert_eq!(
            parse(vec![change_volume_line(-5)]),
            vec![serde_json::json!({"command": ["add", "volume", -5]})]
        );
        assert_eq!(
            parse(vec![set_volume_line(55)]),
            vec![serde_json::json!({"command": ["set_property", "volume", 55]})]
        );
        assert_eq!(
            parse(vec![stop_line()]),
            vec![serde_json::json!({"command": ["stop"]})]
        );
    }

    #[test]
    fn poll_lines_are_sent_only_when_active_and_not_paused() {
        assert!(poll_lines(false, false).is_empty());
        assert!(poll_lines(false, true).is_empty());
        assert!(poll_lines(true, true).is_empty());

        let lines = poll_lines(true, false);
        assert_eq!(lines.len(), 6);
        let parsed: Vec<serde_json::Value> = lines
            .iter()
            .map(|line| {
                assert!(line.ends_with('\n'));
                serde_json::from_str(line.trim_end()).unwrap()
            })
            .collect();
        let expected = [
            ("time-pos", 1),
            ("duration", 2),
            ("pause", 3),
            ("audio-params", 4),
            ("audio-codec", 5),
            ("volume", 6),
        ];
        for (value, (prop, id)) in parsed.iter().zip(expected) {
            assert_eq!(
                value,
                &serde_json::json!({"command": ["get_property", prop], "request_id": id})
            );
        }
    }

    #[test]
    fn parse_ipc_message_exposes_entry_ids_and_load_replies() {
        assert_eq!(
            parse_ipc_message(
                r#"{"data":{"playlist_entry_id":7},"request_id":9,"error":"success"}"#
            ),
            Some(IpcMessage::LoadAccepted {
                request_id: 9,
                playlist_entry_id: Some(7),
            })
        );
        assert_eq!(
            parse_ipc_message(r#"{"data":null,"error":"success","request_id":10}"#),
            Some(IpcMessage::LoadAccepted {
                request_id: 10,
                playlist_entry_id: None,
            })
        );
        assert_eq!(
            parse_ipc_message(r#"{"data":null,"error":"loading failed","request_id":9}"#),
            Some(IpcMessage::LoadRejected {
                request_id: 9,
                error: "loading failed".to_owned(),
            })
        );
        assert_eq!(
            parse_ipc_message(r#"{"data":null,"error":"nope","request_id":11}"#),
            Some(IpcMessage::LoadRejected {
                request_id: 11,
                error: "nope".to_owned(),
            })
        );
        assert_eq!(
            parse_ipc_message(r#"{"event":"end-file","reason":"eof","playlist_entry_id":4}"#),
            Some(IpcMessage::Event {
                event: PlayerEvent::TrackEnded,
                playlist_entry_id: Some(4),
            })
        );
        assert_eq!(
            parse_ipc_message(
                r#"{"event":"end-file","reason":"error","playlist_entry_id":5,"file_error":"failed"}"#
            ),
            Some(IpcMessage::Event {
                event: PlayerEvent::Error("mpv failed to play the track: failed".to_owned()),
                playlist_entry_id: Some(5),
            })
        );
        assert_eq!(
            parse_ipc_message(r#"{"event":"file-loaded","playlist_entry_id":6}"#),
            Some(IpcMessage::Event {
                event: PlayerEvent::Started { token: 0 },
                playlist_entry_id: Some(6),
            })
        );
        assert_eq!(
            parse_ipc_message(r#"{"event":"file-loaded"}"#),
            Some(IpcMessage::Event {
                event: PlayerEvent::Started { token: 0 },
                playlist_entry_id: None,
            })
        );
        assert_eq!(
            parse_ipc_message(r#"{"data":12.5,"error":"success","request_id":1}"#),
            Some(IpcMessage::Event {
                event: PlayerEvent::Position(12.5),
                playlist_entry_id: None,
            })
        );
        // `start-file` (forma real de mpv 0.41/0.42): identifica la entrada
        // cuyo `file-loaded` viene después.
        assert_eq!(
            parse_ipc_message(r#"{"event":"start-file","playlist_entry_id":4}"#),
            Some(IpcMessage::StartFile {
                playlist_entry_id: Some(4),
            })
        );
        assert_eq!(
            parse_ipc_message(r#"{"event":"start-file"}"#),
            Some(IpcMessage::StartFile {
                playlist_entry_id: None,
            })
        );
        // `end-file` con reason redirect (mpv expandió una playlist .m3u):
        // entrada original + primera entrada insertada.
        assert_eq!(
            parse_ipc_message(
                r#"{"event":"end-file","reason":"redirect","playlist_entry_id":1,"playlist_insert_id":2,"playlist_insert_num_entries":1}"#
            ),
            Some(IpcMessage::Redirect {
                playlist_entry_id: Some(1),
                playlist_insert_id: Some(2),
            })
        );
        assert_eq!(
            parse_ipc_message(r#"{"event":"end-file","reason":"redirect","playlist_entry_id":1}"#),
            Some(IpcMessage::Redirect {
                playlist_entry_id: Some(1),
                playlist_insert_id: None,
            })
        );
        assert_eq!(parse_ipc_message("no es json"), None);
        assert_eq!(
            parse_ipc_message(r#"{"data":null,"error":"loading failed","request_id":7}"#),
            None
        );
        assert_eq!(
            parse_ipc_message(r#"{"data":null,"error":"loading failed","request_id":8}"#),
            None
        );
        assert_eq!(
            parse_ipc_message(r#"{"event":"file-loaded"} trailing"#),
            None
        );
    }
}
