# RusTidal — Tidal Desktop

Cliente de escritorio nativo para **TIDAL**, escrito en Rust con **egui/eframe** y reproducción de audio mediante **mpv**. Corre únicamente en **Windows 10/11 x64**.

> **Aviso importante:** RusTidal es un cliente **no oficial** y **no está afiliado, patrocinado ni respaldado por TIDAL**. Funciona con endpoints y credenciales públicas de cliente (no oficiales) que TIDAL podría revocar o cambiar en cualquier momento, sin garantía de disponibilidad. Las descargas son para **uso personal**.

## Requisitos

- Windows 10 u 11 x64.
- Una cuenta TIDAL (el plan y la región determinan la calidad disponible).
- [mpv](https://mpv.io) **0.41 o posterior** para el audio (el modelo de seguridad del IPC por *named pipe* depende de los controles de pipe restringido de mpv 0.41+). `scripts\fetch-mpv.ps1` descarga el último build x86_64 de shinchiro en `vendor\mpv\mpv.exe` (rechaza versiones anteriores a 0.41; los candidatos se validan en staging antes de reemplazar el binario) y guarda junto a él `vendor\mpv\PROVENANCE.txt` con la procedencia del binario instalado (release de shinchiro, asset y revisión de la receta, o `winget shinchiro.mpv`). `scripts\build-release.ps1` lo copia, vuelve a validar la copia en staging y registra su versión exacta, el origen upstream y la procedencia en `dist\tidal-desktop\mpv\VERSION.txt`.
- Para compilar: Rust estable con host `x86_64-pc-windows-gnu`, `rustfmt`, `clippy` y MinGW-w64 portable. No hace falta permisos de administrador: `scripts\setup-toolchain.ps1` instala todo en el perfil del usuario, asegura el toolchain `stable-x86_64-pc-windows-gnu` y lo selecciona para este repositorio.
- Opcional: Python 3 sólo si querés regenerar `THIRD_PARTY_LICENSES.txt` (el archivo generado ya está versionado y no hace falta Python para compilar ni para armar la release).

## Instalación y compilación (sin administrador)

Desde la raíz del repositorio, en PowerShell:

```powershell
# 1) Toolchain de usuario: Rust (x86_64-pc-windows-gnu), rustfmt, clippy y MinGW-w64 portable.
#    Si cargo ya existe, asegura/instala el toolchain GNU y lo selecciona para este repo
#    (rustup override set stable-x86_64-pc-windows-gnu; no cambia el default global).
#    Genera .cargo\config.toml (no versionado) apuntando el linker a gcc.exe.
powershell -ExecutionPolicy Bypass -File scripts\setup-toolchain.ps1

# 2) mpv portable (>= 0.41) en vendor\mpv\mpv.exe (build de shinchiro; si falla la descarga, usa winget shinchiro.mpv).
powershell -ExecutionPolicy Bypass -File scripts\fetch-mpv.ps1

# 3) Compilar release (opcional: limitar CPU/RAM con un solo job).
$env:CARGO_BUILD_JOBS = '1'
cargo build --release

# 4) Armar la carpeta lista para ejecutar en dist\tidal-desktop\.
powershell -ExecutionPolicy Bypass -File scripts\build-release.ps1
```

Si `setup-toolchain.ps1` instaló Rust por primera vez, abrí una terminal nueva (o agregá `%USERPROFILE%\.cargo\bin` al `PATH`) antes de usar `cargo`.

**Si ya tenés Rust instalado (por ejemplo con el host MSVC):** `setup-toolchain.ps1` instala el toolchain `stable-x86_64-pc-windows-gnu` si falta, lo selecciona sólo para este repositorio con `rustup override set stable-x86_64-pc-windows-gnu` y después escribe `.cargo\config.toml` con el linker `gcc.exe` de MinGW; tu toolchain por defecto no se toca. El script necesita `rustup`: si encontrás un `cargo` autocontenido sin `rustup`, falla con instrucciones (instalá rustup desde <https://rustup.rs> o quitá ese `cargo` del `PATH`). El equivalente manual, después de correr el script para MinGW y `.cargo\config.toml`, es:

```powershell
rustup toolchain install stable-x86_64-pc-windows-gnu --profile minimal
rustup override set stable-x86_64-pc-windows-gnu   # ejecutado dentro del repositorio
rustup component add --toolchain stable-x86_64-pc-windows-gnu rustfmt clippy
```

Antes de compilar podés confirmar que el repo usa el host GNU con `rustc -vV` (debe decir `host: x86_64-pc-windows-gnu`); `rustup override list` muestra el override del repositorio.

### Rutas de salida

| Ruta | Qué es |
|---|---|
| `target\release\tidal-desktop.exe` | Binario release de `cargo build --release` en este checkout (el host ya es `x86_64-pc-windows-gnu`). Si compilás con `--target x86_64-pc-windows-gnu`, queda en `target\x86_64-pc-windows-gnu\release\tidal-desktop.exe`. |
| `dist\tidal-desktop\tidal-desktop.exe` | Copia release junto a mpv y la documentación, lista para usar. |
| `dist\tidal-desktop\mpv\mpv.exe` | mpv copiado desde `vendor\mpv\mpv.exe` (debe ser 0.41 o posterior). |
| `dist\tidal-desktop\mpv\VERSION.txt` | Versión exacta de mpv empaquetada (derivada de la copia validada en staging), generada por `build-release.ps1`: versión, mínimo requerido, `Version header`, `Upstream mpv source` (commit si la versión tiene sufijo `-g<hash>`, o tag/release `v<versión>` si no lo tiene), procedencia del build leída de `vendor\mpv\PROVENANCE.txt` sólo si su versión coincide con la copia en staging (`Fetch source`, etiqueta/URL/asset de la release de shinchiro y revisión/fuente de la receta, o `winget shinchiro.mpv`) o una línea explícita `Build provenance: not recorded...`, y referencia a la oferta escrita. |
| `dist\tidal-desktop\THIRD_PARTY_NOTICES.md` | Avisos de terceros; incluye la oferta escrita GPLv2 §3(b) y las ubicaciones del código fuente correspondiente de mpv. |
| `dist\tidal-desktop\THIRD_PARTY_LICENSES.txt` | Avisos de copyright y textos de licencias de los 322 crates de Rust usados para compilar/empaquetar el binario. |
| `dist\tidal-desktop\licenses\` | `OFL-Inter.txt` (fuente Inter) y `mpv-Copyright.txt`, `GPL-2.0.txt`, `LGPL-2.1.txt` (mpv, textos completos upstream). |

La carpeta que arma `scripts\build-release.ps1` queda así (≈171 MB; el ejecutable y mpv ocupan casi todo). `THIRD_PARTY_NOTICES.md` (incluido en la release) contiene la oferta escrita GPLv2 §3(b) para obtener el código fuente correspondiente de `mpv\mpv.exe` y las ubicaciones de las fuentes upstream (código de mpv —commit por sufijo `-g<hash>` o tag/release si la versión no tiene sufijo— y receta de build de shinchiro); `mpv\VERSION.txt` registra la versión exacta empaquetada, el `Upstream mpv source` resuelto (commit o tag) y la procedencia del build (o su ausencia explícita). El sidecar `vendor\mpv\PROVENANCE.txt` no se copia a `dist`:

```text
dist\tidal-desktop\
├─ tidal-desktop.exe
├─ mpv\
│  ├─ mpv.exe
│  └─ VERSION.txt
├─ README.md
├─ LICENSE
├─ THIRD_PARTY_NOTICES.md
├─ THIRD_PARTY_LICENSES.txt
└─ licenses\
   ├─ OFL-Inter.txt
   ├─ mpv-Copyright.txt
   ├─ GPL-2.0.txt
   └─ LGPL-2.1.txt
```

**mpv al ejecutar `target\release\tidal-desktop.exe`:** `cargo build --release` no copia mpv, y `scripts\fetch-mpv.ps1` sólo escribe `vendor\mpv\mpv.exe`, que la app **no** busca. La app busca `mpv.exe` en este orden: `<carpeta del exe>\mpv\mpv.exe`, `<carpeta del exe>\mpv.exe`, `%LOCALAPPDATA%\tidal-desktop\mpv\mpv.exe` y `PATH`. Si hay un `mpv.exe` más viejo en una de las primeras rutas (por ejemplo junto al ejecutable), se usa ése antes que el `PATH`. `scripts\build-release.ps1` sólo actualiza `dist\tidal-desktop\mpv\mpv.exe` (más su `VERSION.txt`): **no** copia mpv a `target\release`. Para probar el binario de `target\release` sin armar `dist`, copiá `vendor\mpv\mpv.exe` a `target\release\mpv\mpv.exe` (o a `%LOCALAPPDATA%\tidal-desktop\mpv\mpv.exe`) y reiniciá `target\release\tidal-desktop.exe`; la forma recomendada es ejecutar `dist\tidal-desktop\tidal-desktop.exe`, que ya incluye `mpv\mpv.exe` (>= 0.41) y su `VERSION.txt`.

### Qué hace `scripts\build-release.ps1`

- Verifica que existan `Cargo.toml`, `README.md`, `LICENSE`, `THIRD_PARTY_NOTICES.md`, `THIRD_PARTY_LICENSES.txt`, `assets\fonts\OFL.txt`, `assets\licenses\mpv-Copyright.txt`, `assets\licenses\GPL-2.0.txt`, `assets\licenses\LGPL-2.1.txt` y `vendor\mpv\mpv.exe` (si falta mpv, indica ejecutar `scripts\fetch-mpv.ps1`).
- Ejecuta `vendor\mpv\mpv.exe --version` y exige **mpv 0.41 o posterior** antes de compilar (si es anterior o no se puede leer, falla indicando `fetch-mpv.ps1 -Force`). Después de copiar `vendor\mpv\mpv.exe` al staging, vuelve a ejecutar `--version` sobre la **copia en staging** (`mpv\mpv.exe`), exige de nuevo 0.41 o posterior y deriva de esa copia todos los campos de `mpv\VERSION.txt`: versión, mínimo requerido, `Version header`, `Upstream mpv source` (commit si aparece el sufijo `-g<hash>`, o tag/release `v<versión>` si la versión no tiene sufijo) y referencia a la oferta escrita GPLv2 §3(b) de `THIRD_PARTY_NOTICES.md`. También lee el sidecar opcional `vendor\mpv\PROVENANCE.txt` (UTF-8 acotado, campos de una línea): sólo lo acepta si su versión/header coincide con la copia validada en staging y entonces escribe en `VERSION.txt` la fuente de fetch, etiqueta/URL/asset de la release de shinchiro y revisión/fuente de la receta (o `Fetch source: winget shinchiro.mpv`); si falta, es inválido o no coincide, avisa y escribe `Build provenance: not recorded for this copy (pre-existing/manual/winget copy without provenance; re-run scripts\fetch-mpv.ps1 -Force to record release tag, asset and build recipe revision)`. El sidecar no se copia a `dist`. Si la copia en staging no es válida (por ejemplo, si `vendor\mpv\mpv.exe` cambió durante el build), falla con un mensaje claro sin publicar y el bloque `finally` limpia el staging.
- Ejecuta `cargo build --release --message-format=json-render-diagnostics` desde la raíz del repo con la decodificación de consola en UTF-8 (la restaura al terminar) para tolerar rutas con caracteres no ASCII; si `CARGO_BUILD_JOBS` no está definido, usa `1`. Si el build falla, corta con error.
- Obtiene la ruta del ejecutable desde el propio reporte de cargo, así respeta `[build] target` o `CARGO_BUILD_TARGET` aunque exista un `target\release\tidal-desktop.exe` viejo y aunque el build no haya tenido que recompilar; verifica que el archivo exista y no esté vacío, y falla si cargo no reporta el artefacto.
- Arma cada release en un directorio de *staging* único dentro de `dist\` (copia el ejecutable, `mpv\mpv.exe`, `mpv\VERSION.txt`, `README.md`, `LICENSE`, `THIRD_PARTY_NOTICES.md`, `THIRD_PARTY_LICENSES.txt` y `licenses\*`) y verifica que los 11 archivos existan y no estén vacíos.
- Bajo un lock exclusivo entre procesos (`dist\.release.lock`), intercambia el staging por `dist\tidal-desktop` como una unidad. Antes de mover la carpeta anterior a un backup `.old-*`, escribe la ruta de ese backup en el marcador durable `dist\.publish-backup.txt` (UTF-8); si el intercambio falla, restaura el backup y borra el marcador, y si tiene éxito borra el backup y recién entonces elimina el marcador. Al inicio de cada ejecución (y otra vez bajo el lock de publicación) recupera automáticamente una publicación interrumpida: si faltara `dist\tidal-desktop` y el backup registrado es una release válida, lo restaura; si la release final es válida, la conserva y limpia backup/marcador; si nada es válido, falla indicando las rutas para recuperación manual. Si la recuperación no puede terminar (por ejemplo, el backup viejo no se puede borrar porque un archivo está bloqueado, o falla el borrado del marcador), **detiene la publicación con error** y conserva el backup y el marcador intactos para no sobrescribir la referencia de recuperación. Dos ejecuciones simultáneas no pueden mezclar archivos: la carpeta final siempre sale completa de una sola ejecución.
- Imprime el árbol resultante con tamaños y la versión de mpv empaquetada (la de la copia en staging). Se puede invocar desde cualquier directorio (resuelve la raíz del repo desde la ubicación del script y usa rutas literales, aptas para nombres con `[corchetes]` o acentos). `dist\` y `vendor\` están en `.gitignore`: no se versionan.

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

- **«No se encontró mpv»** (aviso al intentar reproducir): falta mpv o no está en las rutas que busca la app. La app busca `mpv.exe` en este orden de prioridad: `<carpeta del exe>\mpv\mpv.exe`, `<carpeta del exe>\mpv.exe`, `%LOCALAPPDATA%\tidal-desktop\mpv\mpv.exe` y, recién al final, las carpetas del `PATH`. Ojo: `scripts\fetch-mpv.ps1` descarga mpv **0.41+** en `vendor\mpv\mpv.exe`, pero la app **no busca** en `vendor\`. Después de ejecutarlo, elegí una de estas opciones:
  - ejecutar `powershell -ExecutionPolicy Bypass -File scripts\build-release.ps1` y usar `dist\tidal-desktop\tidal-desktop.exe` (la release copia `mpv\mpv.exe` y su `VERSION.txt`);
  - para el build de `target\release`, copiar `vendor\mpv\mpv.exe` a `target\release\mpv\mpv.exe` (o a `%LOCALAPPDATA%\tidal-desktop\mpv\mpv.exe`);
  - o instalar `shinchiro.mpv` (0.41+) y asegurarte de que `mpv.exe` esté en el `PATH` (sólo se usa si no hay una copia en las rutas anteriores).
  Si tenías un mpv anterior a 0.41, ejecutá `scripts\fetch-mpv.ps1 -Force` (el script de fetch tampoco reutiliza versiones viejas): eso actualiza **sólo** `vendor\mpv\mpv.exe` (y su `PROVENANCE.txt`), no las copias que están junto al ejecutable de la app. Si hay un `mpv.exe` viejo en una ruta de mayor prioridad, actuá según el ejecutable que uses:
  - **`dist\tidal-desktop\tidal-desktop.exe`:** volvé a ejecutar `powershell -ExecutionPolicy Bypass -File scripts\build-release.ps1` (actualiza `dist\tidal-desktop\mpv\mpv.exe` y su `VERSION.txt`, no otras copias) o reemplazá `dist\tidal-desktop\mpv\mpv.exe` por el nuevo `vendor\mpv\mpv.exe`, y reiniciá el ejecutable de `dist`.
  - **`target\release\tidal-desktop.exe`:** `scripts\build-release.ps1` **no** copia mpv a `target\release`; si ahí queda un mpv viejo (`target\release\mpv\mpv.exe` o `target\release\mpv.exe`), ese ejecutable lo seguirá usando aunque rearmes la release. Reemplazá esa copia de mayor prioridad por el nuevo `vendor\mpv\mpv.exe` y reiniciá `target\release\tidal-desktop.exe`; la alternativa es lanzar/reiniciar el ejecutable rearmado `dist\tidal-desktop\tidal-desktop.exe` (que sí usa el mpv actualizado de `dist`).
  Instalar o actualizar mpv en el `PATH` no reemplaza una copia vieja junto a la app porque las rutas del ejecutable se buscan antes que el `PATH`.
- **Release interrumpida durante `scripts\build-release.ps1`:** si el proceso se corta mientras reemplaza `dist\tidal-desktop`, queda el marcador `dist\.publish-backup.txt` con la ruta del backup `.old-*`. Volver a ejecutar `scripts\build-release.ps1` recupera el estado automáticamente al inicio (restaura el backup si falta `dist\tidal-desktop`, o conserva la release válida y limpia el backup/marcador viejos) y después arma la nueva release. Si la recuperación no puede completarse (por ejemplo, el backup viejo está bloqueado y no se puede borrar, o falla el borrado del marcador), el script **se detiene con error antes de publicar** y deja intactos el backup y el marcador: verificá que `dist\tidal-desktop` esté completa, liberá el bloqueo/eliminá el backup viejo (o reintentá) y volvé a ejecutar `scripts\build-release.ps1`. Como alternativa manual: si `dist\tidal-desktop` no existe, renombrar a `dist\tidal-desktop` la carpeta `.old-*` indicada en `dist\.publish-backup.txt` y borrar el marcador; si la carpeta final existe y el marcador quedó huérfano, comprobar que la release esté completa (los 11 archivos) y recién entonces borrar el marcador y el backup `.old-*` si ya no hace falta.
- **Sesión expirada o rechazada:** la app vuelve a la vista de inicio de sesión; autorizá de nuevo con el código de dispositivo. Si sólo venció el *access token* y el *refresh token* sigue vigente, la renovación es automática (incluso si la app arrancó sin red y la conexión volvió después). Para cerrar sesión: **Ajustes → Cuenta → Cerrar sesión** (conserva descargas completadas y preferencias; cancela descargas pendientes y limpia la cola y la reproducción).
- **Sin conexión:** Inicio, Buscar, Biblioteca, Playlists y streaming necesitan red; aparece el banner **Sin conexión**. **Descargas** reproduce lo descargado sin red ni sesión. Comprobá tu conexión y reintentá.
- **«Las descargas no están disponibles. Puede que otra instancia esté usando este perfil.»:** hay otra instancia de RusTidal (o un proceso que retiene `downloads.json.worker.lock`) usando el mismo perfil. Cerrá las demás instancias y reiniciá la app.
- **Una descarga falló o quedó cancelada:** los parciales se limpian; podés volver a encolarla desde el menú. Si cerraste la app, las descargas pendientes no se retoman solas.
- **Caché de portadas:** en **Ajustes → Almacenamiento** se ve el tamaño usado y se puede **Borrar caché** (la app sólo borra archivos de portada propios; no toca tus descargas).
- **`cargo` no se reconoce o el build falla buscando el linker MSVC:** abrí una terminal nueva después de `setup-toolchain.ps1` o agregá `%USERPROFILE%\.cargo\bin` al `PATH`. Verificá que exista `.cargo\config.toml` (lo genera `setup-toolchain.ps1`; no se versiona) y que el repo use el host GNU: `rustc -vV` debe mostrar `host: x86_64-pc-windows-gnu` y `rustup override list` debe listar este repositorio con `stable-x86_64-pc-windows-gnu`. Si tenías Rust MSVC, volvé a correr `setup-toolchain.ps1` (instala y selecciona el toolchain GNU para el repo) o ejecutá a mano `rustup toolchain install stable-x86_64-pc-windows-gnu --profile minimal` y `rustup override set stable-x86_64-pc-windows-gnu` dentro del repositorio. Si `setup-toolchain.ps1` indica que hay un `cargo` sin `rustup`, instalá rustup desde <https://rustup.rs> o quitá ese `cargo` del `PATH`.
- **Logs:** están en `%LOCALAPPDATA%\tidal-desktop\logs\tidal-desktop.log.AAAA-MM-DD`. Para más detalle, abrí una terminal de PowerShell, definí `$env:TIDAL_DESKTOP_LOG = 'debug'` (o `'info'`) y lanzá la app desde esa misma terminal, por ejemplo `& .\dist\tidal-desktop\tidal-desktop.exe` o `Start-Process .\dist\tidal-desktop\tidal-desktop.exe`. La variable sólo aplica a los procesos lanzados desde esa ventana; se quita con `Remove-Item Env:TIDAL_DESKTOP_LOG` (en `cmd.exe` sería `set TIDAL_DESKTOP_LOG=debug`). Los logs no incluyen tokens ni secretos.

## Tests y verificación (desarrollo)

Desde la raíz del repositorio:

```powershell
$env:CARGO_BUILD_JOBS = '1'   # opcional: limita CPU/RAM
cargo fetch                   # con red, una vez: cachea las dependencias para poder correr offline después
cargo fmt --all -- --check
cargo test
cargo clippy --all-targets
powershell -ExecutionPolicy Bypass -File scripts\build-release.ps1
```

- `cargo test` no usa la red durante su ejecución: usa fixtures JSON y `wiremock`; si existe `vendor\mpv\mpv.exe` (0.41+), también se ejecutan las pruebas de integración locales del reproductor contra mpv real (archivos de audio silenciosos generados en el momento). No hay pruebas automáticas contra TIDAL. **Para trabajar sin conexión**, la primera vez Cargo necesita descargar las dependencias de crates.io: ejecutá `cargo fetch` (o `cargo build` / `cargo test`) con conexión antes de desconectarte; después podés correr `cargo test --offline`.
- `cargo fmt --all` formatea; `cargo clippy --all-targets` analiza todos los targets.
- `scripts\build-release.ps1` compila release y arma `dist\tidal-desktop\` (en staging + swap atómico bajo lock con marcador de recuperación que detiene la publicación si no puede completar la limpieza; incluye mpv validado en staging, `mpv\VERSION.txt` derivado de esa copia con `Upstream mpv source` commit/tag y procedencia validada contra el staging o su línea explícita de no registrada, `THIRD_PARTY_LICENSES.txt`, `THIRD_PARTY_NOTICES.md` con la oferta escrita GPLv2 §3(b) de mpv y `licenses\*`; no copia `PROVENANCE.txt` a `dist`); después podés ejecutar `dist\tidal-desktop\tidal-desktop.exe` para la verificación manual. Si cambia `Cargo.lock` o se agrega/quita una dependencia, regenerá los avisos con `python scripts\generate_third_party_licenses.py` (requiere Python 3 y las fuentes de los crates en la caché de Cargo; `--check` verifica que `THIRD_PARTY_LICENSES.txt` esté al día).

## Licencia y créditos

RusTidal se publica bajo **GNU General Public License v3.0 o posterior** (`GPL-3.0-or-later`). El texto completo está en [`LICENSE`](LICENSE). Los avisos y textos de terceros están en [`THIRD_PARTY_NOTICES.md`](THIRD_PARTY_NOTICES.md) (resumen, componentes no-Rust, ubicaciones de las fuentes upstream de mpv y la **oferta escrita GPLv2 §3(b)** para obtener el código fuente correspondiente del `mpv\mpv.exe` empaquetado) y [`THIRD_PARTY_LICENSES.txt`](THIRD_PARTY_LICENSES.txt) (avisos de copyright, autores, licencias SPDX y textos completos de los 322 crates de Rust usados para compilar/empaquetar el binario, con textos deduplicados). La release copia ambos archivos (incluida la oferta escrita) y suma `licenses\OFL-Inter.txt` (Inter), `licenses\mpv-Copyright.txt`, `licenses\GPL-2.0.txt` y `licenses\LGPL-2.1.txt` (mpv, textos completos upstream), además de `mpv\VERSION.txt` con la versión exacta empaquetada, el `Upstream mpv source` (commit si la versión tiene sufijo `-g<hash>`, o tag/release si no lo tiene) y la procedencia del build obtenida de `vendor\mpv\PROVENANCE.txt` cuando coincide con la copia en staging (etiqueta/asset/revisión de shinchiro o `winget shinchiro.mpv`), o la indicación explícita de que no está registrada; `THIRD_PARTY_NOTICES.md` explica ambas búsquedas de fuente y la procedencia.

- **Riptide** (Fezzik the Giant, GPL-3.0, <https://github.com/fezzik-the-giant/riptide>): referencia de autenticación, endpoints y parsers de la API de TIDAL; este proyecto adapta esa lógica y por eso es GPL-3.0.
- **tidalapi / tiddl**: origen de las credenciales públicas de cliente usadas por la app (no oficiales; TIDAL puede revocarlas).
- **egui / eframe / egui_extras** (MIT OR Apache-2.0), **Inter** (SIL OFL 1.1, <https://github.com/rsms/inter>), **mpv** (0.41+; GPLv2+ / LGPLv2.1+ según build, distribuido como ejecutable separado con sus textos completos en `licenses\`, su versión en `mpv\VERSION.txt` y la oferta escrita de código fuente correspondiente GPLv2 §3(b) en `THIRD_PARTY_NOTICES.md`), **souvlaki**, **lofty**, **rfd**, **tokio**, **reqwest** y el resto de los crates listados en `THIRD_PARTY_LICENSES.txt` / `Cargo.lock`.
- Proyecto: <https://github.com/MaxiGP0/RusTidal-desktop>

## English Summary

RusTidal (Tidal Desktop) is an **unofficial** native Windows 10/11 x64 desktop client for TIDAL, written in Rust with egui/eframe and audio playback handled by a separate `mpv.exe`. It is not affiliated with or endorsed by TIDAL. Sign-in uses the OAuth device-code flow in the browser (the app never asks for your TIDAL password). Features include Home mixes, search, library favorites and follows, album/artist views, editable playlists, an editable queue with synced lyrics, Windows media controls (SMTC) and media keys, keyboard shortcuts, live Spanish/English switching with a system default, and persistent window size, session and queue.

Playback prefers lossless FLAC at 16-bit/44.1 kHz with AAC 320 fallback; there is no hi-res, MQA or Atmos support, and the unofficial public client credentials may be revoked by TIDAL at any time. Downloads (FLAC or AAC `.m4a`, tagged with embedded cover art) live under `<Artist>\<Album>\`, are indexed in `downloads.json`, and remain playable offline even when signed out or with an expired token. Pending downloads do **not** resume after closing the app, changing the download folder does not move existing files, and only one active download worker is allowed per profile. Downloads are for personal use only. The project is licensed under **GPL-3.0-or-later**. The release bundles the complete third-party notices: `LICENSE`, `THIRD_PARTY_NOTICES.md`, `THIRD_PARTY_LICENSES.txt` (copyright notices, authors, repository, SPDX licenses and full license texts for all 322 Rust crates used to build the packaged binary), the Inter OFL text and mpv's upstream copyright/GPL-2.0/LGPL-2.1 texts, plus `mpv\VERSION.txt` recording the exact packaged mpv version (0.41 or newer), derived from the staged binary. `mpv\VERSION.txt` resolves the upstream mpv source in both supported lookup paths: a `-g<hash>` suffix (for example `v0.42.0-3-g902818753`) maps to commit `902818753` at <https://github.com/mpv-player/mpv/commit/902818753>, while a suffix-free version (for example `mpv 0.41.0`, normalized `v0.41.0`) maps to upstream tag/release `v0.41.0` at <https://github.com/mpv-player/mpv/releases/tag/v0.41.0> with no commit lookup. Build provenance is recorded in `mpv\VERSION.txt` from the optional `vendor\mpv\PROVENANCE.txt` sidecar only when its recorded version/header matches the staged binary: shinchiro fetch source with release tag, release URL, asset name and best-effort build-recipe revision (dereferencing annotated tags, `unresolved` plus tag URL on failure), or `winget shinchiro.mpv` for the fallback; if the sidecar is missing, invalid or stale, `VERSION.txt` instead states explicitly `Build provenance: not recorded...`, and the sidecar is never copied into `dist`. `THIRD_PARTY_NOTICES.md` ships the **GPLv2 section 3(b) written offer** (valid for at least three years) to provide the Corresponding Source of the exact packaged mpv build and its GPL-covered dependencies on physical media, with the upstream source locations: mpv (<https://github.com/mpv-player/mpv>, commit or tag as resolved in `mpv\VERSION.txt`) and the shinchiro build recipe/dependency sources (<https://github.com/shinchiro/mpv-winbuild-cmake>). See those files for credits (Riptide, egui, Inter, mpv and Rust crates).
