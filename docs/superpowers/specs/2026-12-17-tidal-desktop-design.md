# Tidal Desktop en Rust — Diseño

- Fecha: 2026-12-17
- Estado: borrador para aprobación
- Proyecto: `tidal-desktop`

## 1. Intención y por qué

App de escritorio nativa para Windows que reproduce Tidal «como la app oficial, pero reescrita en Rust»: una sola ventana, interfaz propia, rápida y de bajo consumo. El usuario tiene plan **TIDAL** (lossless 16‑bit/44.1 kHz) y quiere todo lo hablado: login con su cuenta, biblioteca, búsqueda, reproducción lossless con cola y controles, letras, favoritos y playlists editables, y descargas offline.

El disparador fue Riptide (TUI en Rust que solo corre en Linux/macOS). Su código (GPL‑3.0) sirve como referencia verificada de la API de Tidal: flujo de autenticación, endpoints de catálogo v2, playback info v1 y letras. Nuestro proyecto adapta ese conocimiento a una app de escritorio real.

## 2. Objetivos, no‑objetivos y anti‑objetivos

### Objetivos (v1)
- App de escritorio Windows 10/11 x64, ventana nativa, UI 100 % Rust (egui/eframe, sin webview).
- Login con Tidal mediante código de dispositivo en el navegador; logout; renovación automática de sesión; resumen de cuenta.
- Inicio con mixes de Tidal (Daily, Discovery, New Releases).
- Búsqueda de tracks, álbumes, artistas y playlists con paginación.
- Biblioteca: tracks/álbumes/artistas favoritos, playlists propias y guardadas; orden y filtro; toggles de favorito/seguir.
- Vistas de detalle: álbum, artista (bio, top tracks, álbumes/EPs/singles), playlist y mix.
- Reproducción lossless FLAC 16/44.1 (fallback AAC 320), gapless, precarga, cola completa (reproducir, siguiente, añadir, mover, quitar, saltar), shuffle, repeat off/cola/pista, seek, volumen, mute, radio de track y de artista.
- Barra de reproducción con portada, metadatos, badge de calidad; panel derecho con Cola y Letras (sincronizadas cuando existan).
- Edición de playlists: crear, renombrar, borrar, añadir/quitar/mover tracks; guardar/quitar playlists de otros; selector «Añadir a playlist».
- Descargas offline a disco (FLAC lossless preferente, AAC de fallback), progreso/cancelación, vista Descargas, reproducción offline, borrar descarga, carpeta configurable, portada y tags incrustados.
- Controles multimedia de Windows (SMTC): teclas multimedia y overlay de «Ahora suena» con metadatos y portada.
- Persistencia: preferencias, cola/sesión restaurable, caché de portadas en disco, logs; pantalla de Ajustes.
- Estados de carga, vacío y error; toasts; atajos de teclado.
- **UI bilingüe español/inglés**: todos los textos de la interfaz centralizados; selector de idioma en Ajustes que aplica en vivo sin reiniciar y persiste; por defecto sigue el idioma de Windows (`es` → español, cualquier otro → inglés).
- Scripts de toolchain, descarga de mpv y build de release; README con uso, login y limitaciones; tests unitarios.

### No‑objetivos (v1)
- macOS/Linux (la arquitectura aísla lo específico de Windows para poder portar después).
- Hi‑res (login Android de TIDAL Max) y streams >16/44.1; Dolby Atmos/espacial; DASH/CENC/DRM.
- Video, podcasts, Tidal Connect, feed social, conciertos, merchandising, «Para ti» algorítmico más allá de los mixes que da la API.
- Instalador MSI/Inno, firma de código, auto‑update, Microsoft Store.
- Selector de dispositivo de salida, ecualizador, crossfade, ReplayGain, multiventana.
- Multi‑cuenta; idiomas adicionales fuera de español/inglés.
- Tests E2E automatizados contra Tidal (se usa checklist manual).

### Anti‑objetivos
- No usar WebView/Electron/JS para la UI.
- No pedir ni almacenar la contraseña de Tidal (solo OAuth en navegador).
- No incluir circuncisión de DRM ni redistribuir contenido; las descargas son para uso personal.
- No bloquear el hilo de UI con red o disco; no consumir CPU en reposo (repintado dirigido por eventos; sin polling a mpv cuando está pausado/detenido).
- No ocultar que es un cliente no oficial: la dependencia de credenciales privadas de Tidal se documenta en README y Ajustes.

## 3. Restricciones y hechos verificados

- **PC**: Windows 10 19045 x64, usuario estándar sin privilegios de administrador, GPU AMD Radeon integrada (2 GB, driver reciente → OpenGL 2.1+ disponible), ~68 GB libres. Hay Git, Python, Node y `winget`; no hay Rust, mpv, WSL ni VMs.
- **Toolchain sin admin**: Rust estable `x86_64-pc-windows-gnu` vía `rustup-init` (instalación de usuario) + MinGW‑w64 portable (winlibs o MSYS2 en carpeta de usuario) como linker. Winget ofrece `Rustlang.Rust.GNU`, `MSYS2.MSYS2` y `shinchiro.mpv`.
- **Plan TIDAL**: lossless 16‑bit/44.1 kHz. El login por código de dispositivo (cliente «TV») ya entrega FLAC lossless; no hace falta el flujo Android de hi‑res (ese cliente es el único que recibe `HI_RES_LOSSLESS`).
- **Auth (verificado en Riptide)**:
  - `POST https://auth.tidal.com/v1/oauth2/device_authorization` con `client_id` + `scope=r_usr w_usr w_sub`. Respuesta: `deviceCode`, `userCode`, `verificationUriComplete` (https://link.tidal.com/XXXXX), `expiresIn`, `interval`.
  - Poll `POST https://auth.tidal.com/v1/oauth2/token` con **HTTP Basic** (`client_id:client_secret`) y `grant_type=urn:ietf:params:oauth:grant-type:device_code`. Basic auth es obligatorio: el secreto como campo de formulario da un token limitado a AAC.
  - Refresh: mismo endpoint con `grant_type=refresh_token` + Basic auth. Access token dura ~4 h.
  - `GET https://api.tidal.com/v1/sessions` (Bearer) → `sessionId`, `userId`, `countryCode`.
  - Credenciales de cliente embebidas: las mismas públicas que usan Riptide/tiddl (`client_id` TV, no son secreto del usuario). Se permiten overrides en config.
- **Streaming (verificado en Riptide)**: `GET https://api.tidal.com/v1/tracks/{id}/playbackinfopostpaywall` con `countryCode`, `audioquality=LOSSLESS|HIGH`, `playbackmode=STREAM`, `assetpresentation=FULL`, `immersiveaudio=false`, `sessionId`. Respuesta con `manifest` base64 y `manifestMimeType`.
  - `application/vnd.tidal.bts` → JSON `{codecs, encryptionType:"NONE", urls:[...]}`. `LOSSLESS` devuelve FLAC sin cifrar (1 o varias URLs); `HIGH` devuelve AAC en mp4. Device token no obtiene `HI_RES_LOSSLESS` (403) → cadena de calidad: `LOSSLESS` → `HIGH`.
  - Para track sin lossless, `HIGH` (AAC 320) es el fallback.
- **Catálogo**: `https://openapi.tidal.com/v2` (JSON:API) para todo lo demás; `countryCode` en cada request.
- **Referencia**: código de Riptide en `src/api/*` (GPL‑3.0). Al adaptar parsers/endpoints, el proyecto es **GPL‑3.0** con atribución.
- **Riesgo de plataforma**: Tidal puede revocar/cambiar esas credenciales o endpoints; Riptide ya documenta ese riesgo. No hay API pública de streaming alternativa.

## 4. Enfoques considerados

- **A. egui/eframe 0.38 + mpv (elegido)**. UI nativa 100 % Rust, GPU‑acelerada, muy rápida de construir para grillas de portadas, barra de reproducción, paneles y temas. Audio con mpv para Windows como proceso hijo controlado por *named pipe*: FLAC/AAC, gapless, precarga y caché resueltos por un motor probado. Solo repinta ante eventos → ~0 % CPU en reposo. Contra: mpv es C y suma ~50–80 MB al paquete.
- **B. Iced 0.14 + audio nativo Rust (symphonia/rodio)**. Todo Rust y modo retenido, pero UI más verbosa para este tipo de interfaz y motor de audio (gapless, seek, prefetch, caché, streaming FLAC) a construir y depurar; más riesgo de bugs de reproducción. Descartado.
- **C. Slint 1.19 + mpv**. Excelente consumo, pero el layout vive en `.slint` (no todo Rust) y hay menos widgets listos para una UI rica tipo Tidal. Descartado.
- **Descartados**: Tauri/Electron (webview + JS, pesado, no todo Rust) y portar la TUI de Riptide (no es app de escritorio).

## 5. Arquitectura

### 5.1 Vista general

```
┌──────────────────────────── UI thread (eframe/egui) ────────────────────────────┐
│  App state: navegación, vistas, cola, now playing, prefs, toasts, modals        │
└───────▲──────────────────────────────┬───────────────────────▲──────────────────┘
        │ eventos                      │ comandos              │ eventos
        │ (mpsc + ctx.request_repaint) │                       │
┌───────┴──────────────┐  ┌────────────┴─────────────┐  ┌──────┴──────────────────┐
│ API worker (tokio)   │  │ Player worker            │  │ Download worker (tokio) │
│ ApiClient + tokens   │  │ mpv.exe por named pipe   │  │ cola de descargas       │
│ Tidal v2 / v1        │  │ + servidor manifiesto    │  │ + index + tagging        │
└───────┬──────────────┘  └────────────┬─────────────┘  └──────┬──────────────────┘
        │ HTTPS                        │ \\.\pipe\...           │ HTTPS + disco
   Tidal API / CDN                mpv (FLAC/AAC)           Tidal API / CDN
```

Reglas:
- El hilo de UI nunca hace red ni disco pesado: envía comandos por canal y consume eventos en `update()`.
- Cada worker, al emitir un evento, llama `ctx.request_repaint()` (clon de `egui::Context`).
- Las respuestas de API llevan `RequestId`; la UI descarta respuestas viejas (búsqueda con debounce, navegación rápida).
- El Player worker es dueño del proceso mpv: lo mata al salir, cerrar ventana o panic (hook de panic + `Drop`).
- Escrituras de config/índice: archivo temporal + `rename` atómico.

### 5.2 Stack y crates

- `eframe` 0.38 (renderer `glow` por defecto; fallback `wgpu` si el equipo no tiene OpenGL funcional), `egui`, `egui_extras`, `image` (jpeg/png/webp).
- `tokio` 1 (rt-multi-thread, net, fs, process, sync, time, io-util, macros), `reqwest` 0.13 con **rustls** + `json` + `stream` (sin OpenSSL en el toolchain GNU), `serde`/`serde_json`, `anyhow`/`thiserror`, `futures`.
- `base64`, `sha2`, `chrono`, `rand`, `dirs` 7, `open` 5.
- `lofty` 0.26 (tags FLAC/M4A y portada embebida), `rfd` 0.18 (selector de carpeta), `souvlaki` 0.9 (SMTC de Windows).
- `tracing` + `tracing-subscriber` + `tracing-appender` (logs diarios).
- Windows: `tokio::net::windows::named_pipe` (`cfg(windows)`).
- Edición 2024, Rust ≥ 1.85. Sin dependencias C salvo mpv como proceso separado.

### 5.3 Estructura de módulos (indicativa; el builder puede ajustar)

```
tidal-desktop/
  Cargo.toml  Cargo.lock  LICENSE (GPL-3.0)  README.md  THIRD_PARTY_NOTICES.md
  docs/superpowers/specs/2026-12-17-tidal-desktop-design.md
  scripts/fetch-mpv.ps1        # descarga mpv portable a vendor/mpv (dev)
  scripts/build-release.ps1    # cargo build --release + copia exe y mpv a dist/
  src/main.rs                  # arranque, logging, panic hook, eframe::run_native
  src/app.rs                   # App (eframe::App): update(), drenaje de eventos, navegación
  src/config.rs                # rutas, Config/Prefs, load/save atómico
  src/auth.rs                  # device flow, refresh, sesión, sign-out
  src/api/mod.rs               # ApiClient, token renewal, helpers JSON:API
  src/api/models.rs            # Track, Album, Artist, Playlist, Mix, Lyrics, Quality...
  src/api/{tracks,albums,artists,playlists,mixes,search,radio,streaming,favorites}.rs
  src/api/worker.rs            # hilo tokio, ApiRequest/ApiResponse + RequestId
  src/player/mod.rs            # PlayerWorker, PlayerCmd, PlayerEvent
  src/player/mpv.rs            # búsqueda de mpv, spawn, IPC JSON por named pipe
  src/player/manifest.rs       # servidor HTTP local efímero para FLAC multiparte
  src/queue.rs                 # máquina de estados de cola/shuffle/repeat
  src/downloads/mod.rs         # worker de descargas, jobs, progreso, cancelar
  src/downloads/store.rs       # índice downloads.json, rutas, tags con lofty
  src/library.rs               # colecciones cacheadas, orden, filtro
  src/lyrics.rs                # fetch + parseo LRC + línea activa
  src/media_controls.rs        # souvlaki (SMTC)
  src/covers.rs                # caché de portadas en disco + cola de descarga
  src/i18n.rs                  # textos es/en (struct tipado por locale) + selección de idioma
  src/ui/mod.rs                # layout raíz: sidebar, topbar, contenido, now playing, panel
  src/ui/{theme,home,search,library,detail,playlists,downloads,settings,
          queue_panel,lyrics_panel,widgets,login}.rs
```

### 5.4 Hilos y canales

- **UI thread**: `eframe::App::update` drena `api_rx`, `player_rx`, `download_rx` (canales `std::sync::mpsc` o `tokio::sync::mpsc` con `try_recv`).
- **API worker**: un hilo con runtime tokio propio; `ApiClient` clonable con `RwLock<TokenState>` (margen de refresh 60 s, refresh serializado bajo lock de escritura como Riptide). Las requests se lanzan como tareas; los errores se mapean a `ApiResponse::Error { request_id, message, kind }`. Si el refresh falla → evento `SessionExpired` → la UI pasa a Login conservando descargas y cola.
- **Player worker**: hilo propio; al arrancar busca y lanza mpv (`--idle=yes`). Si mpv falta → `PlayerEvent::Unavailable`. Un read loop lee líneas JSON del pipe (eventos y respuestas de propiedades por `request_id`), un write loop envía comandos. Poll de propiedades cada 500 ms **solo mientras** hay pista activa y no está pausado; la UI interpola el progreso localmente entre actualizaciones (reloj local + última posición) para animar el slider sin tráfico IPC.
- **Download worker**: runtime tokio; 2 descargas concurrentes por defecto (configurable 1–4); eventos de progreso limitados a ~5/s por job.
- **SMTC**: `media_controls` actualiza `souvlaki` cuando cambian estado, metadata o portada; callbacks Play/Pause/Next/Previous → `PlayerCmd`.

### 5.5 Reproducción

- **Descubrimiento de mpv** (en orden): `<dir exe>\mpv\mpv.exe`, `<dir exe>\mpv.exe`, `%LOCALAPPDATA%\tidal-desktop\mpv\mpv.exe`, `mpv` en `PATH`. Si no aparece: vista bloqueante con instrucciones (ejecutar `scripts/fetch-mpv.ps1` o botón de reintentar). En release, `dist\tidal-desktop\mpv\mpv.exe` viaja junto al exe.
- **Lanzamiento**:
  `mpv.exe --no-video --idle=yes --keep-open=no --input-ipc-server=\\.\pipe\tidal-desktop-mpv-<pid> --really-quiet --prefetch-playlist=yes --load-scripts=no --volume-max=100 --cache=yes --demuxer-max-bytes=150MiB --demuxer-readahead-secs=60 --force-window=no --audio-display=no --osc=no`
  (argumentos heredados de Riptide; `keep-open=no` porque la cola avanza con `end-file`). Stdin/out/err a null.
- **IPC**: nombre de pipe con PID para permitir varias instancias. Cliente tokio named pipe con reintentos hasta 10 s. Mensajes JSON por línea:
  - Comandos: `loadfile <url> replace|append`, `playlist-clear`, `set_property pause bool`, `cycle pause`, `seek <s> absolute`, `add volume <n>`, `set_property volume <n>`, `stop`, `set_property force-media-title <texto>`.
  - Poll: `get_property` con `request_id` 1=`time-pos`, 2=`duration`, 3=`pause`, 4=`audio-params` (sample rate, canales, formato), 5=`audio-codec`, 6=`volume`.
  - Eventos: `file-loaded` → `TrackStarted`; `end-file` con `reason=="eof"` → `TrackEnded` (cualquier otro motivo no avanza); `playback-restart` opcional.
- **Resolución de stream** (`streaming.rs`): cadena `LOSSLESS` → `HIGH`; 401 aborta y marca sesión; 403 pasa al siguiente tier; error de red → error de pista. Del manifest BTS:
  - FLAC con 1 URL → URL directa.
  - FLAC con varias URLs → m3u8 temporal en `%LOCALAPPDATA%\tidal-desktop\cache\manifests\<track_id>.m3u8` servido por un servidor HTTP local efímero en `127.0.0.1:<puerto>` (patrón de Riptide; mpv lo reproduce gapless). Limpiar m3u8 al terminar/salir.
  - AAC (`HIGH`) → URL directa.
  - DASH → no ocurre con login de dispositivo; si llegara, se salta el tier. Sin soporte estéreo/Atmos: `immersiveaudio=false` siempre.
  - Devuelve `{ url, delivered: { codec, bit_depth, sample_rate } }` para el badge de calidad (p. ej. «FLAC 16‑bit · 44.1 kHz» o «AAC 320»).
- **Cola** (`queue.rs`, testeable sin UI ni red): `Vec<QueueItem>` + índice actual + modo shuffle (orden permutado con historial) + repeat `Off|Queue|Track`.
  - Operaciones: `PlayNow(lista, índice)`, `PlayNext(track)`, `Enqueue(track)`, `EnqueueMany`, `Remove(idx)`, `Move(desde, hasta)`, `JumpTo(idx)`, `ClearUpcoming`, `Next`, `Previous` (si `pos > 3 s` reinicia la pista; si no, va a la anterior).
  - Prefetch: al arrancar la pista N se resuelve la URL de N+1 y se envía `loadfile append` (`SetNext`), reemplazando cualquier «next» previo; `ClearNext` si no hay siguiente. Repeat `Track` recarga la misma; Repeat `Queue` envuelve al inicio; fin de cola sin repeat → `stop` y estado Stopped.
  - Al terminar `PlayNow` con éxito se persiste la sesión.
  - `Shuffle`: activar genera permutación preservando la pista actual; desactivar restaura orden original; «Play next» se respeta al inicio del orden de reproducción.
- **Sesión**: `session.json` guarda cola (metadatos mínimos: id, título, artistas, álbum, portada, duración), índice, posición, shuffle, repeat; se guarda al salir y cada ~10 s mientras cambia. Al arrancar se restaura **pausada** (sin autoplay); al dar Play se re‑resuelve la URL del stream.
- **Offline**: si el track tiene descarga local, se reproduce la ruta local (sin resolver URL ni red); si no, streaming.

### 5.6 Autenticación y sesión

- La app tiene un **shell único**: Login es una vista dentro de la app, no una barrera de pantalla completa. Sin sesión válida (logout, token vencido sin red, primer arranque) el shell sigue accesible y muestra Login en el área de contenido, dejando **Descargas** (reproducción local) y **Ajustes** disponibles en la barra lateral.
- `GET /v1/sessions` se repite en cada arranque con token válido y tras un refresh de token (el `session_id` es efímero y viaja como `sessionId` en las requests v1). Se hace en segundo plano: si falla por red, se conservan `session_id`/`user_id`/`country_code` guardados y la app sigue en modo offline.
- El usuario escribe su contraseña solo en el navegador de Tidal; la app nunca la ve.
- Refresh proactivo cuando falten ≤60 s; ante 401 inesperado, refresh una vez y reintentar la request. **Clasificación de errores**: un error de transporte (sin red, DNS, timeout, TLS) nunca cierra la sesión — se muestra banner «Sin conexión» y se conserva la sesión; solo un rechazo real de autorización (400/401 del endpoint de token tras el refresh, `invalid_grant`, refresh token revocado) emite `SessionExpired` → Login.
- Logout: borra tokens/expiry/session de config (conserva prefs y descargas), limpia caches en memoria y muestra la vista Login; Descargas sigue disponible.
- Flujo en la vista Login (al arrancar sin token válido o tras `SessionExpired`/logout):
  1. `device_authorization` → mostrar `user_code` grande, URL `verification_uri_complete` y botón «Abrir en navegador» (`open::that`); abrir automáticamente una vez.
  2. Poll cada `interval` s; manejar `authorization_pending` (seguir), `slow_down` (respetar nuevo intervalo), `expired_token` (mostrar expirado + botón «Reintentar»), `access_denied` (cancelado).
  3. Con 200: guardar tokens + expiry, `GET /v1/sessions` → `sessionId`, `userId`, `countryCode`; persistir config; entrar a Home.
  4. Botón «Cancelar» detiene el poll; si hay red se puede seguir usando Descargas sin iniciar sesión.
- Overrides opcionales `client_id`/`client_secret` en config (para clientes «Limited Input Device» propios). Los clientes del portal de desarrolladores de Tidal **no** sirven para device flow ni streaming; el README lo explica.

### 5.7 API Tidal (referencia: Riptide `src/api/`)

Adaptar y cubrir con tests de fixtures; base `OPENAPI_BASE=https://openapi.tidal.com/v2`, headers Bearer + `countryCode`:

| Módulo | Endpoints principales |
|---|---|
| favoritos/tracks | `userCollectionTracks/me`, `tracks/{id}` (detalle + portada), `tracks/{id}/relationships/lyrics`, POST/DELETE favorito |
| álbumes | `userCollectionAlbums/me/relationships/items`, `albums/{id}`, `albums/{id}/relationships/items`, favorito |
| artistas | `userCollectionArtists/me`, `artists/{id}` (perfil), top tracks, álbumes (filtros), `relationships/biography`, follow/unfollow |
| playlists | `userCollectionPlaylists`, `playlists/{uuid}` (+ items paginados), crear/renombrar/borrar, añadir/quitar/mover item, save/remove de ajenas |
| mixes | daily, discovery, new releases; tracks de un mix vía `playlists/{mix_id}` |
| búsqueda | `searchResults` (tracks/albums/artists/playlists + cursor `next`) |
| radio | `tracks/{id}/relationships/radio`, `artists/{id}/relationships/radio` |
| streaming | v1 `playbackinfopostpaywall` (ver 5.5) |

- Modelos con `serde`: `Track`, `Album`, `Artist`, `Playlist` (`PlaylistKind`: Yours/Tidal/User/Mix/Other), `Mix`, `LyricsResponse { lyrics: Option<String>, subtitles: Option<String> }` (LRC en `subtitles`), `QualityBadge` (`MAX` si `HIRES_LOSSLESS`, `HI-FI` si `LOSSLESS`; sin ATMOS en v1).
- URLs de portada: CDN `https://resources.tidal.com/images/<id>/<320x320|640x640>.jpg`.
- Paginación: cargar siguiente página bajo demanda («Cargar más» o al llegar al final de la lista).
- Búsqueda: debounce 350 ms, mínimo 2 caracteres; resultados por tipo con su propio fetch y contador.

### 5.8 Descargas y modo offline

- **Formato**: se resuelve el stream igual que para reproducir; si es FLAC BTS (1 o varias URLs) se descarga(n) y concatenan en un `.flac`; si solo hay AAC (`HIGH`) se guarda el `.m4a`. Sin DASH/DRM.
- **Árbol de archivos**: raíz por defecto `%USERPROFILE%\Music\Tidal Desktop` (configurable con `rfd`). Ruta: `<Artista>/<Álbum>/<NN> - <Título>.<ext>` (si hay varios discos: `<Disco>-<NN> - <Título>.<ext>`). Sanear caracteres inválidos de Windows (`<>:"/\|?*`, control), recortar puntos/espacios finales, limitar cada segmento a ~80 caracteres; si existe colisión, sufijo ` (<track_id>)`.
- **Tags** con `lofty`: título, artistas, álbum, álbum‑artista, nº pista/disco, año, y portada 640×640 embebida (JPEG descargado del CDN).
- **Worker**: jobs `Track`, `Album`, `Playlist` (se expanden a tracks omitiendo ya descargados). Estados: `Queued → Resolving → Downloading(progreso) → Tagging → Done | Failed(msg) | Cancelled`. Hasta 2 concurrentes. Reintentos: 2 con backoff; si la URL expira (403/410) se re‑resuelve una vez. Escritura a `<final>.part` y `rename` al terminar; cancelar borra el `.part`. La cola de jobs vive **solo en memoria**: al cerrar o crashear no se reanuda; lo ya completado queda en el índice y volver a pedir el álbum/playlist omite lo descargado y reencola lo pendiente. Al arrancar se limpian los `.part` huérfanos de descargas conocidas; un `.part` existente se sobrescribe al reintentar. Sin HTTP Range en v1.
- **Índice** `%APPDATA%\tidal-desktop\downloads.json` (atómico): `track_id → { root, rel_path, título, artistas, álbum, album_id, cover, duración, calidad {codec, bits, sample_rate}, bytes, fecha }`, donde `root` es la carpeta de descargas vigente cuando se descargó y la ruta absoluta es `root\rel_path`. Al arrancar se valida que `root\rel_path` exista; solo los ausentes se podan. Descargas huérfanas no se indexan.
- **Cambiar carpeta de descargas** en Ajustes solo afecta a descargas nuevas: las existentes conservan su `root` y siguen indexadas y reproducibles. Sin migración automática de archivos en v1.
- **Offline**: la vista Descargas y la reproducción de lo descargado funcionan sin red ni login. En el resto de vistas, si falla la red se muestra banner «Sin conexión» y se sugiere Descargas.
- **Borrar descarga**: elimina archivo (y carpetas vacías) e índice, previa confirmación.
- **Aviso**: uso personal; el README indica que no se redistribuya el contenido y que las descargas pueden dejar de funcionar si Tidal cambia la API.

### 5.9 Datos locales y persistencia

Rutas con `dirs` (`config_dir` = `%APPDATA%`, `cache_dir`/`data_local_dir` = `%LOCALAPPDATA%`):

| Ruta | Contenido |
|---|---|
| `%APPDATA%\tidal-desktop\config.json` | tokens (`access_token`, `refresh_token`, `expires_at`, `session_id`, `user_id`, `country_code`), `client_id`/`client_secret` opcionales, prefs |
| `%APPDATA%\tidal-desktop\session.json` | cola restaurable, índice, posición, shuffle, repeat |
| `%APPDATA%\tidal-desktop\downloads.json` | índice de descargas |
| `%LOCALAPPDATA%\tidal-desktop\cache\covers\` | portadas `320x320`/`640x640` (`<image_id>_<size>.jpg`) |
| `%LOCALAPPDATA%\tidal-desktop\cache\manifests\` | m3u8 temporales de FLAC multiparte (limpiar al salir) |
| `%LOCALAPPDATA%\tidal-desktop\logs\` | logs diarios `tidal-desktop.log.<fecha>` |

`prefs`: `volume`, `shuffle`, `repeat` (`off|queue|track`), `queue_panel_open`, `right_panel_tab` (`queue|lyrics`), `theme` (v1 solo `dark`), `language` (`system|es|en`, por defecto `system`), `download_dir`, `quality_pref` (`lossless_preferred` por defecto | `high`), `concurrent_downloads` (2), `window_size`, `sorts` por lista (`tracks`, `albums`, `artists`, `playlists`: `alpha|date|artist`). Guardado atómico inmediato en login/refresh/logout y al cambiar preferencias críticas; el resto al salir.

### 5.10 Interfaz de usuario

**Ventana y estilo**
- Ventana nativa 1280×800 por defecto, mínimo 1024×680, tamaño recordado; título «Tidal Desktop».
- Tema oscuro inspirado en Tidal: fondo `#0A0A0C`, superficies `#141418`/`#1C1C22`, texto `#F2F2F5`, secundario `#9A9AA8`, acento `#3DD6F5`, error `#FF5C6C`, éxito `#4ADE80`. Radios 8–12 px, tipografía Inter embebida (OFL) con fallback a las fuentes de egui. Colores y medidas centralizados en `ui/theme.rs`.
- **Esquema**:

```
┌────────────┬─────────────────────────────────────────────────────┬──────────────┐
│ Tidal      │  Home / Search / Álbum …            [buscar……]      │  Cola | Letras│
│ Desktop    │─────────────────────────────────────────────────────│              │
│            │                                                     │  Now playing │
│ ⌂ Inicio   │   contenido (grillas, listas, detalle, ajustes)     │  ──────────  │
│ 🔍 Buscar  │                                                     │  Next up …   │
│ ♥ Biblioteca│                                                    │              │
│ ☰ Playlists│                                                     │              │
│ ⤓ Descargas│                                                     │              │
│            │                                                     │              │
│ Mis listas │                                                     │              │
│  · Favoritos│                                                    │              │
│ ⚙ Ajustes  │ [portada] Título — Artista        [FLAC 16/44]      │              │
│ usuario    │ ◀◀  ▶/⏸  ▶▶   ─────●──── 1:23/3:45  🔉──●  ♫  ☰     │              │
└────────────┴─────────────────────────────────────────────────────┴──────────────┘
```

**Pantallas y comportamiento**
- **Login**: logo, texto «Inicia sesión con tu cuenta de Tidal», código grande, botón «Abrir en navegador», estado «Esperando autorización…» con spinner, «Cancelar», enlace a ayuda si expira.
- **Inicio**: saludo; carruseles horizontales de Daily Mixes, Discovery y New Releases (portada + título + tipo); sección «Tus favoritos» con accesos rápidos a tracks y álbumes favoritos. Estados de carga (skeletons) y error con «Reintentar».
- **Búsqueda**: campo con foco (Ctrl+F); tras 2+ caracteres busca con debounce; pestañas Tracks / Álbumes / Artistas / Playlists con contador; cada pestaña pagina con «Cargar más»; doble clic/Enter reproduce (tracks) o abre detalle; estado vacío «Sin resultados».
- **Biblioteca**: pestañas Tracks / Álbumes / Artistas / Playlists; selector de orden (A–Z, Recientes, Por artista) por pestaña; lista con portada, título, subtítulo, duración/badge y ♥ inline; clic derecho o botón «⋯» abre menú contextual.
- **Playlists**: «Nueva playlist»; secciones Propias / Guardadas / De Tidal; abrir detalle. En propia: renombrar (R), borrar (con confirmación), quitar track, mover arriba/abajo (o arrastrar); «Añadir a playlist» abre picker con búsqueda y opción «Nueva playlist…».
- **Detalle de álbum**: cabecera con portada 200 px, título, artista (enlace), año, nº pistas, badge; botones Play, Aleatorio, ♥, Descargar, ⋯ (añadir todo a la cola, copiar link); tabla de tracks con nº, título, duración, badge, ♥, ⋯.
- **Detalle de artista**: foto, nombre, seguidores si viene, botón Seguir/Siguiendo, «Radio del artista»; bio; pestañas Populares / Álbumes / EPs / Sencillos.
- **Detalle de playlist/mix**: cabecera con portada, título, tipo, nº tracks; Play, Aleatorio, Guardar/Guardar en biblioteca, Descargar, ⋯ (renombrar/borrar si es propia); lista de tracks con ⋯.
- **Descargas**: sección «En curso» (barra de progreso, cancelar) y «Descargadas» (filtro, abrir carpeta, borrar); botón «Elegir carpeta».
- **Ajustes** (modal o página): Cuenta (ID, país, nota del plan, Cerrar sesión), Reproducción (calidad preferida, gapless siempre activo), Descargas (carpeta, concurrencia), Apariencia (tema oscuro, **idioma: Sistema / Español / English**), Almacenamiento (tamaño de caché de portadas, borrar caché), Acerca de (versión, licencia GPL‑3.0, atribución a Riptide, aviso de cliente no oficial).
- **Idiomas (i18n)**: `src/i18n.rs` define `Language { Es, En }` y un struct de textos tipado (campos por cada string de UI: navegación, botones, estados, toasts, menús, ajustes, tooltips, confirmaciones), de modo que el compilador exige que ambos idiomas estén completos. En runtime `Lang::resolve()`: `prefs.language` si es `es`/`en`, si no el locale del sistema (Windows en español → `Es`, resto → `En`). Cambiar el idioma en Ajustes surte efecto inmediato (la UI lee los textos desde el estado en cada frame) y persiste. Nombres propios de Tidal (títulos, artistas, playlists) y mensajes de error crudos de la API se muestran tal cual; fechas relativas («Hoy»/«Today») y etiquetas de calidad se localizan.
- **Barra Now Playing**: portada 64 px con esquinas redondeadas; título/artista/álbum clicables; shuffle, anterior, play/pausa, siguiente, repeat; barra de seek con tiempos; badge de calidad entregada; volumen + mute; botones Cola y Letras que abren/colapsan el panel derecho. Sin pista: estado vacío discreto.
- **Panel derecho**: pestañas Cola / Letras. Cola: «Sonando ahora», «A continuación» (arrastrar para reordenar o ↑/↓), quitar, clic para saltar, «Vaciar próximas». Letras: si hay LRC sincronizado, línea activa resaltada y auto‑scroll (calculada desde posición interpolada), clic en línea busca ahí; si solo hay texto plano, se muestra con scroll; si no hay, «Sin letras para esta pista».
- **Menús contextuales de track**: Reproducir, Reproducir a continuación, Añadir a la cola, Añadir a playlist…, ♥ Me gusta/Quitar, Ir al artista, Ir al álbum, Iniciar radio, Descargar / Quitar descarga, Copiar enlace de Tidal. De álbum/playlist: Reproducir, Aleatorio, Añadir a la cola, ♥/Guardar, Descargar, Copiar enlace, (renombrar/borrar si propia).
- **Toasts**: esquina inferior izquierda sobre la barra; duración 4 s; tipos info/éxito/error; errores de red con «Reintentar» cuando aplica.
- **Estados**: carga (spinner/skeleton), vacío con texto breve, error con mensaje y Reintentar, sin conexión (banner), sin mpv (pantalla de instrucciones).
- **Atajos**: Espacio play/pausa (salvo escribiendo), Ctrl+←/→ anterior/siguiente, Ctrl+F buscar, Ctrl+Q salir, Esc cerrar modal/panel, doble clic/Enter abrir, menú contextual con clic derecho o tecla Menú/Shift+F10.
- **Portadas**: `covers.rs` descarga por reqwest con concurrencia máxima 6 al caché en disco (`<id>_<size>.jpg`); la UI pide la textura a egui_extras desde archivo/bytes; placeholder con inicial mientras carga; la caché de texturas GPU la gestiona egui (LRU por uso).

### 5.11 Errores, logs y robustez

- `tracing` a archivo diario en `%LOCALAPPDATA%\tidal-desktop\logs\`; nivel por `TIDAL_DESKTOP_LOG` (default `warn`). **Nunca** loguear tokens ni cabeceras Authorization.
- Panic hook: restaura/mata mpv y muestra diálogo nativo si es posible; `Drop` del Player worker mata el hijo.
- Fallo de red en una acción → toast/banner, sin tumbar la app; una pista que falla al resolver → mensaje y la cola pasa a la siguiente (o se detiene si no hay más).
- Error de transporte (sin red, DNS, timeout, TLS) ≠ sesión inválida: se conserva la sesión y se muestra «Sin conexión». 401 → refresh y reintento único; solo un rechazo real de autorización (400/401 tras refresh, `invalid_grant`) → `SessionExpired` → vista Login (el shell y Descargas siguen disponibles).
- Límite de concurrencia de portadas y descargas; requests de API sin límite estricto pero con cancelación lógica por `RequestId`.
- Cierre de ventana: guardar prefs + sesión, matar mpv, limpiar manifiestos.

### 5.12 Build, empaquetado y toolchain

- Instalación de toolchain sin admin (documentada en README y automatizable en `scripts/setup-toolchain.ps1`):
  1. `rustup-init` con host `x86_64-pc-windows-gnu` (stable, edición 2024).
  2. MinGW‑w64 GCC portable (winlibs) o MSYS2 en carpeta de usuario; `cargo` configurado con `linker` apuntando a `gcc.exe` (`.cargo/config.toml` o variable de entorno).
- `scripts/fetch-mpv.ps1`: descarga build shinchiro de mpv para Windows x64 y extrae `mpv.exe` (y `mpv.com` opcional) en `vendor\mpv\`; verifica SHA256 si el release lo publica.
- `scripts/build-release.ps1`: `cargo build --release`, y arma `dist\tidal-desktop\` con `tidal-desktop.exe`, `mpv\mpv.exe`, `README.md`, `LICENSE`, `THIRD_PARTY_NOTICES.md`.
- Dev: `cargo run --release`, `cargo test`, `cargo fmt`, `cargo clippy`.
- Sin CI ni instalador en v1.

### 5.13 Pruebas

- **Unitarias (`cargo test`, sin red)**:
  - Parsers de API con fixtures JSON recortados (tracks, álbumes, artistas, playlists, mixes, búsqueda, letras, playbackinfo BTS FLAC/AAC) — portar/adaptar fixtures de Riptide.
  - Cola: PlayNow/Enqueue/PlayNext/Next/Previous, fin de cola, repeat off/queue/track, shuffle on/off preservando actual, Move/Remove/JumpTo.
  - Auth: expiración/necesidad de refresh, parseo de errores del device flow, clasificación transporte vs. rechazo de autorización (`SessionExpired`), code_from_redirect no aplica (sin hi‑res).
  - `streaming`: selección de tier y de URL (FLAC 1 URL, FLAC multiparte, AAC, DASH→skip).
  - `lyrics`: parseo LRC → lista (timestamp, texto), línea activa para una posición, letra plana.
  - Descargas: saneado de rutas, numeración de discos, colisiones, `.part`→rename, resolución `root\rel_path`, poda de índice si falta archivo, limpieza de `.part` huérfanos, cambio de `download_dir` no invalida entradas viejas.
  - Config: roundtrip JSON, escritura atómica.
  - `i18n`: completitud de ambos idiomas (garantizada por el struct tipado), resolución `system` según locale y fallback a inglés.
  - `covers`: construcción de URL de imagen.
- **Integración local opcional**: Player worker contra mpv real reproduciendo un WAV/FLAC silencioso local (se salta si no hay mpv), verificando `file-loaded`, `end-file(eof)` y posición.
- **Checklist manual en este PC (definición de hecho)**:
  1. `cargo build --release` y `scripts/build-release.ps1` producen `dist\tidal-desktop\` funcional.
  2. Primer arranque → Login muestra código y URL; abrir en navegador, autorizar con cuenta Tidal; la app entra a Inicio y persiste sesión. Reiniciar mantiene sesión.
  3. Home carga mixes; abrir un mix y reproducir.
  4. Buscar «Daft Punk»: ver tracks/álbumes/artistas/playlists, paginar, reproducir.
  5. Reproducir FLAC lossless: suena, badge muestra FLAC 16/44.1; pausa, seek, volumen, mute, anterior/siguiente, shuffle, repeat off/cola/pista; gapless entre pistas.
  6. Cola: añadir, reproducir a continuación, mover, quitar, saltar; se restaura pausada al reiniciar.
  7. Letras sincronizadas se resaltan y avanzan con la canción.
  8. Favoritos: dar/quitar me gusta a track/álbum, seguir/dejar de seguir artista; persiste en Tidal (verificar recargando).
  9. Playlist: crear, añadir track desde menú, renombrar, reordenar, quitar track, borrar.
  10. Descargar un álbum: progreso completo, archivos FLAC con tags y portada, aparecen en Descargas; reproducir con red desconectada; borrar descarga.
  11. Con la red desconectada y token vencido, la app abre en Login pero permite entrar a Descargas y reproducir lo descargado; al volver la red, la sesión se renueva sin re‑loguear si el refresh token sigue siendo válido. Cambiar la carpeta de descargas no invalida las descargas previas.
  12. Teclas multimedia de Windows controlan la reproducción; overlay SMTC muestra título/portada.
  13. Cerrar sesión → Login; volver a iniciar; descargas siguen reproduciéndose.
  14. Cierre de ventana no deja `mpv.exe` huérfano.
  15. La UI sigue fluida durante búsquedas y descargas; en reposo (pausado) el uso de CPU es ~0 %.
  16. Cambiar idioma en Ajustes (Sistema / Español / English) actualiza toda la UI al instante y persiste tras reiniciar; ambos idiomas se revisan visualmente en las vistas principales.

## 6. Tamaño y fases

Es un proyecto grande (app de escritorio completa). Se construye en 8 hitos, cada uno deja la app ejecutable:

1. **Base**: toolchain GNU + MinGW, esqueleto cargo/eframe, `fetch-mpv.ps1`, ventana con tema oscuro, base i18n es/en.
2. **Auth + config**: `config.rs`, login por dispositivo en UI, refresh, logout, persistencia.
3. **API core**: `ApiClient`, modelos y parsers con fixtures/tests, workers y canales.
4. **Audio**: `player` (mpv + named pipe), resolución de stream, cola, barra Now Playing funcional.
5. **Catálogo**: Biblioteca (favoritos), Búsqueda, v2 detalles álbum/artista, mutaciones de favoritos.
6. **Home + playlists**: mixes, radio, letras y panel derecho; playlists (propias y guardadas) con edición y picker.
7. **Descargas + afinado**: worker de descargas, índice, tags/portada, vista Descargas y reproducción offline; caché de portadas; Ajustes.
8. **Integración final**: SMTC, persistencia de sesión/ventana, atajos, toasts/estados, pulido visual, tests completos, checklist manual, scripts de release y README.

## 7. Riesgos y mitigaciones

| Riesgo | Mitigación |
|---|---|
| Tidal revoca credenciales o cambia endpoints | Capa API aislada + fixtures; README y Ajustes avisan que es no oficial; overrides de credenciales en config |
| mpv no presente / falla al arrancar | Descubrimiento en varias rutas, script de descarga y pantalla de error clara; `dist/` incluye mpv |
| Toolchain GNU en Windows (linker, crates nativos) | Elegir crates con soporte Windows/GNU (rustls, rfd, souvlaki Win32, lofty puro); resolver el toolchain en el hito 1 antes de escribir features |
| Audio entrecortado o URL expirada en cola larga | Resolver URL justo antes de reproducir/precargar; reintento único en 403; caché de mpv 150 MiB/60 s |
| Consumo en reposo | Sin polling IPC en pausa; repintado solo por eventos/animación de progreso activa |
| Archivos de descarga inválidos o índice desincronizado | `.part` + rename, validación de índice al inicio, poda, tests de saneado |
| Límites/ToS de Tidal por descargas | Solo contenido de la cuenta, uso personal, sin redistribución; documentado |

## 8. Decisiones tomadas (revisar al aprobar)

- Nombre y carpeta `tidal-desktop`; licencia **GPL‑3.0** por derivar lógica/parsers de Riptide (atribución en README/THIRD_PARTY_NOTICES).
- **Sin flujo hi‑res en v1**: el plan TIDAL no da hi‑res; los badges MAX se muestran como información, la reproducción se limita a lossless 16/44.1 con fallback AAC. El flujo Android PKCE puede añadirse luego si el usuario sube a TIDAL Max.
- Audio con **mpv como proceso separado** (named pipe JSON) y no libmpv embebido: menos FFI/compilación, mismo enfoque que Riptide.
- **Descargas** lossless FLAC (preferente) o AAC de fallback, para uso personal; sin DRM.
- Tokens en `%APPDATA%\tidal-desktop\config.json` (por usuario, escritura atómica), como Riptide; contraseña nunca se ingresa en la app.
- UI **bilingüe español/inglés** (selector en Ajustes, por defecto idioma del sistema con fallback a inglés), tema oscuro único en v1, renderer `glow` con fallback `wgpu`.
- Rustls en lugar de native‑tls; sin dependencias C nativas salvo el binario mpv.
- **Login no bloquea la app**: es una vista dentro del shell; Descargas y Ajustes accesibles sin sesión. Solo un rechazo real de autorización emite `SessionExpired`; errores de red no cierran sesión (banner «Sin conexión»).
- `GET /v1/sessions` en cada arranque con token válido y tras refresh (en segundo plano; fallo de red no fatal).
- `downloads.json` guarda `root` + `rel_path` por entrada; cambiar la carpeta de descargas solo afecta a descargas nuevas (sin migración en v1).
- Cola de descargas en memoria, sin reanudación tras reinicio/crash; limpieza de `.part` huérfanos al arrancar; sin HTTP Range en v1.

## 9. Lo que queda al builder

- Detalle exacto de requests/respuestas y parsers por endpoint (portar y recortar desde Riptide `src/api/`).
- Diseño fino de widgets egui, espaciados, iconografía (p. ej. SVG/iconos propios o fuente de iconos OFL) y copy de estados.
- Estrategia concreta de carga de imágenes en egui_extras (archivo vs bytes) y LRU de texturas.
- Concurrencia exacta de tareas de API y manejo de sesión expirada durante descargas.
- Script de toolchain y verificación de que todos los crates compilan con `x86_64-pc-windows-gnu`.
- Detalles de `souvlaki` (callbacks en hilo COM de Windows) y de `rfd` (diálogo desde hilo UI).
