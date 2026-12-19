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
//! Nota (v1, parkeado): no hay reconciliación global de directorios de otros
//! workers; los restos de una ejecución caída (`manifests/w-.../`) pueden
//! quedar en disco hasta limpieza manual o del sistema. Tampoco se asume nada
//! sobre la duración real de los segmentos BTS: se declaran 10.0 s fijos
//! (contrato del brief) y mpv deriva la duración real del FLAC.

use std::collections::{BTreeSet, HashMap};
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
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
    /// Registros vivos servidos por HTTP: `registration_id` → contenido.
    live: HashMap<u64, String>,
    /// Registros cuya URL ya se revocó pero cuyo archivo no se pudo borrar; se
    /// reintenta el borrado en `unregister`/`cleanup_checked` y, si sigue
    /// fallando, se informa en el resultado del apagado.
    pending_deletions: BTreeSet<u64>,
    next_id: u64,
}

struct Shared {
    state: Mutex<ManifestState>,
    scope_dir: PathBuf,
    port: u16,
    #[cfg(test)]
    unregister_delay_ms: AtomicU64,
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
                pending_deletions: BTreeSet::new(),
                next_id: 1,
            }),
            scope_dir,
            port,
            #[cfg(test)]
            unregister_delay_ms: AtomicU64::new(0),
        });
        let task = tokio::spawn(accept_loop(listener, Arc::clone(&shared)));
        Ok(Self {
            shared,
            task: Mutex::new(Some(task)),
        })
    }

    /// Registra una playlist multiparte en un registro nuevo (id único por
    /// llamada): escribe `<scope_dir>/<id>.m3u8`, la guarda en memoria y
    /// devuelve el id y la URL local para mpv.
    pub fn register(&self, urls: &[String]) -> ManifestRegistration {
        let content = build_flac_m3u8(urls);
        let id = {
            let mut state = self
                .shared
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let id = state.next_id;
            state.next_id += 1;
            state.live.insert(id, content.clone());
            id
        };
        let path = self.manifest_path(id);
        if let Err(err) = crate::config::atomic_write(&path, content.as_bytes()) {
            tracing::warn!(
                "no se pudo escribir el manifiesto {}: {err:#}",
                path.display()
            );
        }
        ManifestRegistration {
            id,
            url: format!("http://127.0.0.1:{}/{id}.m3u8", self.shared.port),
        }
    }

    /// Da de baja un registro: la URL deja de servirse (404) de inmediato y se
    /// borra `<scope_dir>/<id>.m3u8`. Si el borrado falla, el archivo queda en
    /// una lista de borrados pendientes (la URL ya está revocada) y se
    /// devuelve el error; se reintenta en la próxima baja o en el apagado.
    pub fn unregister(&self, registration_id: u64) -> Result<(), String> {
        #[cfg(test)]
        {
            let delay = self.shared.unregister_delay_ms.load(Ordering::Relaxed);
            if delay > 0 {
                std::thread::sleep(Duration::from_millis(delay));
            }
        }
        {
            let mut state = self
                .shared
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let was_live = state.live.remove(&registration_id).is_some();
            let was_pending = state.pending_deletions.contains(&registration_id);
            if !was_live && !was_pending {
                return Ok(());
            }
        }
        self.delete_registration_file(registration_id)
    }

    /// Olvida los manifiestos registrados (las peticiones posteriores reciben
    /// 404) y borra los archivos creados por este servidor, logueando si algo
    /// no se pudo borrar. El listener sigue vivo hasta que se suelta el
    /// `ManifestServer`.
    pub fn cleanup(&self) {
        if let Err(err) = self.cleanup_checked() {
            tracing::warn!("{err}");
        }
    }

    /// Como [`cleanup`](Self::cleanup) pero devuelve el error si algún archivo
    /// (vivo o pendiente de borrado) no se pudo eliminar; los pendientes se
    /// reintentan y quedan retenidos para el próximo intento.
    pub fn cleanup_checked(&self) -> Result<(), String> {
        let to_delete: BTreeSet<u64> = {
            let mut state = self
                .shared
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            // Todas las URLs vivas quedan revocadas ya.
            let live_ids: Vec<u64> = state.live.drain().map(|(id, _)| id).collect();
            state.pending_deletions.extend(live_ids);
            state.pending_deletions.iter().copied().collect()
        };

        let mut errors = Vec::new();
        for id in to_delete {
            if let Err(err) = self.delete_registration_file(id) {
                errors.push(err);
            }
        }

        let fully_clean = {
            let state = self
                .shared
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.live.is_empty() && state.pending_deletions.is_empty()
        };
        if fully_clean {
            // El directorio propio de este worker quedó vacío: se retira. Si
            // otro archivo ajeno lo ocupara, remove_dir falla y se ignora.
            if let Err(err) = std::fs::remove_dir(&self.shared.scope_dir)
                && err.kind() != std::io::ErrorKind::NotFound
            {
                tracing::debug!(
                    "no se pudo borrar la carpeta de manifiestos {}: {err}",
                    self.shared.scope_dir.display()
                );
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
    pub(crate) fn set_unregister_delay(&self, delay: Option<Duration>) {
        self.shared.unregister_delay_ms.store(
            delay.map(|value| value.as_millis() as u64).unwrap_or(0),
            Ordering::Relaxed,
        );
    }

    fn manifest_path(&self, registration_id: u64) -> PathBuf {
        self.shared
            .scope_dir
            .join(format!("{registration_id}.m3u8"))
    }

    /// Intenta borrar el archivo de un registro; si falla lo deja en
    /// `pending_deletions` (la URL ya no se sirve) y devuelve el error.
    fn delete_registration_file(&self, registration_id: u64) -> Result<(), String> {
        let path = self.manifest_path(registration_id);
        match remove_manifest_file(&path) {
            Ok(()) => {
                self.shared
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .pending_deletions
                    .remove(&registration_id);
                Ok(())
            }
            Err(err) => {
                self.shared
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .pending_deletions
                    .insert(registration_id);
                Err(err)
            }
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
        shared
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .live
            .get(&id)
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

    #[cfg(windows)]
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

    #[cfg(windows)]
    #[tokio::test]
    async fn cleanup_checked_reports_locked_manifest_and_retries_after_unlock() {
        let cache = tempfile::tempdir().unwrap();
        let server = ManifestServer::start(cache.path().to_path_buf()).unwrap();
        assert!(server.cleanup_checked().is_ok(), "sin manifiestos es Ok");
        let registration = server.register(&segments("lock"));
        let file = server.scope_dir().join(format!("{}.m3u8", registration.id));
        assert!(file.is_file());

        // En Windows un archivo abierto sin FILE_SHARE_DELETE no se puede borrar.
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

    #[cfg(windows)]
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
}
