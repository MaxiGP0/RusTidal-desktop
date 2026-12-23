# RusTidal — Tidal Desktop

Cliente de escritorio nativo para **TIDAL**, escrito en Rust con **egui/eframe** y reproducción de audio mediante **mpv**. Corre únicamente en **Windows 10/11 x64**.

> **Aviso importante:** RusTidal es un cliente **no oficial** y **no está afiliado, patrocinado ni respaldado por TIDAL**. Funciona con endpoints y credenciales públicas de cliente (no oficiales) que TIDAL podría revocar o cambiar en cualquier momento, sin garantía de disponibilidad. Las descargas son para **uso personal**.

## Requisitos

- Windows 10 u 11 x64.
- Una cuenta TIDAL (el plan y la región determinan la calidad disponible).
- [mpv](https://mpv.io) para el audio: en desarrollo/release se obtiene con `scripts\fetch-mpv.ps1` (queda en `vendor\mpv\mpv.exe`) y el script de release lo copia junto al ejecutable.
- Para compilar: Rust estable con host `x86_64-pc-windows-gnu`, `rustfmt`, `clippy` y MinGW-w64 portable. No hace falta permisos de administrador: `scripts\setup-toolchain.ps1` instala todo en el perfil del usuario.

## Instalación y compilación (sin administrador)

Desde la raíz del repositorio, en PowerShell:

```powershell
# 1) Toolchain de usuario: Rust (x86_64-pc-windows-gnu), rustfmt, clippy y MinGW-w64 portable.
#    Genera .cargo\config.toml (no versionado) apuntando el linker a gcc.exe.
powershell -ExecutionPolicy Bypass -File scripts\setup-toolchain.ps1

# 2) mpv portable en vendor\mpv\mpv.exe (build de shinchiro; si falla la descarga, usa winget shinchiro.mpv).
powershell -ExecutionPolicy Bypass -File scripts\fetch-mpv.ps1

# 3) Compilar release (opcional: limitar CPU/RAM con un solo job).
$env:CARGO_BUILD_JOBS = '1'
cargo build --release

# 4) Armar la carpeta lista para ejecutar en dist\tidal-desktop\.
powershell -ExecutionPolicy Bypass -File scripts\build-release.ps1
```

Si `setup-toolchain.ps1` instaló Rust por primera vez, abrí una terminal nueva (o agregá `%USERPROFILE%\.cargo\bin` al `PATH`) antes de usar `cargo`.

### Rutas de salida

| Ruta | Qué es |
|---|---|
| `target\release\tidal-desktop.exe` | Binario release de `cargo build --release` en este checkout (el host ya es `x86_64-pc-windows-gnu`). Si compilás con `--target x86_64-pc-windows-gnu`, queda en `target\x86_64-pc-windows-gnu\release\tidal-desktop.exe`. |
| `dist\tidal-desktop\tidal-desktop.exe` | Copia release junto a mpv y la documentación, lista para usar. |
| `dist\tidal-desktop\mpv\mpv.exe` | mpv copiado desde `vendor\mpv\mpv.exe`. |
| `dist\tidal-desktop\licenses\OFL-Inter.txt` | Copia de `assets\fonts\OFL.txt` (licencia de la fuente Inter embebida). |

La carpeta que arma `scripts\build-release.ps1` queda así:

```text
dist\tidal-desktop\
├─ tidal-desktop.exe
├─ mpv\mpv.exe
├─ README.md
├─ LICENSE
├─ THIRD_PARTY_NOTICES.md
└─ licenses\OFL-Inter.txt
```

**mpv al ejecutar `target\release\tidal-desktop.exe`:** `cargo build --release` no copia mpv. La app busca `mpv.exe` en este orden: `<carpeta del exe>\mpv\mpv.exe`, `<carpeta del exe>\mpv.exe`, `%LOCALAPPDATA%\tidal-desktop\mpv\mpv.exe` y `PATH`. Para probar el binario de `target\release` sin armar `dist`, copiá `vendor\mpv\mpv.exe` a `target\release\mpv\mpv.exe`, o ejecutá directamente `dist\tidal-desktop\tidal-desktop.exe`, que ya incluye `mpv\mpv.exe`.

### Qué hace `scripts\build-release.ps1`

- Verifica que existan `Cargo.toml`, `README.md`, `LICENSE`, `THIRD_PARTY_NOTICES.md`, `assets\fonts\OFL.txt` y `vendor\mpv\mpv.exe` (si falta mpv, indica ejecutar `scripts\fetch-mpv.ps1`).
- Ejecuta `cargo build --release` desde la raíz del repo; si `CARGO_BUILD_JOBS` no está definido, usa `1`. Si el build falla, corta con error.
- Obtiene la ruta del ejecutable desde el propio reporte de `cargo build --release` (`--message-format=json-render-diagnostics`), así respeta `[build] target` o `CARGO_BUILD_TARGET` aunque exista un `target\release\tidal-desktop.exe` viejo; verifica que el archivo exista y no esté vacío, y falla si cargo no reporta el artefacto.
- Recrea `dist\tidal-desktop\` desde cero y copia el ejecutable, `mpv\mpv.exe`, `README.md`, `LICENSE`, `THIRD_PARTY_NOTICES.md` y `licenses\OFL-Inter.txt`.
- Comprueba que todos los archivos copiados existan y no estén vacíos, e imprime el árbol resultante con tamaños.
- Se puede invocar desde cualquier directorio (resuelve la raíz del repo a partir de la ubicación del script). `dist\` y `vendor\` están en `.gitignore`: no se versionan.

## Primer uso: inicio de sesión por código de dispositivo

La aplicación **nunca pide la contraseña de TIDAL**: sólo se escribe en el navegador.

1. Ejecutá `dist\tidal-desktop\tidal-desktop.exe`. Si no hay una sesión guardada, la vista de inicio de sesión arranca automáticamente el flujo de código de dispositivo.
2. La app muestra un código (por ejemplo `ABCDEF`) y la URL `https://link.tidal.com/XXXXX`. El botón **Abrir en navegador** abre esa URL en el navegador predeterminado; también podés abrirla manualmente en tu navegador.
3. Iniciá sesión en TIDAL en el navegador y autorizá el dispositivo. La app queda esperando la autorización y, al aceptarla, entra a **Inicio**.
4. Los tokens y las preferencias se guardan en `%APPDATA%\tidal-desktop\config.json`. En los siguientes arranques la sesión se restaura y se renueva automáticamente mientras el *refresh token* siga siendo válido. No compartas tu carpeta de perfil.
5. Si el código expira, se cancela o se deniega el acceso, la vista muestra el estado y el botón **Reintentar**.

## Funciones

- **Inicio:** saludo y carruseles con **Mixes diarios**, **Mixes de descubrimiento** y **Novedades**; abrí un mix o un álbum para reproducirlo.
- **Buscar:** campo con *debounce* de 350 ms (mínimo 2 caracteres), resultados en pestañas de pistas, álbumes, artistas y playlists con contador, y paginación con **Cargar más**. `Ctrl+F` abre la vista y enfoca el campo.
- **Biblioteca:** pestañas de pistas, álbumes, artistas y playlists guardadas; en playlists, sub-pestañas **Tuyas / Guardadas / De Tidal**. Orden por nombre, fecha o artista. Me gusta / quitar me gusta y seguir / dejar de seguir artistas se reflejan en TIDAL.
- **Álbumes y artistas:** vista de detalle con portada, metadatos, pistas y álbumes/EPs/singles; acciones de reproducción, cola, me gusta, seguir, radio, añadir a playlist, copiar enlace y navegación entre artista y álbum.
- **Playlists:** crear, renombrar, borrar (con confirmación), reordenar (subir/bajar), quitar pistas, añadir la pista actual a una playlist existente o nueva desde el selector, y guardar/quitar de la biblioteca las playlists de TIDAL.
- **Cola y letras (panel derecho):** pestañas **Cola** y **Letras**. La cola muestra "Sonando ahora" y "A continuación", con subir/bajar, quitar, vaciar próximas y clic para saltar. Las letras sincronizadas (LRC) resaltan la línea activa y permiten clic para buscar esa posición; si sólo hay letra plana, se muestra seleccionable.
- **Barra Now Playing:** play/pausa, anterior/siguiente, aleatorio, repetir (desactivado / cola / pista), volumen con silencio, barra de progreso con seek y badge de calidad (`FLAC 16-bit · 44.1 kHz` o `AAC 320`). El *gapless* está siempre activo.
- **Descargas:** descargar pistas, álbumes y playlists desde los menús; estados (en cola, resolviendo, descargando, etiquetando, fallida, cancelada), progreso y cancelación; filtro por título, artista o álbum; secciones **En curso** y **Descargadas**; reproducir, borrar con confirmación, abrir o cambiar la carpeta. Ver [Descargas y reproducción sin conexión](#descargas-y-reproducción-sin-conexión).
- **Ajustes:** cuenta (ID, país, cerrar sesión con confirmación), reproducción (calidad preferida y estado de gapless: siempre activo, no configurable), descargas (carpeta y concurrencia 1–4), apariencia (idioma y tema oscuro), almacenamiento (tamaño de la caché de portadas y borrarla) y acerca de (versión, licencia, atribución y avisos).
- **Integración con Windows:** controles multimedia SMTC (overlay de "Ahora suena" con título, artista, álbum y portada desde caché local), teclas multimedia (play/pausa, siguiente, anterior, detener) y avance/retroceso de 10 s cuando el sistema envía *seek*.
- **Persistencia y cierre:** se guardan prefs, sesión, cola y posición, índice de descargas y tamaño de ventana; al cerrar se detiene mpv y los workers y se vuelcan los cambios pendientes en forma acotada, sin dejar `mpv.exe` huérfano.

### Atajos de teclado

| Atajo | Acción |
|---|---|
| `Ctrl+←` | Pista anterior (funciona también mientras escribís). |
| `Ctrl+→` | Pista siguiente (funciona también mientras escribís). |
| `Ctrl+F` | Abrir **Buscar** y enfocar el campo (con sesión activa). |
| `Ctrl+Q` | Cerrar la aplicación con cierre ordenado. |
| `Espacio` | Reproducir / pausar cuando no hay un campo de texto enfocado. |
| `Esc` | Cerrar el modal, confirmación o selector superior; si no hay ninguno, quitar el foco de la búsqueda. Si la app no lo maneja, egui lo recibe para cerrar menús y popups. |

### Idiomas

La interfaz está disponible en **español** e **inglés**. En **Ajustes → Apariencia → Idioma** se elige **Sistema**, **Español** o **English**. El cambio es inmediato (sin reiniciar) y se guarda en `config.json`. **Sistema** usa el idioma de Windows: si el locale empieza con `es` usa español; cualquier otro caso cae a inglés.

## Descargas y reproducción sin conexión

- **Formatos:** FLAC lossless (16-bit/44.1 kHz, una o varias URLs) cuando la pista y la cuenta lo permiten; si no, AAC 320 en `.m4a`. La preferencia **Calidad preferida** de Ajustes decide si se intenta lossless primero (`Lossless preferido (FLAC)`) o se usa directamente AAC (`Alta eficiencia (AAC 320)`).
- **Organización:** cada pista se guarda en `<carpeta de descargas>\<Artista>\<Álbum>\<NN> - <Título>.<ext>`; en álbumes multidisco el archivo lleva el prefijo `<disco>-<NN>` (por ejemplo `2-05 - Título.flac`). Si el nombre ya existe, se agrega ` (<track_id>)` (y un contador si hace falta).
- **Etiquetas y portada:** al finalizar se incrustan título, artista, artista del álbum, álbum, número de pista/disco y año con `lofty`, más la portada descargada si está disponible.
- **Índice:** las descargas completadas se registran en `%APPDATA%\tidal-desktop\downloads.json`. Cada entrada guarda la carpeta (`root`) en la que se descargó, así que **cambiar la carpeta de descargas no migra ni invalida lo ya descargado**: sólo afecta a los trabajos nuevos. Los archivos se escriben como `.part` y se renombran al publicarse; los parciales huérfanos se limpian al iniciar.
- **Sin conexión ni sesión:** **Descargas** y **Ajustes** siguen accesibles aunque no haya sesión válida (por ejemplo, token vencido sin red) o no haya red. Reproducir una descarga usa el archivo local y no necesita red ni login; las portadas de descargados se leen sólo de la caché local. Al volver la red y si el *refresh token* sigue siendo válido, la sesión se renueva sin volver a iniciar sesión.
- **Sin reanudación:** las descargas pendientes o en curso **no se reanudan** después de cerrar la aplicación: al salir se cancelan, se limpian sus `.part` y lo ya completado se conserva. Para bajar algo que quedó a medias hay que volver a encolarlo.
- **Uso personal:** las descargas son sólo para uso personal. La app no elude DRM ni redistribuye contenido; respetá los términos de TIDAL y la ley aplicable.

## Dónde se guardan los datos

| Ruta | Contenido |
|---|---|
| `%APPDATA%\tidal-desktop\config.json` | Tokens de sesión, preferencias (idioma, calidad, volumen, aleatorio/repetir, carpeta y concurrencia de descargas, tamaño de ventana, orden) y overrides opcionales de `client_id` / `client_secret`. |
| `%APPDATA%\tidal-desktop\session.json` | Cola, pista actual y posición de reproducción (se restaura en pausa al reiniciar). |
| `%APPDATA%\tidal-desktop\downloads.json` | Índice de descargas completadas. |
| `%APPDATA%\tidal-desktop\*.lock` | Locks internos de perfil, sesión y descargas. |
| `%LOCALAPPDATA%\tidal-desktop\cache\covers` | Caché de portadas (tope de 128 MiB con evicción; se puede borrar desde Ajustes). |
| `%LOCALAPPDATA%\tidal-desktop\cache\manifests` | Manifiestos temporales de reproducción (se limpian al salir). |
| `%LOCALAPPDATA%\tidal-desktop\logs` | Logs diarios `tidal-desktop.log.AAAA-MM-DD` (nivel `warn` por defecto; se controla con la variable `TIDAL_DESKTOP_LOG`). |
| `%USERPROFILE%\Music\Tidal Desktop` | Carpeta de descargas por defecto (o la carpeta de audio localizada de Windows). |

Si `config.json` o `session.json` están corruptos, la app los aparta como `.corrupt` y arranca con valores por defecto. Los tokens nunca se escriben en los logs.

## Limitaciones conocidas

- **Sólo Windows 10/11 x64.** No hay builds para Linux ni macOS en esta versión.
- **Calidad:** lossless FLAC **16-bit / 44.1 kHz** o AAC 320 como alternativa/fallback. **No hay hi-res, MQA ni Atmos**: el flujo de inicio de sesión por dispositivo (cliente de TV) no recibe `HI_RES_LOSSLESS`; los badges MAX de TIDAL son sólo informativos. La calidad real depende del plan y de las credenciales.
- **Credenciales no oficiales:** las credenciales públicas de cliente embebidas pueden ser revocadas o cambiadas por TIDAL, y los endpoints no son una API pública garantizada. Si eso pasa, el inicio de sesión, el catálogo o la reproducción pueden dejar de funcionar; no hay garantía de disponibilidad. Se pueden sobrescribir `client_id` y `client_secret` en `config.json` (no hay interfaz para hacerlo).
- **Una sola instancia activa por perfil:** la app no impide abrir una segunda ventana, pero está pensada para una sola instancia. Los locks de perfil serializan las escrituras de configuración y el worker de descargas mantiene `downloads.json.worker.lock` mientras vive. Una segunda instancia muestra *"Las descargas no están disponibles. Puede que otra instancia esté usando este perfil."* y no puede descargar ni administrar descargas; su worker recién se reintenta al reiniciar esa instancia. Evitá usar dos instancias a la vez sobre el mismo perfil.
- **Descargas:** no se reanudan tras cerrar la app; cambiar la carpeta no migra archivos existentes; no se guardan como álbum empaquetado sino pista por pista; la calidad se define globalmente en Ajustes. La concurrencia se limita a **1–4** descargas simultáneas.
- **Reproductor:** sin ecualizador, selector de dispositivo de salida, crossfade ni ReplayGain. El *gapless* está siempre activo y no se puede desactivar. El tema es sólo oscuro.
- **Ventana:** tamaño mínimo **1024×680**; el tamaño inicial es 1280×800 y se recuerda el último tamaño usado. No hay multiventana ni bandeja del sistema.
- **Cierre acotado:** si otro proceso retiene un lock del perfil, los cambios que no se puedan guardar dentro del plazo de cierre se registran en el log y pueden no persistirse (por ejemplo, los últimos ajustes de ventana).
- **Pruebas:** no hay tests E2E automáticos contra los servidores de TIDAL; las pruebas son unitarias/de integración local con fixtures y `wiremock`. La verificación con cuenta real es manual.

## Solución de problemas

- **«No se encontró mpv»** (aviso al intentar reproducir): falta mpv o no está en las rutas que busca la app. Ejecutá `powershell -ExecutionPolicy Bypass -File scripts\fetch-mpv.ps1`, o copiá `mpv.exe` a `dist\tidal-desktop\mpv\mpv.exe` (o a `%LOCALAPPDATA%\tidal-desktop\mpv\mpv.exe`), o instalá `shinchiro.mpv` y asegurate de que `mpv.exe` esté en el `PATH`. Si la app ya estaba abierta, reiniciala y volvé a intentar.
- **Sesión expirada o rechazada:** la app vuelve a la vista de inicio de sesión; autorizá de nuevo con el código de dispositivo. Si sólo venció el *access token* y el *refresh token* sigue vigente, la renovación es automática (incluso si la app arrancó sin red y la conexión volvió después). Para cerrar sesión: **Ajustes → Cuenta → Cerrar sesión** (conserva descargas completadas y preferencias; cancela descargas pendientes y limpia la cola y la reproducción).
- **Sin conexión:** Inicio, Buscar, Biblioteca, Playlists y streaming necesitan red; aparece el banner **Sin conexión**. **Descargas** reproduce lo descargado sin red ni sesión. Comprobá tu conexión y reintentá.
- **«Las descargas no están disponibles. Puede que otra instancia esté usando este perfil.»:** hay otra instancia de RusTidal (o un proceso que retiene `downloads.json.worker.lock`) usando el mismo perfil. Cerrá las demás instancias y reiniciá la app.
- **Una descarga falló o quedó cancelada:** los parciales se limpian; podés volver a encolarla desde el menú. Si cerraste la app, las descargas pendientes no se retoman solas.
- **Caché de portadas:** en **Ajustes → Almacenamiento** se ve el tamaño usado y se puede **Borrar caché** (la app sólo borra archivos de portada propios; no toca tus descargas).
- **`cargo` no se reconoce al compilar:** abrí una terminal nueva después de `setup-toolchain.ps1` o agregá `%USERPROFILE%\.cargo\bin` al `PATH`. Verificá que exista `.cargo\config.toml` (lo genera `setup-toolchain.ps1`; no se versiona).
- **Logs:** están en `%LOCALAPPDATA%\tidal-desktop\logs\tidal-desktop.log.AAAA-MM-DD`. Para más detalle, abrí una terminal de PowerShell, definí `$env:TIDAL_DESKTOP_LOG = 'debug'` (o `'info'`) y lanzá la app desde esa misma terminal, por ejemplo `& .\dist\tidal-desktop\tidal-desktop.exe` o `Start-Process .\dist\tidal-desktop\tidal-desktop.exe`. La variable sólo aplica a los procesos lanzados desde esa ventana; se quita con `Remove-Item Env:TIDAL_DESKTOP_LOG` (en `cmd.exe` sería `set TIDAL_DESKTOP_LOG=debug`). Los logs no incluyen tokens ni secretos.

## Tests y verificación (desarrollo)

Desde la raíz del repositorio:

```powershell
$env:CARGO_BUILD_JOBS = '1'   # opcional: limita CPU/RAM
cargo fmt --all -- --check
cargo test
cargo clippy --all-targets
powershell -ExecutionPolicy Bypass -File scripts\build-release.ps1
```

- `cargo test` corre sin red: usa fixtures JSON y `wiremock`; si existe `vendor\mpv\mpv.exe`, también se ejecutan las pruebas de integración locales del reproductor contra mpv real (archivos de audio silenciosos generados en el momento). No hay pruebas automáticas contra TIDAL.
- `cargo fmt --all` formatea; `cargo clippy --all-targets` analiza todos los targets.
- `scripts\build-release.ps1` compila release y arma `dist\tidal-desktop\`; después podés ejecutar `dist\tidal-desktop\tidal-desktop.exe` para la verificación manual.

## Licencia y créditos

RusTidal se publica bajo **GNU General Public License v3.0 o posterior** (`GPL-3.0-or-later`). El texto completo está en [`LICENSE`](LICENSE); los avisos y licencias de terceros están en [`THIRD_PARTY_NOTICES.md`](THIRD_PARTY_NOTICES.md).

- **Riptide** (Fezzik the Giant, GPL-3.0, <https://github.com/fezzik-the-giant/riptide>): referencia de autenticación, endpoints y parsers de la API de TIDAL; este proyecto adapta esa lógica y por eso es GPL-3.0.
- **tidalapi / tiddl**: origen de las credenciales públicas de cliente usadas por la app (no oficiales; TIDAL puede revocarlas).
- **egui / eframe / egui_extras** (MIT OR Apache-2.0), **Inter** (SIL OFL 1.1, <https://github.com/rsms/inter>), **mpv** (GPLv2+ / LGPLv2.1+ según build, distribuido como ejecutable separado), **souvlaki**, **lofty**, **rfd**, **tokio**, **reqwest** y el resto de los crates listados en `Cargo.lock`.
- Proyecto: <https://github.com/MaxiGP0/RusTidal-desktop>

## English Summary

RusTidal (Tidal Desktop) is an **unofficial** native Windows 10/11 x64 desktop client for TIDAL, written in Rust with egui/eframe and audio playback handled by a separate `mpv.exe`. It is not affiliated with or endorsed by TIDAL. Sign-in uses the OAuth device-code flow in the browser (the app never asks for your TIDAL password). Features include Home mixes, search, library favorites and follows, album/artist views, editable playlists, an editable queue with synced lyrics, Windows media controls (SMTC) and media keys, keyboard shortcuts, live Spanish/English switching with a system default, and persistent window size, session and queue.

Playback prefers lossless FLAC at 16-bit/44.1 kHz with AAC 320 fallback; there is no hi-res, MQA or Atmos support, and the unofficial public client credentials may be revoked by TIDAL at any time. Downloads (FLAC or AAC `.m4a`, tagged with embedded cover art) live under `<Artist>\<Album>\`, are indexed in `downloads.json`, and remain playable offline even when signed out or with an expired token. Pending downloads do **not** resume after closing the app, changing the download folder does not move existing files, and only one active download worker is allowed per profile. Downloads are for personal use only. The project is licensed under **GPL-3.0-or-later**; see `LICENSE` and `THIRD_PARTY_NOTICES.md` for licenses and credits (Riptide, egui, Inter, mpv and Rust crates).
