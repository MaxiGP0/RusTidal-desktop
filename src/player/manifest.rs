//! Servidor local de manifiestos HLS para FLAC multiparte.
//!
//! TIDAL entrega el FLAC lossless en segmentos consecutivos; mpv los reproduce
//! sin cortes si recibe una playlist HLS (`m3u8`) que liste todas las URLs en
//! orden. Este módulo arma esa playlist, guarda una copia en
//! `<cache_dir>/manifests/<track_id>.m3u8` y la sirve en un puerto efímero de
//! loopback para que mpv la descargue sin salir de localhost.
//!
//! Modelo de amenaza: el servidor escucha sólo en `127.0.0.1` y no usa token
//! (un solo usuario local). Los manifiestos se retiran apenas dejan de ser
//! necesarios (`unregister`/`cleanup`) para no exponer URLs de segmentos más
//! tiempo del necesario.
//!
//! Instancias (v1): se asume una sola instancia activa de la app por usuario.
//! Los archivos `<track_id>.m3u8` no llevan el PID en el nombre, así que dos
//! instancias concurrentes que compartan `cache_dir` podrían pisarse o
//! borrarse los manifiestos entre sí; al arrancar, [`ManifestServer::start`]
//! reconcilia el directorio borrando `.m3u8`/`.m3u8.tmp` huérfanos de
//! ejecuciones anteriores.

use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

use crate::api::models::StreamInfo;

const SEGMENT_DURATION: &str = "10.0";
const M3U8_CONTENT_TYPE: &str = "application/vnd.apple.mpegurl";
const MAX_REQUEST_HEAD: usize = 8 * 1024;
const REQUEST_READ_TIMEOUT: Duration = Duration::from_secs(5);

/// Playlist HLS que concatena los segmentos FLAC en orden.
pub fn build_flac_m3u8(segment_urls: &[String]) -> String {
    let mut playlist = String::from("#EXTM3U\n#EXT-X-VERSION:3\n");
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

struct Shared {
    manifests: Mutex<HashMap<u64, String>>,
    dir: PathBuf,
    port: u16,
}

/// Servidor HTTP mínimo en `127.0.0.1:<puerto efímero>` que sirve
/// `GET /{track_id}.m3u8` para los manifiestos registrados.
pub struct ManifestServer {
    shared: Arc<Shared>,
    task: Mutex<Option<JoinHandle<()>>>,
}

impl ManifestServer {
    /// Reconcilia restos de ejecuciones anteriores, bindea el listener en
    /// loopback y lanza la tarea de aceptación en el runtime tokio actual
    /// (debe llamarse dentro de un runtime).
    pub fn start(cache_dir: PathBuf) -> anyhow::Result<Self> {
        let dir = cache_dir.join("manifests");
        reconcile_manifests_dir(&dir)?;
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        listener.set_nonblocking(true)?;
        let port = listener.local_addr()?.port();
        let listener = TcpListener::from_std(listener)?;
        let shared = Arc::new(Shared {
            manifests: Mutex::new(HashMap::new()),
            dir,
            port,
        });
        let task = tokio::spawn(accept_loop(listener, Arc::clone(&shared)));
        Ok(Self {
            shared,
            task: Mutex::new(Some(task)),
        })
    }

    /// Registra la playlist de `track_id`: la escribe en
    /// `<cache_dir>/manifests/<track_id>.m3u8`, la guarda en memoria y devuelve
    /// la URL local para mpv.
    pub fn register(&self, track_id: u64, urls: &[String]) -> String {
        let content = build_flac_m3u8(urls);
        let path = self.manifest_path(track_id);
        if let Err(err) = crate::config::atomic_write(&path, content.as_bytes()) {
            tracing::warn!(
                "no se pudo escribir el manifiesto {}: {err:#}",
                path.display()
            );
        }
        self.shared
            .manifests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(track_id, content);
        format!("http://127.0.0.1:{}/{track_id}.m3u8", self.shared.port)
    }

    /// Da de baja un manifiesto: deja de servirse (404), lo quita del mapa y
    /// borra `<cache_dir>/manifests/<track_id>.m3u8`. Idempotente.
    pub fn unregister(&self, track_id: u64) -> Result<(), String> {
        let removed = self
            .shared
            .manifests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&track_id);
        if removed.is_none() {
            return Ok(());
        }
        remove_manifest_file(&self.manifest_path(track_id))
    }

    /// Olvida los manifiestos registrados (las peticiones posteriores reciben
    /// 404) y borra los archivos creados por este servidor. El listener sigue
    /// vivo hasta que se suelta el `ManifestServer`.
    pub fn cleanup(&self) {
        if let Err(err) = self.cleanup_checked() {
            tracing::warn!("{err}");
        }
    }

    /// Como [`cleanup`](Self::cleanup) pero devuelve el error si algún archivo
    /// no se pudo borrar (esos manifiestos quedan registrados para reintentar).
    pub fn cleanup_checked(&self) -> Result<(), String> {
        let ids: Vec<u64> = self
            .shared
            .manifests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .keys()
            .copied()
            .collect();
        let mut errors = Vec::new();
        for track_id in ids {
            match remove_manifest_file(&self.manifest_path(track_id)) {
                Ok(()) => {
                    self.shared
                        .manifests
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .remove(&track_id);
                }
                Err(err) => errors.push(err),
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

    fn manifest_path(&self, track_id: u64) -> PathBuf {
        self.shared.dir.join(format!("{track_id}.m3u8"))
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

/// Borra `.m3u8` y `.m3u8.tmp` que hayan quedado en `dir` de una ejecución
/// anterior caída (los manifiestos no sobreviven al proceso). No toca otros
/// archivos ni directorios.
fn reconcile_manifests_dir(dir: &Path) -> anyhow::Result<()> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => {
            return Err(anyhow::anyhow!(
                "no se pudo leer la carpeta de manifiestos {}: {err}",
                dir.display()
            ));
        }
    };
    for entry in entries {
        let entry = entry.map_err(|err| {
            anyhow::anyhow!(
                "no se pudo leer una entrada de la carpeta de manifiestos {}: {err}",
                dir.display()
            )
        })?;
        let file_name = entry.file_name();
        let name = file_name.to_string_lossy();
        if !(name.ends_with(".m3u8") || name.ends_with(".m3u8.tmp")) {
            continue;
        }
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(anyhow::anyhow!(
                    "no se pudo borrar el manifiesto huérfano {}: {err}",
                    path.display()
                ));
            }
        }
    }
    Ok(())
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
    let track_id = if method == "GET" {
        path.strip_prefix('/')
            .and_then(|name| name.strip_suffix(".m3u8"))
            .and_then(|id| id.parse::<u64>().ok())
    } else {
        None
    };
    let body = track_id.and_then(|id| {
        shared
            .manifests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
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
pub fn resolve_playable_uri(
    track_id: u64,
    stream: &StreamInfo,
    manifests: &ManifestServer,
) -> String {
    if stream.urls.len() == 1 {
        stream.urls[0].clone()
    } else {
        manifests.register(track_id, &stream.urls)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::models::{DeliveredQuality, StreamCodec, StreamInfo, StreamTier};
    use std::path::Path;

    fn stream(urls: &[&str], codec: StreamCodec) -> StreamInfo {
        StreamInfo {
            urls: urls.iter().map(|url| (*url).to_owned()).collect(),
            codec,
            tier: StreamTier::Lossless,
            delivered: DeliveredQuality::default(),
        }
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
            "#EXTM3U\n#EXT-X-VERSION:3\n\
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
        assert!(playlist.starts_with("#EXTM3U\n#EXT-X-VERSION:3\n"));
        assert!(playlist.ends_with("#EXT-X-ENDLIST\n"));
        assert_eq!(playlist.matches("#EXTINF:10.0,").count(), urls.len());

        assert_eq!(
            build_flac_m3u8(&[]),
            "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-ENDLIST\n"
        );
    }

    #[tokio::test]
    async fn manifest_server_serves_registered_playlist_and_404s_unknown() {
        let cache = tempfile::tempdir().unwrap();
        let server = ManifestServer::start(cache.path().to_path_buf()).unwrap();
        assert_ne!(server.port(), 0);

        let segments = vec![
            "https://cdn.example/a.flac".to_owned(),
            "https://cdn.example/b.flac".to_owned(),
        ];
        let expected = build_flac_m3u8(&segments);
        let url = server.register(42, &segments);
        assert_eq!(url, format!("http://127.0.0.1:{}/42.m3u8", server.port()));

        let manifest_file = cache.path().join("manifests").join("42.m3u8");
        assert_eq!(std::fs::read_to_string(&manifest_file).unwrap(), expected);

        let client = reqwest::Client::new();
        let response = client.get(&url).send().await.unwrap();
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
        let after_cleanup = reqwest::get(&url).await.unwrap();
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
        assert_eq!(uri, format!("http://127.0.0.1:{}/7.m3u8", server.port()));
        let expected = build_flac_m3u8(&multipart.urls);
        let manifest_file = cache.path().join("manifests").join("7.m3u8");
        assert_eq!(std::fs::read_to_string(&manifest_file).unwrap(), expected);
        let served = reqwest::get(&uri).await.unwrap().text().await.unwrap();
        assert_eq!(served, expected);

        server.cleanup();
        assert!(!Path::new(&manifest_file).exists());
    }

    #[tokio::test]
    async fn unregister_removes_manifest_file_and_serves_404() {
        let cache = tempfile::tempdir().unwrap();
        let server = ManifestServer::start(cache.path().to_path_buf()).unwrap();
        let url_a = server.register(1, &["https://cdn.example/a.flac".to_owned()]);
        let url_b = server.register(2, &["https://cdn.example/b.flac".to_owned()]);
        let file_a = cache.path().join("manifests").join("1.m3u8");
        assert!(file_a.is_file());

        assert!(server.unregister(1).is_ok());
        assert!(!file_a.exists(), "unregister debe borrar el archivo");
        assert_eq!(
            reqwest::get(&url_a).await.unwrap().status(),
            reqwest::StatusCode::NOT_FOUND
        );
        assert_eq!(
            reqwest::get(&url_b).await.unwrap().status(),
            reqwest::StatusCode::OK
        );
        // Idempotente: dar de baja dos veces no es error.
        assert!(server.unregister(1).is_ok());
    }

    #[tokio::test]
    async fn manifest_server_start_reconciles_stale_manifests() {
        let cache = tempfile::tempdir().unwrap();
        let manifests_dir = cache.path().join("manifests");
        std::fs::create_dir_all(&manifests_dir).unwrap();
        let stale = manifests_dir.join("123.m3u8");
        let stale_tmp = manifests_dir.join("456.m3u8.tmp");
        let unrelated = manifests_dir.join("nota.txt");
        let elsewhere = cache.path().join("789.m3u8");
        for path in [&stale, &stale_tmp, &unrelated, &elsewhere] {
            std::fs::write(path, b"restos").unwrap();
        }

        let server = ManifestServer::start(cache.path().to_path_buf()).unwrap();
        assert!(
            !stale.exists(),
            "debe borrar .m3u8 huérfanos de ejecuciones previas"
        );
        assert!(!stale_tmp.exists(), "debe borrar .m3u8.tmp huérfanos");
        assert!(unrelated.exists(), "no debe tocar archivos ajenos");
        assert!(
            elsewhere.exists(),
            "no debe tocar archivos fuera de manifests/"
        );
        assert_eq!(
            reqwest::get(format!("http://127.0.0.1:{}/123.m3u8", server.port()))
                .await
                .unwrap()
                .status(),
            reqwest::StatusCode::NOT_FOUND
        );
        drop(server);
        assert!(unrelated.exists());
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
    #[tokio::test]
    async fn cleanup_checked_reports_locked_manifest_and_retries_after_unlock() {
        let cache = tempfile::tempdir().unwrap();
        let server = ManifestServer::start(cache.path().to_path_buf()).unwrap();
        assert!(server.cleanup_checked().is_ok(), "sin manifiestos es Ok");
        server.register(5, &["https://cdn.example/a.flac".to_owned()]);
        let file = cache.path().join("manifests").join("5.m3u8");
        assert!(file.is_file());

        // En Windows un archivo abierto sin FILE_SHARE_DELETE no se puede borrar.
        let lock = lock_file_exclusively(&file);
        let error = server
            .cleanup_checked()
            .expect_err("un archivo bloqueado debe reportar error de limpieza");
        assert!(error.contains("5.m3u8"), "mensaje poco claro: {error}");
        assert!(file.exists(), "el archivo bloqueado sigue en disco");
        assert_eq!(
            reqwest::get(format!("http://127.0.0.1:{}/5.m3u8", server.port()))
                .await
                .unwrap()
                .status(),
            reqwest::StatusCode::OK,
            "si no se pudo borrar, sigue registrado para reintentar"
        );

        drop(lock);
        assert!(server.cleanup_checked().is_ok());
        assert!(!file.exists());
    }
}
