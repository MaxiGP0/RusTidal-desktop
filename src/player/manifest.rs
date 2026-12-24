//! Servidor local de manifiestos HLS para FLAC multiparte.
//!
//! TIDAL entrega el FLAC lossless en segmentos consecutivos; mpv los reproduce
//! sin cortes si recibe una playlist HLS (`m3u8`) que liste todas las URLs en
//! orden. Este módulo arma esa playlist, guarda una copia en disco y la sirve
//! en un puerto efímero de loopback para que mpv la descargue sin salir de
//! localhost.
//!
//! Modelo de amenaza: el servidor escucha sólo en `127.0.0.1` y no usa token
//! (un solo usuario local). Cada registro tiene una URL propia por carga y se
//! retira (`unregister`/`cleanup`) apenas deja de ser necesario para no exponer
//! URLs de segmentos más tiempo del necesario.
//!
//! Aislamiento entre workers/instancias: cada [`ManifestServer`] crea su propio
//! directorio `<cache_dir>/manifests/<scope_id>/` y sus archivos se llaman
//! `<registration_id>.m3u8` (id único por carga, no por `track_id`). Un worker
//! nuevo nunca borra ni toca archivos de otro worker vivo, así que un archivo
//! bloqueado de otra instancia no puede deshabilitarle el playback multiparte.
//!
//! Registros "lingering": un registro puede pasar de `live` a `lingering`
//! ([`ManifestServer::linger`]) y volver con [`ManifestServer::revive`]. Mientras
//! está en `lingering` la URL se sigue sirviendo y el archivo sigue en disco,
//! pero ya no es una entrada activa de la cola; se usa para no revocar un
//! manifiesto que mpv podría estar por buscar durante un reemplazo de cola. El
//! worker los purga con `unregister` cuando confirma que ya no se necesitan
//! (eventos de la entrada, Stop, apagado o tope de lingering).
//!
//! Publicación y limpieza: `register`, `unregister`, `linger`, `revive` y
//! `cleanup_checked` se serializan con un mutex de operaciones; un registro se
//! publica en `live` recién después de que la escritura en disco tuvo éxito. Si
//! la escritura falla no se publica la URL y el archivo/staging que haya
//! quedado se registra para borrarse o reintentarse en el apagado verificado.
//!
//! Nota (v1, parkeado): no hay reconciliación global de directorios de otros
//! workers; los restos de una ejecución caída (`manifests/w-.../`) pueden
//! quedar en disco hasta limpieza manual o del sistema. Tampoco se asume nada
//! sobre la duración real de los segmentos BTS: se declaran 10.0 s fijos
//! (contrato del brief) y mpv deriva la duración real del FLAC.

use std::collections::{BTreeSet, HashMap};
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

use crate::api::models::StreamInfo;

const SEGMENT_DURATION: &str = "10.0";
/// Entero ≥ el mayor `EXTINF` redondeado (10.0 s), requerido por RFC 8216.
/// Asume segmentos de hasta 10 s (ver nota de parkeo en el doc del módulo).
const TARGET_DURATION: u32 = 10;
const M3U8_CONTENT_TYPE: &str = "application/vnd.apple.mpegurl";
const MAX_REQUEST_HEAD: usize = 8 * 1024;
const REQUEST_READ_TIMEOUT: Duration = Duration::from_secs(5);

static SCOPE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Id único por instancia de servidor/worker.
fn new_scope_id() -> String {
    let counter = SCOPE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    format!("w-{}-{nanos:x}-{counter}", std::process::id())
}

/// Playlist HLS que concatena los segmentos FLAC en orden.
pub fn build_flac_m3u8(segment_urls: &[String]) -> String {
    let mut playlist = String::from("#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:");
    playlist.push_str(&TARGET_DURATION.to_string());
    playlist.push('\n');
    for url in segment_urls {
        playlist.push_str("#EXTINF:");
        playlist.push_str(SEGMENT_DURATION);
        playlist.push_str(",\n");
        playlist.push_str(url);
        playlist.push('\n');
    }
    playlist.push_str("#EXT-X-ENDLIST\n");
    playlist
}

/// Resultado de registrar una carga multiparte: id de registro único (por
/// carga, aunque sea el mismo `track_id`) y URL local para mpv.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ManifestRegistration {
    pub id: u64,
    pub url: String,
}

struct ManifestState {
    /// Registros vivos (entradas actual/siguiente de la cola) servidos por HTTP.
    live: HashMap<u64, String>,
    /// Registros retirados de la cola pero todavía servidos por si mpv los
    /// necesita durante un reemplazo; se revocan con `unregister`/cleanup.
    lingering: HashMap<u64, String>,
    /// Registros cuya URL ya se revocó pero cuyo archivo (final o staging
    /// `.m3u8.tmp`) no se pudo borrar; se reintenta y se informa en el apagado.
    pending_deletions: BTreeSet<u64>,
    next_id: u64,
}

struct Shared {
    state: Mutex<ManifestState>,
    /// Serializa las operaciones que tocan estado + disco (`register`,
    /// `unregister`, `linger`, `revive`, `cleanup_checked`) para que un cleanup
    /// no pueda correr entre la publicación de un registro y su escritura.
    ops: Mutex<()>,
    scope_dir: PathBuf,
    port: u16,
    #[cfg(test)]
    register_delay_ms: AtomicU64,
    #[cfg(test)]
    fail_next_write: std::sync::atomic::AtomicBool,
}

/// Servidor HTTP mínimo en `127.0.0.1:<puerto efímero>` que sirve
/// `GET /{registration_id}.m3u8` para los manifiestos registrados por este
/// worker.
pub struct ManifestServer {
    shared: Arc<Shared>,
    task: Mutex<Option<JoinHandle<()>>>,
}

impl ManifestServer {
    /// Crea el directorio propio de este worker, bindea el listener en
    /// loopback y lanza la tarea de aceptación en el runtime tokio actual
    /// (debe llamarse dentro de un runtime).
    pub fn start(cache_dir: PathBuf) -> anyhow::Result<Self> {
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        listener.set_nonblocking(true)?;
        let port = listener.local_addr()?.port();
        let scope_dir = cache_dir.join("manifests").join(new_scope_id());
        std::fs::create_dir_all(&scope_dir).map_err(|err| {
            anyhow::anyhow!(
                "no se pudo crear la carpeta de manifiestos {}: {err}",
                scope_dir.display()
            )
        })?;
        let listener = TcpListener::from_std(listener)?;
        let shared = Arc::new(Shared {
            state: Mutex::new(ManifestState {
                live: HashMap::new(),
                lingering: HashMap::new(),
                pending_deletions: BTreeSet::new(),
                next_id: 1,
            }),
            ops: Mutex::new(()),
            scope_dir,
            port,
            #[cfg(test)]
            register_delay_ms: AtomicU64::new(0),
            #[cfg(test)]
            fail_next_write: std::sync::atomic::AtomicBool::new(false),
        });
        let task = tokio::spawn(accept_loop(listener, Arc::clone(&shared)));
        Ok(Self {
            shared,
            task: Mutex::new(Some(task)),
        })
    }

    fn lock_ops(&self) -> MutexGuard<'_, ()> {
        self.shared
            .ops
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn lock_state(&self) -> MutexGuard<'_, ManifestState> {
        self.shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Registra una playlist multiparte en un registro nuevo (id único por
    /// llamada). La escritura en `<scope_dir>/<id>.m3u8` se hace bajo el lock de
    /// operaciones y el registro se publica en `live` recién cuando el archivo
    /// quedó escrito; si la escritura falla no se publica (la URL responde 404)
    /// y los restos quedan registrados para el apagado verificado.
    pub fn register(&self, urls: &[String]) -> ManifestRegistration {
        let content = build_flac_m3u8(urls);
        let _ops = self.lock_ops();
        let id = {
            let mut state = self.lock_state();
            let id = state.next_id;
            state.next_id += 1;
            id
        };
        let url = format!("http://127.0.0.1:{}/{id}.m3u8", self.shared.port);
        match self.write_manifest_file(id, &content) {
            Ok(()) => {
                #[cfg(test)]
                {
                    let delay = self.shared.register_delay_ms.load(Ordering::Relaxed);
                    if delay > 0 {
                        std::thread::sleep(Duration::from_millis(delay));
                    }
                }
                self.lock_state().live.insert(id, content);
            }
            Err(err) => {
                tracing::warn!("{err}");
                self.lock_state().pending_deletions.insert(id);
            }
        }
        ManifestRegistration { id, url }
    }

    /// Escribe el manifiesto final de forma atómica (`<id>.m3u8.tmp` →
    /// `<id>.m3u8`). El staging lo borra `atomic_write`; si algo quedara, lo
    /// recoge `delete_registration_file`/`cleanup_checked`.
    fn write_manifest_file(&self, registration_id: u64, content: &str) -> Result<(), String> {
        let path = self.manifest_path(registration_id);
        #[cfg(test)]
        if self.shared.fail_next_write.swap(false, Ordering::SeqCst) {
            // Simula un fallo de atomic_write que deja el staging `.m3u8.tmp`.
            let _ = std::fs::write(self.staging_path(registration_id), content.as_bytes());
            return Err(format!(
                "fallo simulado al escribir el manifiesto {}",
                path.display()
            ));
        }
        crate::config::atomic_write(&path, content.as_bytes()).map_err(|err| {
            format!(
                "no se pudo escribir el manifiesto {}: {err:#}",
                path.display()
            )
        })
    }

    /// Da de baja un registro (vivo, lingering o pendiente): la URL deja de
    /// servirse (404) de inmediato y se borra su archivo final y su staging. Si
    /// el borrado falla, el archivo queda en la lista de pendientes (la URL ya
    /// está revocada) y se devuelve el error; se reintenta en la próxima baja
    /// o en el apagado verificado. Idempotente.
    pub fn unregister(&self, registration_id: u64) -> Result<(), String> {
        let _ops = self.lock_ops();
        {
            let mut state = self.lock_state();
            let was_live = state.live.remove(&registration_id).is_some();
            let was_lingering = state.lingering.remove(&registration_id).is_some();
            let was_pending = state.pending_deletions.contains(&registration_id);
            if !was_live && !was_lingering && !was_pending {
                return Ok(());
            }
        }
        self.delete_registration_file(registration_id)
    }

    /// Pasa un registro vivo a `lingering`: la URL se sigue sirviendo y el
    /// archivo sigue en disco, pero deja de contar como registro activo de la
    /// cola. Devuelve `false` si el registro no estaba vivo.
    pub fn linger(&self, registration_id: u64) -> bool {
        let _ops = self.lock_ops();
        let mut state = self.lock_state();
        match state.live.remove(&registration_id) {
            Some(content) => {
                state.lingering.insert(registration_id, content);
                true
            }
            None => false,
        }
    }

    /// Vuelve a marcar como vivo un registro que estaba en `lingering` (p. ej.
    /// mpv promovió a actual la entrada siguiente que se había retirado de la
    /// cola). Devuelve `false` si no estaba en `lingering`.
    pub fn revive(&self, registration_id: u64) -> bool {
        let _ops = self.lock_ops();
        let mut state = self.lock_state();
        match state.lingering.remove(&registration_id) {
            Some(content) => {
                state.live.insert(registration_id, content);
                true
            }
            None => false,
        }
    }

    /// Olvida todos los manifiestos (vivos, lingering y pendientes: las
    /// peticiones posteriores reciben 404) y borra sus archivos, logueando si
    /// algo no se pudo borrar. El listener sigue vivo hasta que se suelta el
    /// `ManifestServer`.
    pub fn cleanup(&self) {
        if let Err(err) = self.cleanup_checked() {
            tracing::warn!("{err}");
        }
    }

    /// Como [`cleanup`](Self::cleanup) pero devuelve el error si algún archivo
    /// (vivo, lingering, staging o pendiente) no se pudo eliminar, o si la
    /// carpeta propia del worker quedó con restos y no se pudo retirar. Los
    /// pendientes se reintentan y quedan retenidos para el próximo intento.
    pub fn cleanup_checked(&self) -> Result<(), String> {
        let _ops = self.lock_ops();
        let to_delete: BTreeSet<u64> = {
            let mut state = self.lock_state();
            // Todas las URLs (vivas y lingering) quedan revocadas ya.
            let live_ids: Vec<u64> = state.live.drain().map(|(id, _)| id).collect();
            let lingering_ids: Vec<u64> = state.lingering.drain().map(|(id, _)| id).collect();
            state.pending_deletions.extend(live_ids);
            state.pending_deletions.extend(lingering_ids);
            state.pending_deletions.iter().copied().collect()
        };

        let mut errors = Vec::new();
        for id in to_delete {
            if let Err(err) = self.delete_registration_file(id) {
                errors.push(err);
            }
        }

        let fully_clean = {
            let state = self.lock_state();
            state.live.is_empty()
                && state.lingering.is_empty()
                && state.pending_deletions.is_empty()
        };
        if fully_clean {
            // El directorio propio de este worker debe quedar vacío: si no se
            // puede retirar (quedaron restos ajenos/staging), se informa como
            // error de limpieza en vez de devolver Ok.
            match std::fs::remove_dir(&self.shared.scope_dir) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => errors.push(format!(
                    "no se pudo borrar la carpeta de manifiestos {}: {err}",
                    self.shared.scope_dir.display()
                )),
            }
        }

        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }

    #[allow(dead_code)] // Parte de la interfaz pública; la usan los tests y el worker de la UI.
    pub fn port(&self) -> u16 {
        self.shared.port
    }

    /// Directorio propio de este servidor (`<cache_dir>/manifests/<scope_id>`).
    #[allow(dead_code)] // Seam de tests.
    pub(crate) fn scope_dir(&self) -> &Path {
        &self.shared.scope_dir
    }

    #[cfg(test)]
    pub(crate) fn set_register_delay(&self, delay: Option<Duration>) {
        self.shared.register_delay_ms.store(
            delay.map(|value| value.as_millis() as u64).unwrap_or(0),
            Ordering::Relaxed,
        );
    }

    #[cfg(test)]
    pub(crate) fn fail_next_write(&self) {
        self.shared.fail_next_write.store(true, Ordering::SeqCst);
    }

    fn manifest_path(&self, registration_id: u64) -> PathBuf {
        self.shared
            .scope_dir
            .join(format!("{registration_id}.m3u8"))
    }

    fn staging_path(&self, registration_id: u64) -> PathBuf {
        self.shared
            .scope_dir
            .join(format!("{registration_id}.m3u8.tmp"))
    }

    /// Intenta borrar el archivo final y el staging `.tmp` de un registro; si
    /// algo falla lo deja en `pending_deletions` (la URL ya no se sirve) y
    /// devuelve el error. El llamador debe tener tomado `ops`.
    fn delete_registration_file(&self, registration_id: u64) -> Result<(), String> {
        let mut errors = Vec::new();
        for path in [
            self.manifest_path(registration_id),
            self.staging_path(registration_id),
        ] {
            if let Err(err) = remove_manifest_file(&path) {
                errors.push(err);
            }
        }
        let mut state = self.lock_state();
        if errors.is_empty() {
            state.pending_deletions.remove(&registration_id);
            Ok(())
        } else {
            state.pending_deletions.insert(registration_id);
            Err(errors.join("; "))
        }
    }
}

impl Drop for ManifestServer {
    fn drop(&mut self) {
        self.cleanup();
        if let Some(task) = self
            .task
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            task.abort();
        }
    }
}

fn remove_manifest_file(path: &Path) -> Result<(), String> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(format!(
            "no se pudo borrar el manifiesto {}: {err}",
            path.display()
        )),
    }
}

async fn accept_loop(listener: TcpListener, shared: Arc<Shared>) {
    loop {
        match listener.accept().await {
            Ok((stream, _peer)) => {
                let shared = Arc::clone(&shared);
                tokio::spawn(async move {
                    serve_connection(stream, shared).await;
                });
            }
            Err(err) => {
                tracing::debug!("error aceptando conexión del servidor de manifiestos: {err}");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
    }
}

async fn serve_connection(mut stream: TcpStream, shared: Arc<Shared>) {
    let _ = tokio::time::timeout(REQUEST_READ_TIMEOUT, async {
        if let Some(request_head) = read_request_head(&mut stream).await {
            let response = build_response(&request_head, &shared);
            let _ = stream.write_all(response.as_bytes()).await;
            let _ = stream.shutdown().await;
        }
    })
    .await;
}

async fn read_request_head(stream: &mut TcpStream) -> Option<String> {
    let mut buf = Vec::with_capacity(512);
    let mut chunk = [0u8; 512];
    loop {
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..read]);
        if buf.windows(4).any(|window| window == b"\r\n\r\n") || buf.len() >= MAX_REQUEST_HEAD {
            break;
        }
    }
    if buf.is_empty() {
        return None;
    }
    Some(String::from_utf8_lossy(&buf).into_owned())
}

fn build_response(request_head: &str, shared: &Shared) -> String {
    let request_line = request_head.lines().next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("");
    let path = target.split('?').next().unwrap_or("");
    let registration_id = if method == "GET" {
        path.strip_prefix('/')
            .and_then(|name| name.strip_suffix(".m3u8"))
            .and_then(|id| id.parse::<u64>().ok())
    } else {
        None
    };
    let body = registration_id.and_then(|id| {
        let state = shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state
            .live
            .get(&id)
            .or_else(|| state.lingering.get(&id))
            .cloned()
    });
    match body {
        Some(content) => format!(
            "HTTP/1.1 200 OK\r\nContent-Type: {M3U8_CONTENT_TYPE}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{content}",
            content.len()
        ),
        None => {
            let message = "not found\n";
            format!(
                "HTTP/1.1 404 Not Found\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{message}",
                message.len()
            )
        }
    }
}

/// URL que se le pasa a mpv: URL directa si el stream tiene un solo archivo;
/// si es FLAC multiparte, registro en el servidor local y devuelvo su URL.
/// (`track_id` se conserva por contrato; el nombre del manifiesto usa un id de
/// registro único por carga.)
pub fn resolve_playable_uri(
    track_id: u64,
    stream: &StreamInfo,
    manifests: &ManifestServer,
) -> String {
    let _ = track_id;
    if stream.urls.len() == 1 {
        stream.urls[0].clone()
    } else {
        manifests.register(&stream.urls).url
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::models::{DeliveredQuality, StreamCodec, StreamInfo, StreamTier};

    fn stream(urls: &[&str], codec: StreamCodec) -> StreamInfo {
        StreamInfo {
            urls: urls.iter().map(|url| (*url).to_owned()).collect(),
            codec,
            tier: StreamTier::Lossless,
            delivered: DeliveredQuality::default(),
        }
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

    fn segments(prefix: &str) -> Vec<String> {
        vec![
            format!("https://cdn.example/{prefix}a.flac"),
            format!("https://cdn.example/{prefix}b.flac"),
        ]
    }

    #[test]
    fn m3u8_contains_all_segments_in_order() {
        let urls = vec![
            "https://cdn.example/part-1.flac".to_owned(),
            "https://cdn.example/part-2.flac".to_owned(),
            "https://cdn.example/part-3.flac".to_owned(),
        ];
        let playlist = build_flac_m3u8(&urls);
        assert_eq!(
            playlist,
            "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:10\n\
             #EXTINF:10.0,\nhttps://cdn.example/part-1.flac\n\
             #EXTINF:10.0,\nhttps://cdn.example/part-2.flac\n\
             #EXTINF:10.0,\nhttps://cdn.example/part-3.flac\n\
             #EXT-X-ENDLIST\n"
        );

        let mut last = 0;
        for url in &urls {
            let pos = playlist.find(url).expect("segmento presente");
            assert!(pos >= last, "los segmentos deben respetar el orden");
            last = pos;
        }
        assert!(playlist.starts_with("#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:10\n"));
        assert!(playlist.ends_with("#EXT-X-ENDLIST\n"));
        assert_eq!(playlist.matches("#EXTINF:10.0,").count(), urls.len());
        assert_eq!(playlist.matches("#EXT-X-TARGETDURATION:").count(), 1);

        assert_eq!(
            build_flac_m3u8(&[]),
            "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:10\n#EXT-X-ENDLIST\n"
        );
    }

    #[tokio::test]
    async fn manifest_server_serves_registered_playlist_and_404s_unknown() {
        let cache = tempfile::tempdir().unwrap();
        let server = ManifestServer::start(cache.path().to_path_buf()).unwrap();
        assert_ne!(server.port(), 0);
        assert!(
            server
                .scope_dir()
                .starts_with(cache.path().join("manifests"))
        );

        let segments = segments("42");
        let expected = build_flac_m3u8(&segments);
        let registration = server.register(&segments);
        assert_eq!(
            registration.url,
            format!(
                "http://127.0.0.1:{}/{}.m3u8",
                server.port(),
                registration.id
            )
        );

        let manifest_file = server.scope_dir().join(format!("{}.m3u8", registration.id));
        assert_eq!(std::fs::read_to_string(&manifest_file).unwrap(), expected);

        let client = reqwest::Client::new();
        let response = client.get(&registration.url).send().await.unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .expect("content-type presente")
            .to_str()
            .unwrap()
            .to_owned();
        assert_eq!(content_type, "application/vnd.apple.mpegurl");
        assert_eq!(response.text().await.unwrap(), expected);

        for unknown in [
            format!("http://127.0.0.1:{}/99.m3u8", server.port()),
            format!("http://127.0.0.1:{}/no-es-pista", server.port()),
            format!("http://127.0.0.1:{}/", server.port()),
        ] {
            let response = client.get(&unknown).send().await.unwrap();
            assert_eq!(
                response.status(),
                reqwest::StatusCode::NOT_FOUND,
                "debe responder 404 para {unknown}"
            );
        }

        server.cleanup();
        assert!(
            !manifest_file.exists(),
            "cleanup debe borrar los manifiestos creados"
        );
        // El servidor sigue escuchando hasta que se suelta, pero ya sin
        // manifiestos en memoria: responde 404.
        let after_cleanup = reqwest::get(&registration.url).await.unwrap();
        assert_eq!(after_cleanup.status(), reqwest::StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn resolve_playable_uri_uses_direct_url_for_single_and_server_for_multipart() {
        let cache = tempfile::tempdir().unwrap();
        let server = ManifestServer::start(cache.path().to_path_buf()).unwrap();

        let single = stream(&["https://cdn.example/track.flac"], StreamCodec::Flac);
        assert_eq!(
            resolve_playable_uri(7, &single, &server),
            "https://cdn.example/track.flac"
        );

        let multipart = stream(
            &[
                "https://cdn.example/1.flac",
                "https://cdn.example/2.flac",
                "https://cdn.example/3.flac",
            ],
            StreamCodec::Flac,
        );
        let uri = resolve_playable_uri(7, &multipart, &server);
        assert!(uri.starts_with(&format!("http://127.0.0.1:{}/", server.port())));
        assert!(uri.ends_with(".m3u8"));
        let expected = build_flac_m3u8(&multipart.urls);
        let served = reqwest::get(&uri).await.unwrap().text().await.unwrap();
        assert_eq!(served, expected);

        server.cleanup();
        assert_eq!(
            reqwest::get(&uri).await.unwrap().status(),
            reqwest::StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn unregister_removes_manifest_file_and_serves_404() {
        let cache = tempfile::tempdir().unwrap();
        let server = ManifestServer::start(cache.path().to_path_buf()).unwrap();
        let first = server.register(&segments("a"));
        let second = server.register(&segments("b"));
        let file_a = server.scope_dir().join(format!("{}.m3u8", first.id));
        assert!(file_a.is_file());

        assert!(server.unregister(first.id).is_ok());
        assert!(!file_a.exists(), "unregister debe borrar el archivo");
        assert_eq!(
            reqwest::get(&first.url).await.unwrap().status(),
            reqwest::StatusCode::NOT_FOUND
        );
        assert_eq!(
            reqwest::get(&second.url).await.unwrap().status(),
            reqwest::StatusCode::OK
        );
        // Idempotente: dar de baja dos veces no es error.
        assert!(server.unregister(first.id).is_ok());
    }

    #[tokio::test]
    async fn same_playlist_registered_twice_gets_distinct_registrations() {
        let cache = tempfile::tempdir().unwrap();
        let server = ManifestServer::start(cache.path().to_path_buf()).unwrap();
        let urls = segments("same-track");
        let first = server.register(&urls);
        let second = server.register(&urls);
        assert_ne!(first.id, second.id);
        assert_ne!(first.url, second.url);
        let file_first = server.scope_dir().join(format!("{}.m3u8", first.id));
        let file_second = server.scope_dir().join(format!("{}.m3u8", second.id));
        assert!(file_first.is_file() && file_second.is_file());

        // Retirar la primera carga no afecta a la segunda (misma pista).
        assert!(server.unregister(first.id).is_ok());
        assert!(!file_first.exists());
        assert!(file_second.is_file());
        assert_eq!(
            reqwest::get(&first.url).await.unwrap().status(),
            reqwest::StatusCode::NOT_FOUND
        );
        assert_eq!(
            reqwest::get(&second.url).await.unwrap().status(),
            reqwest::StatusCode::OK
        );
    }

    #[tokio::test]
    async fn two_live_manifest_servers_in_same_cache_do_not_interfere() {
        let cache = tempfile::tempdir().unwrap();
        let server_a = ManifestServer::start(cache.path().to_path_buf()).unwrap();
        let server_b = ManifestServer::start(cache.path().to_path_buf()).unwrap();
        assert_ne!(server_a.scope_dir(), server_b.scope_dir());

        let reg_a = server_a.register(&segments("a"));
        let file_a = server_a.scope_dir().join(format!("{}.m3u8", reg_a.id));
        assert!(file_a.is_file());

        // Arrancar/registrar en B no toca los archivos de A.
        let reg_b = server_b.register(&segments("b"));
        let file_b = server_b.scope_dir().join(format!("{}.m3u8", reg_b.id));
        assert!(file_a.is_file());
        assert!(file_b.is_file());
        assert_eq!(
            reqwest::get(&reg_a.url).await.unwrap().status(),
            reqwest::StatusCode::OK
        );
        assert_eq!(
            reqwest::get(&reg_b.url).await.unwrap().status(),
            reqwest::StatusCode::OK
        );

        // El cleanup/apagado de B no borra nada de A.
        drop(server_b);
        assert!(!file_b.exists());
        assert!(file_a.is_file());
        assert_eq!(
            reqwest::get(&reg_a.url).await.unwrap().status(),
            reqwest::StatusCode::OK
        );
    }

    #[cfg(any(windows, unix))]
    #[tokio::test]
    async fn manifest_server_start_ignores_locked_stale_files_from_other_scopes() {
        let cache = tempfile::tempdir().unwrap();
        let stale_dir = cache.path().join("manifests").join("w-otro-worker-caido");
        std::fs::create_dir_all(&stale_dir).unwrap();
        let stale_locked = stale_dir.join("123.m3u8");
        let stale_tmp = stale_dir.join("456.m3u8.tmp");
        let unrelated = stale_dir.join("nota.txt");
        for path in [&stale_locked, &stale_tmp, &unrelated] {
            std::fs::write(path, b"restos").unwrap();
        }
        let lock = lock_file_exclusively(&stale_locked);

        // Un archivo bloqueado de otro scope no impide arrancar ni reproducir multiparte.
        let server = ManifestServer::start(cache.path().to_path_buf()).unwrap();
        let reg = server.register(&segments("nuevo"));
        let file = server.scope_dir().join(format!("{}.m3u8", reg.id));
        assert!(file.is_file());
        assert_eq!(
            reqwest::get(&reg.url).await.unwrap().status(),
            reqwest::StatusCode::OK
        );
        // Los restos de otro worker quedan intactos (v1: sin barrido global).
        assert!(stale_locked.is_file());
        assert!(stale_tmp.is_file());
        assert!(unrelated.is_file());
        drop(lock);
    }

    #[cfg(any(windows, unix))]
    #[tokio::test]
    async fn cleanup_checked_reports_locked_manifest_and_retries_after_unlock() {
        let cache = tempfile::tempdir().unwrap();
        let server = ManifestServer::start(cache.path().to_path_buf()).unwrap();
        assert!(server.cleanup_checked().is_ok(), "sin manifiestos es Ok");
        let registration = server.register(&segments("lock"));
        let file = server.scope_dir().join(format!("{}.m3u8", registration.id));
        assert!(file.is_file());

        // Bloqueado: en Windows un archivo abierto sin FILE_SHARE_DELETE no se
        // puede borrar; en Unix una carpeta sin permiso de escritura tampoco.
        let lock = lock_file_exclusively(&file);
        let error = server
            .cleanup_checked()
            .expect_err("un archivo bloqueado debe reportar error de limpieza");
        assert!(
            error.contains(&format!("{}.m3u8", registration.id)),
            "mensaje poco claro: {error}"
        );
        assert!(file.exists(), "el archivo bloqueado sigue en disco");
        assert_eq!(
            reqwest::get(&registration.url).await.unwrap().status(),
            reqwest::StatusCode::NOT_FOUND,
            "la URL queda revocada aunque el archivo no se haya podido borrar"
        );

        drop(lock);
        assert!(server.cleanup_checked().is_ok());
        assert!(!file.exists());
        assert!(!server.scope_dir().exists(), "el scope vacío se retira");
    }

    #[cfg(any(windows, unix))]
    #[tokio::test]
    async fn failed_unregistration_stays_pending_and_retries_at_cleanup() {
        let cache = tempfile::tempdir().unwrap();
        let server = ManifestServer::start(cache.path().to_path_buf()).unwrap();
        let locked = server.register(&segments("locked"));
        let other = server.register(&segments("other"));
        let locked_file = server.scope_dir().join(format!("{}.m3u8", locked.id));

        let lock = lock_file_exclusively(&locked_file);
        let error = server
            .unregister(locked.id)
            .expect_err("el borrado bloqueado debe informarse");
        assert!(error.contains(&format!("{}.m3u8", locked.id)), "{error}");
        // La URL ya está revocada, pero el archivo queda pendiente de borrado.
        assert_eq!(
            reqwest::get(&locked.url).await.unwrap().status(),
            reqwest::StatusCode::NOT_FOUND
        );
        assert!(locked_file.exists());
        assert_eq!(
            reqwest::get(&other.url).await.unwrap().status(),
            reqwest::StatusCode::OK
        );

        // El apagado reintenta el pendiente; si sigue bloqueado, informa error.
        let error = server
            .cleanup_checked()
            .expect_err("el pendiente bloqueado debe seguir informándose");
        assert!(error.contains(&format!("{}.m3u8", locked.id)), "{error}");
        assert!(locked_file.exists());

        // Al soltar el lock, el siguiente intento borra el pendiente y el scope.
        drop(lock);
        assert!(server.cleanup_checked().is_ok());
        assert!(!locked_file.exists());
        assert!(!server.scope_dir().exists());
    }

    #[tokio::test]
    async fn linger_and_revive_keep_url_served_until_unregistered_or_cleaned() {
        let cache = tempfile::tempdir().unwrap();
        let server = ManifestServer::start(cache.path().to_path_buf()).unwrap();
        let first = server.register(&segments("linger-a"));
        let second = server.register(&segments("linger-b"));
        let first_file = server.scope_dir().join(format!("{}.m3u8", first.id));
        let second_file = server.scope_dir().join(format!("{}.m3u8", second.id));

        // Pasar a lingering mantiene URL 200 y archivo en disco.
        assert!(server.linger(first.id));
        assert!(first_file.is_file());
        assert_eq!(
            reqwest::get(&first.url).await.unwrap().status(),
            reqwest::StatusCode::OK
        );
        // No se puede pasar a lingering dos veces (ya no está vivo).
        assert!(!server.linger(first.id));

        // Revive lo devuelve a live; linger + unregister lo revoca y borra.
        assert!(server.revive(first.id));
        assert!(!server.revive(first.id));
        assert!(server.linger(first.id));
        assert!(server.unregister(first.id).is_ok());
        assert!(!first_file.exists());
        assert_eq!(
            reqwest::get(&first.url).await.unwrap().status(),
            reqwest::StatusCode::NOT_FOUND
        );

        // cleanup_checked drena también los lingering.
        assert!(server.linger(second.id));
        assert!(second_file.is_file());
        assert!(server.cleanup_checked().is_ok());
        assert!(!second_file.exists());
        assert!(!server.scope_dir().exists());
        assert_eq!(
            reqwest::get(&second.url).await.unwrap().status(),
            reqwest::StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn register_write_failure_does_not_publish_url_and_cleans_staging() {
        let cache = tempfile::tempdir().unwrap();
        let server = ManifestServer::start(cache.path().to_path_buf()).unwrap();
        server.fail_next_write();
        let registration = server.register(&segments("fallo"));
        // La escritura falló: la URL no se publica (404) y el archivo final no existe.
        assert_eq!(
            reqwest::get(&registration.url).await.unwrap().status(),
            reqwest::StatusCode::NOT_FOUND
        );
        let final_file = server.scope_dir().join(format!("{}.m3u8", registration.id));
        let staging_file = server
            .scope_dir()
            .join(format!("{}.m3u8.tmp", registration.id));
        assert!(!final_file.exists());
        // El hook dejó un staging `.tmp` simulado; cleanup_checked lo borra y retira el scope.
        assert!(staging_file.is_file());
        assert!(server.cleanup_checked().is_ok());
        assert!(!staging_file.exists());
        assert!(!server.scope_dir().exists());
    }

    #[tokio::test]
    async fn cleanup_checked_reports_leftover_scope_dir_files() {
        let cache = tempfile::tempdir().unwrap();
        let server = ManifestServer::start(cache.path().to_path_buf()).unwrap();
        let stray = server.scope_dir().join("huerfano.m3u8.tmp");
        std::fs::write(&stray, b"resto").unwrap();

        // Sin registros vivos pero con un resto en el scope: no puede reportar Ok.
        let error = server
            .cleanup_checked()
            .expect_err("un scope no vacío debe reportarse como error de limpieza");
        assert!(
            error.contains("carpeta de manifiestos"),
            "mensaje poco claro: {error}"
        );
        assert!(stray.is_file());

        std::fs::remove_file(&stray).unwrap();
        assert!(server.cleanup_checked().is_ok());
        assert!(!server.scope_dir().exists());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn register_serializes_with_cleanup_checked() {
        let cache = tempfile::tempdir().unwrap();
        let server = Arc::new(ManifestServer::start(cache.path().to_path_buf()).unwrap());
        server.set_register_delay(Some(Duration::from_millis(250)));

        let registering = {
            let server = Arc::clone(&server);
            std::thread::spawn(move || server.register(&segments("serial")))
        };
        // Esperar a que el registro esté en curso (retraso entre escribir y publicar).
        std::thread::sleep(Duration::from_millis(60));
        let cleanup_started = std::time::Instant::now();
        let cleanup_result = server.cleanup_checked();
        let waited = cleanup_started.elapsed();
        let registration = registering.join().unwrap();
        server.set_register_delay(None);

        // cleanup_checked esperó al lock de operaciones hasta que el registro
        // terminó de publicarse, y luego lo revocó y borró: nunca queda una URL
        // publicada después del cleanup ni un archivo huérfano.
        assert!(
            waited >= Duration::from_millis(140),
            "cleanup_checked debe serializarse con register (esperó {waited:?})"
        );
        assert!(cleanup_result.is_ok(), "{cleanup_result:?}");
        assert_eq!(
            reqwest::get(&registration.url).await.unwrap().status(),
            reqwest::StatusCode::NOT_FOUND
        );
        assert!(!server.scope_dir().exists());
    }
}
