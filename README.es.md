# RusTidal — Tidal Desktop

Cliente de escritorio nativo para **TIDAL**, escrito en Rust con **egui/eframe** y reproducción de audio mediante **mpv**. Corre en **Windows 10/11 x64** (instalador por usuario con actualizaciones automáticas, o compilación desde fuente), **Linux x86_64** (tarball de release o compilación desde fuente) y **macOS** (compilación desde fuente; todavía sin asset precompilado para macOS). CI cubre `ubuntu-latest`, `windows-latest` y `macos-latest`.

[English](README.md) | Español

[![CI](https://github.com/MaxiGP0/RusTidal-desktop/actions/workflows/ci.yml/badge.svg)](https://github.com/MaxiGP0/RusTidal-desktop/actions/workflows/ci.yml)

> **Aviso importante:** RusTidal es un cliente **no oficial** y **no está afiliado, patrocinado ni respaldado por TIDAL**. Funciona con endpoints y credenciales públicas de cliente (no oficiales) que TIDAL podría revocar o cambiar en cualquier momento, sin garantía de disponibilidad. Las descargas son para **uso personal**.

## Requisitos

- Windows 10/11 x64 (instalador o compilación desde fuente), Linux x86_64 (tarball de release o compilación desde fuente) o macOS (compilación desde fuente).
- Una cuenta TIDAL (el plan y la región determinan la calidad disponible).
- [mpv](https://mpv.io) **0.41 o posterior en todos los sistemas** para el audio. En Windows, `scripts\fetch-mpv.ps1` descarga el último build x86_64 de shinchiro en `vendor\mpv\mpv.exe` (rechaza versiones anteriores a 0.41; los candidatos se validan en staging antes de reemplazar el binario) y guarda `vendor\mpv\PROVENANCE.txt` con la procedencia del binario instalado (release de shinchiro, asset y revisión de la receta, o `winget shinchiro.mpv`); `scripts\build-release.ps1` lo copia, vuelve a validar la copia en staging y registra versión, origen upstream y procedencia en `dist\tidal-desktop\mpv\VERSION.txt`. En Linux y macOS, instalá mpv 0.41+ con el gestor de paquetes, Homebrew (`brew install mpv`) o un build/fuente más nuevo si el paquete de la distro es más viejo, y verificá que `mpv --version` informe 0.41 o posterior; la app busca las rutas Unix indicadas en [Solución de problemas](#solución-de-problemas), y el empaquetado de Windows sigue exigiendo mpv >= 0.41 (CI no instala ni valida mpv; los tests con mpv real se omiten si el binario vendorizado no está). En Unix, mpv debe ser un ejecutable directo o un wrapper que haga `exec`, de modo que el proceso que escucha en el socket IPC sea el hijo lanzado por la app (los wrappers que lanzan mpv como hijo separado se rechazan mediante la verificación de PID del peer, y la app mata el grupo de procesos del hijo si falla; los candidatos no ejecutables de las rutas de búsqueda se omiten). El aislamiento del IPC depende del sistema: los named pipes de Windows se apoyan en los controles de pipe restringido de mpv 0.41+, mientras que Unix usa un directorio privado 0700 para el socket Unix (`$XDG_RUNTIME_DIR/tidal-desktop/mpv-<pid>.sock` o un directorio temporal privado) cuya identidad de directorio preparado queda fijada para la limpieza por descriptor al salir y la eliminación de sockets viejos antes de relanzar.
- **Compilación en Windows:** Rust estable con host `x86_64-pc-windows-gnu`, `rustfmt`, `clippy` y MinGW-w64 portable. No hace falta permisos de administrador: `scripts\setup-toolchain.ps1` instala todo en el perfil del usuario, asegura el toolchain `stable-x86_64-pc-windows-gnu` y lo selecciona para este repositorio; compilá con `cargo build --release` y, opcionalmente, armá el `dist` de 12 archivos con `scripts\build-release.ps1`. Para armar el instalador por usuario (`scripts\build-installer.ps1`) también hace falta Inno Setup 6.3+ (`ISCC.exe` en el `PATH` o instalado en la ubicación por defecto por usuario/del sistema).
- **Compilación en Linux:** Rust estable (`rustup`), `rustfmt`, `clippy` y los paquetes de sistema usados por CI: `libdbus-1-dev libegl1-mesa-dev libgl1-mesa-dev libwayland-dev libx11-dev libxcursor-dev libxi-dev libxkbcommon-dev libxrandr-dev pkg-config`; compilá con `cargo build --release`.
- **Compilación en macOS:** Rust estable (`rustup`), `rustfmt`, `clippy` y Xcode Command Line Tools/frameworks (sin paquetes extra); compilá con `cargo build --release`.
- Opcional: Python 3 sólo para regenerar `THIRD_PARTY_LICENSES.txt` (el archivo de avisos de Windows ya está versionado, así que no hace falta Python para compilar, armar ni firmar la release de Windows; el job de release de Linux ejecuta el generador para producir los avisos específicos del tarball).

## Instalación y compilación

Los scripts auxiliares de PowerShell, el empaquetador `dist` de 12 archivos y el armado del instalador de Windows son sólo para Windows; el workflow de release corre en `windows-latest` (instalador y manifiesto firmado) y `ubuntu-latest` (tarball de Linux). En macOS compilá directamente con Cargo (todavía sin asset precompilado).

### Instalador de Windows y releases

La instalación recomendada en Windows es el instalador por usuario publicado en [GitHub Releases](https://github.com/MaxiGP0/RusTidal-desktop/releases/latest):

1. Ejecutá `RusTidal-Setup-<versión>.exe` (sin permisos de administrador). Instala en `%LOCALAPPDATA%\Programs\RusTidal`, copia los 12 archivos de la release (incluido el mpv >= 0.41 empaquetado), deja `installer.marker` junto a `tidal-desktop.exe`, agrega un acceso directo al menú Inicio (más uno opcional en el escritorio) y registra un desinstalador en Configuración > Aplicaciones de Windows; los datos de usuario (`config.json`, sesión, descargas, caché) quedan fuera de la carpeta de instalación y se conservan al desinstalar. El instalador se arma con Inno Setup (`installer\rustidal.iss`) y no está firmado con un certificado comercial de firma de código, así que SmartScreen puede advertir sobre un editor desconocido.
2. **Actualizaciones automáticas (builds de Windows instaladas):** al iniciar, si **Ajustes > Actualizaciones > Buscar actualizaciones automáticamente** está activado (por defecto; `prefs.auto_update` en `config.json`), la app descarga `latest.json` y `latest.json.sig` de la última release de GitHub, verifica la firma Ed25519 con la clave pública embebida sobre los bytes exactos del manifiesto, exige una versión semver estrictamente más nueva, baja el asset del instalador a `%LOCALAPPDATA%\tidal-desktop\updates\`, hace cumplir el tamaño en bytes y el SHA-256 del manifiesto (un archivo `.part` nunca se convierte en el instalador final si hay error), y cierra la app para guardar preferencias/sesión y lanzar el instalador de forma desacoplada con `/VERYSILENT /SUPPRESSMSGBOXES /NORESTART /CLOSEAPPLICATIONS /AUTOUPDATE=1`; después de instalar, el instalador relanza la app actualizada (también para la acción manual **Reiniciar e instalar**). **Ajustes > Actualizaciones > Buscar actualizaciones** hace la misma comprobación a mano; en builds de Windows instaladas verifica la descarga y ofrece **Reiniciar e instalar** en lugar de cerrar sola. Si hay una descarga de medios activa o en cola cuando una actualización automática queda lista, la app no se cierra y ofrece **Reiniciar e instalar**; el instalador sólo se entrega después de guardar las preferencias, el estado de inicio de sesión y la sesión de reproducción. Las builds que no instaló este instalador (carpeta `dist` portable, Linux, macOS) nunca descargan ni se autoinstalan; informan la versión nueva y ofrecen **Abrir página de versiones**. Desactivar la búsqueda automática cancela un cierre automático pendiente y convierte una actualización en curso en la opción manual **Reiniciar e instalar**; las comprobaciones manuales siguen disponibles y los fallos automáticos se registran en el log sin interrumpir el arranque. `TIDAL_DESKTOP_FORCE_INSTALLED=1` fuerza la elegibilidad de instalador en Windows para pruebas.
3. **Automatización de releases y firma:** al pushear un tag `vX.Y.Z` corre `.github/workflows/release.yml`, que exige que el tag coincida con la versión de `Cargo.toml`, ejecuta los tests, descarga el artefacto mpv fijado en `scripts\mpv-pin.json` (SHA-256 del archivo y de `mpv.exe` verificados antes de extraer/ejecutar; sin fallback sin pin), descarga las herramientas fijadas 7-Zip e Inno Setup de `scripts\release-tools-pin.json` (SHA-256 verificado), corre `scripts\build-release.ps1`, arma el instalador y lo prueba en silencio (incluida la ruta de relanzamiento con `/AUTOUPDATE=1`), luego firma `latest.json` con el binario `sign_release_manifest` del repositorio (compilado con las mismas dependencias Rust fijadas por Cargo.lock; el paso de firma no instala paquetes sin fijar) usando el secreto del repositorio `UPDATER_SIGNING_KEY` (base64 de la semilla Ed25519 de 32 bytes; nunca se commitea; la clave pública correspondiente está embebida en `src\updater.rs`) y prepara el instalador, `latest.json` y `latest.json.sig`; un job paralelo en `ubuntu-latest` instala las dependencias de build de Linux, ejecuta `cargo test --locked`, compila `tidal-desktop` y empaqueta `RusTidal-<versión>-linux-x86_64.tar.gz` junto con su checksum `.sha256` (binario, ambos README, `LICENSE`, avisos y `licenses/`). Un job final de publicación adjunta los assets de Windows y Linux a la release de GitHub. macOS no tiene asset precompilado (compilación desde fuente). La descarga manual desde la página de releases sigue disponible.

### Windows desde fuente (PowerShell, sin administrador)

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

# 5) Opcional: armar el instalador por usuario desde dist\tidal-desktop (requiere Inno Setup 6.3+).
powershell -ExecutionPolicy Bypass -File scripts\build-installer.ps1 -Version 0.6.0
```

`scripts\build-installer.ps1 -Version X.Y.Z` necesita el `dist\tidal-desktop` de 12 archivos del paso 4 e Inno Setup 6.3+; genera `dist\RusTidal-Setup-X.Y.Z.exe`.

Si `setup-toolchain.ps1` instaló Rust por primera vez, abrí una terminal nueva (o agregá `%USERPROFILE%\.cargo\bin` al `PATH`) antes de usar `cargo`.

**Si ya tenés Rust instalado (por ejemplo con el host MSVC):** `setup-toolchain.ps1` instala el toolchain `stable-x86_64-pc-windows-gnu` si falta, lo selecciona sólo para este repositorio con `rustup override set stable-x86_64-pc-windows-gnu` y después escribe `.cargo\config.toml` con el linker `gcc.exe` de MinGW; tu toolchain por defecto no se toca. El script necesita `rustup`: si encontrás un `cargo` autocontenido sin `rustup`, falla con instrucciones (instalá rustup desde <https://rustup.rs> o quitá ese `cargo` del `PATH`). El equivalente manual, después de correr el script para MinGW y `.cargo\config.toml`, es:

```powershell
rustup toolchain install stable-x86_64-pc-windows-gnu --profile minimal
rustup override set stable-x86_64-pc-windows-gnu   # ejecutado dentro del repositorio
rustup component add --toolchain stable-x86_64-pc-windows-gnu rustfmt clippy
```

Antes de compilar podés confirmar que el repo usa el host GNU con `rustc -vV` (debe decir `host: x86_64-pc-windows-gnu`); `rustup override list` muestra el override del repositorio.

### Linux y macOS (cargo)

```bash
# Linux (ejemplo Debian/Ubuntu): dependencias de build + mpv >= 0.41
sudo apt-get update
sudo apt-get install -y libdbus-1-dev libegl1-mesa-dev libgl1-mesa-dev libwayland-dev libx11-dev libxcursor-dev libxi-dev libxkbcommon-dev libxrandr-dev pkg-config mpv
mpv --version   # debe ser 0.41 o posterior
# macOS: Xcode Command Line Tools; instalá Rust y mpv >= 0.41 (p. ej. brew install mpv o rustup)
rustup component add rustfmt clippy
cargo build --release
target/release/tidal-desktop
```

- Si el paquete `mpv` de tu distribución es anterior a 0.41, instalá un build más nuevo (release oficial, Homebrew, otra fuente de paquetes o compilación desde fuente) y asegurate de que `mpv --version` informe 0.41 o posterior.
- En Linux y macOS, mpv también puede colocarse en `<exe_dir>/mpv/mpv`, junto al binario (`target/release/mpv/mpv` o `target/release/mpv`) o bajo el directorio de datos administrado (ver el orden de búsqueda Unix en [Rutas de salida](#rutas-de-salida)).
- `scripts\setup-toolchain.ps1`, `scripts\fetch-mpv.ps1` y `scripts\build-release.ps1` siguen siendo auxiliares sólo para Windows; Linux y macOS compilan con `cargo`, y el workflow de release empaqueta el binario de Linux como tarball (macOS todavía no tiene asset precompilado).

### Tarball de Linux

GitHub Releases también publica `RusTidal-<versión>-linux-x86_64.tar.gz` con un checksum `.sha256` (compilado en `ubuntu-latest`). El archivo contiene `tidal-desktop`, `README.md`, `README.es.md`, `LICENSE`, `THIRD_PARTY_NOTICES.md`, `licenses/` y un `THIRD_PARTY_LICENSES.txt` generado para `x86_64-unknown-linux-gnu` al empaquetar. `mpv` 0.41+ **no** se empaqueta en Linux: instalalo con el gestor de paquetes (ver Requisitos arriba), luego extraé y ejecutá:

```bash
# Usá la versión que descargaste (0.6.0 para esta release):
sha256sum -c RusTidal-0.6.0-linux-x86_64.tar.gz.sha256
tar -xzf RusTidal-0.6.0-linux-x86_64.tar.gz
./RusTidal-0.6.0-linux-x86_64/tidal-desktop
```

Las builds de Linux consultan el manifiesto firmado de actualizaciones pero no se autoinstalan: cuando hay una versión nueva ofrecen **Abrir página de versiones**.

### Rutas de salida

| Ruta | Qué es |
|---|---|
| `target\release\tidal-desktop.exe` | Binario release de Windows de `cargo build --release` en este checkout (el host ya es `x86_64-pc-windows-gnu`). Si compilás con `--target x86_64-pc-windows-gnu`, queda en `target\x86_64-pc-windows-gnu\release\tidal-desktop.exe`. |
| `target/release/tidal-desktop` | Binario release de Linux/macOS de `cargo build --release`; el workflow de release empaqueta el binario Linux x86_64 como `RusTidal-<versión>-linux-x86_64.tar.gz` (macOS no tiene asset precompilado). |
| `dist\tidal-desktop\tidal-desktop.exe` | Copia release de Windows junto a mpv y la documentación, lista para usar. |
| `dist\RusTidal-Setup-<versión>.exe` | Instalador de Windows por usuario de `scripts\build-installer.ps1` (Inno Setup; incluye los 12 archivos de la release más `installer.marker`, acceso directo al menú Inicio y desinstalador). |
| `dist\tidal-desktop\mpv\mpv.exe` | mpv copiado desde `vendor\mpv\mpv.exe` (debe ser 0.41 o posterior). |
| `dist\tidal-desktop\mpv\VERSION.txt` | Versión exacta de mpv empaquetada (derivada de la copia validada en staging), generada por `build-release.ps1`: versión, mínimo requerido, `Version header`, `Upstream mpv source` (commit si la versión tiene sufijo `-g<hash>`, o tag/release `v<versión>` si no lo tiene), procedencia del build leída de `vendor\mpv\PROVENANCE.txt` sólo si su versión coincide con la copia en staging (`Fetch source`, etiqueta/URL/asset de la release de shinchiro y revisión/fuente de la receta, o `winget shinchiro.mpv`) o una línea explícita `Build provenance: not recorded...`, y referencia a la oferta escrita. |
| `dist\tidal-desktop\THIRD_PARTY_NOTICES.md` | Avisos de terceros; incluye la oferta escrita GPLv2 §3(b) y las ubicaciones del código fuente correspondiente de mpv. |
| `dist\tidal-desktop\THIRD_PARTY_LICENSES.txt` | Avisos de copyright y textos completos de licencias de los 341 crates de Rust resueltos para el target Windows empaquetado. |
| `dist\tidal-desktop\licenses\` | `OFL-Inter.txt` (fuente Inter) y `mpv-Copyright.txt`, `GPL-2.0.txt`, `LGPL-2.1.txt` (mpv, textos completos upstream). |

En Windows, la carpeta que arma `scripts\build-release.ps1` queda así (≈171 MB; el ejecutable y mpv ocupan casi todo). `THIRD_PARTY_NOTICES.md` (incluido en la release) contiene la oferta escrita GPLv2 §3(b) para obtener el código fuente correspondiente de `mpv\mpv.exe` y las ubicaciones de las fuentes upstream (código de mpv —commit por sufijo `-g<hash>` o tag/release si la versión no tiene sufijo— y receta de build de shinchiro); `mpv\VERSION.txt` registra la versión exacta empaquetada, el `Upstream mpv source` resuelto (commit o tag) y la procedencia del build (o su ausencia explícita). El sidecar `vendor\mpv\PROVENANCE.txt` no se copia a `dist`:

```text
dist\tidal-desktop\
├─ tidal-desktop.exe
├─ mpv\
│  ├─ mpv.exe
│  └─ VERSION.txt
├─ README.md
├─ README.es.md
├─ LICENSE
├─ THIRD_PARTY_NOTICES.md
├─ THIRD_PARTY_LICENSES.txt
└─ licenses\
   ├─ OFL-Inter.txt
   ├─ mpv-Copyright.txt
   ├─ GPL-2.0.txt
   └─ LGPL-2.1.txt
```

**mpv al ejecutar `target\release\tidal-desktop.exe` (Windows):** `cargo build --release` no copia mpv, y `scripts\fetch-mpv.ps1` sólo escribe `vendor\mpv\mpv.exe`, que la app **no** busca. La app busca `mpv.exe` en este orden: `<carpeta del exe>\mpv\mpv.exe`, `<carpeta del exe>\mpv.exe`, `%LOCALAPPDATA%\tidal-desktop\mpv\mpv.exe` y `PATH`. Si hay un `mpv.exe` más viejo en una de las primeras rutas (por ejemplo junto al ejecutable), se usa ése antes que el `PATH`. `scripts\build-release.ps1` sólo actualiza `dist\tidal-desktop\mpv\mpv.exe` (más su `VERSION.txt`): **no** copia mpv a `target\release`. Para probar el binario de `target\release` sin armar `dist`, copiá `vendor\mpv\mpv.exe` a `target\release\mpv\mpv.exe` (o a `%LOCALAPPDATA%\tidal-desktop\mpv\mpv.exe`) y reiniciá `target\release\tidal-desktop.exe`; la forma recomendada es ejecutar `dist\tidal-desktop\tidal-desktop.exe`, que ya incluye `mpv\mpv.exe` (>= 0.41) y su `VERSION.txt`.

**mpv en Linux y macOS:** la app busca `mpv` (sin `.exe`) en este orden: `<exe_dir>/mpv/mpv`, `<exe_dir>/mpv` (archivo regular), `<data_local_dir>/tidal-desktop/mpv/mpv` (`~/.local/share/tidal-desktop/mpv/mpv` en Linux, `~/Library/Application Support/tidal-desktop/mpv/mpv` en macOS), entradas no vacías de `PATH` y, por último, los directorios de respaldo `/opt/homebrew/bin/mpv`, `/usr/local/bin/mpv` y `/usr/bin/mpv` (útil cuando una app de macOS se lanza con un `PATH` mínimo). Un mpv más viejo en una ruta anterior tapa a los posteriores; `cargo build --release` no copia mpv, así que instalá mpv >= 0.41 en el `PATH` o colocalo en `target/release/mpv/mpv` o `target/release/mpv`. El IPC Unix usa un directorio privado 0700 (`$XDG_RUNTIME_DIR/tidal-desktop/mpv-<pid>.sock` si entra en `sockaddr_un`; si no, un directorio privado bajo el directorio temporal del sistema); el socket se limpia al apagar y un socket viejo de un cierre anormal se elimina antes de relanzar.

### Qué hace `scripts\build-release.ps1` (Windows)

- Verifica que existan `Cargo.toml`, `README.md`, `README.es.md`, `LICENSE`, `THIRD_PARTY_NOTICES.md`, `THIRD_PARTY_LICENSES.txt`, `assets\fonts\OFL.txt`, `assets\licenses\mpv-Copyright.txt`, `assets\licenses\GPL-2.0.txt`, `assets\licenses\LGPL-2.1.txt` y `vendor\mpv\mpv.exe` (si falta mpv, indica ejecutar `scripts\fetch-mpv.ps1`).
- Ejecuta `vendor\mpv\mpv.exe --version` y exige **mpv 0.41 o posterior** antes de compilar (si es anterior o no se puede leer, falla indicando `fetch-mpv.ps1 -Force`). Después de copiar `vendor\mpv\mpv.exe` al staging, vuelve a ejecutar `--version` sobre la **copia en staging** (`mpv\mpv.exe`), exige de nuevo 0.41 o posterior y deriva de esa copia todos los campos de `mpv\VERSION.txt`: versión, mínimo requerido, `Version header`, `Upstream mpv source` (commit si aparece el sufijo `-g<hash>`, o tag/release `v<versión>` si la versión no tiene sufijo) y referencia a la oferta escrita GPLv2 §3(b) de `THIRD_PARTY_NOTICES.md`. También lee el sidecar opcional `vendor\mpv\PROVENANCE.txt` (UTF-8 acotado, campos de una línea): sólo lo acepta si su versión/header coincide con la copia validada en staging y entonces escribe en `VERSION.txt` la fuente de fetch, etiqueta/URL/asset de la release de shinchiro y revisión/fuente de la receta (o `Fetch source: winget shinchiro.mpv`); si falta, es inválido o no coincide, avisa y escribe `Build provenance: not recorded for this copy (pre-existing/manual/winget copy without provenance; re-run scripts\fetch-mpv.ps1 -Force to record release tag, asset and build recipe revision)`. El sidecar no se copia a `dist`. Si la copia en staging no es válida (por ejemplo, si `vendor\mpv\mpv.exe` cambió durante el build), falla con un mensaje claro sin publicar y el bloque `finally` limpia el staging.
- Ejecuta `cargo build --release --message-format=json-render-diagnostics` desde la raíz del repo con la decodificación de consola en UTF-8 (la restaura al terminar) para tolerar rutas con caracteres no ASCII; si `CARGO_BUILD_JOBS` no está definido, usa `1`. Si el build falla, corta con error.
- Obtiene la ruta del ejecutable desde el propio reporte de cargo, así respeta `[build] target` o `CARGO_BUILD_TARGET` aunque exista un `target\release\tidal-desktop.exe` viejo y aunque el build no haya tenido que recompilar; verifica que el archivo exista y no esté vacío, y falla si cargo no reporta el artefacto.
- Arma cada release en un directorio de *staging* único dentro de `dist\` (copia el ejecutable, `mpv\mpv.exe`, `mpv\VERSION.txt`, `README.md`, `README.es.md`, `LICENSE`, `THIRD_PARTY_NOTICES.md`, `THIRD_PARTY_LICENSES.txt` y `licenses\*`) y verifica que los 12 archivos existan y no estén vacíos.
- Bajo un lock exclusivo entre procesos (`dist\.release.lock`), intercambia el staging por `dist\tidal-desktop` como una unidad. Antes de mover la carpeta anterior a un backup `.old-*`, escribe la ruta de ese backup en el marcador durable `dist\.publish-backup.txt` (UTF-8); si el intercambio falla, restaura el backup y borra el marcador, y si tiene éxito borra el backup y recién entonces elimina el marcador. Al inicio de cada ejecución (y otra vez bajo el lock de publicación) recupera automáticamente una publicación interrumpida: si faltara `dist\tidal-desktop` y el backup registrado es una release válida, lo restaura; si la release final es válida, la conserva y limpia backup/marcador; si nada es válido, falla indicando las rutas para recuperación manual. La recuperación acepta releases intactas del layout anterior de 11 archivos (sin `README.es.md`) además del layout actual de 12 archivos; las releases nuevas en staging y publicadas siempre exigen los 12 archivos. Si la recuperación no puede terminar (por ejemplo, el backup viejo no se puede borrar porque un archivo está bloqueado, o falla el borrado del marcador), **detiene la publicación con error** y conserva el backup y el marcador intactos para no sobrescribir la referencia de recuperación. Dos ejecuciones simultáneas no pueden mezclar archivos: la carpeta final siempre sale completa de una sola ejecución.
- Imprime el árbol resultante con tamaños y la versión de mpv empaquetada (la de la copia en staging). Se puede invocar desde cualquier directorio (resuelve la raíz del repo desde la ubicación del script y usa rutas literales, aptas para nombres con `[corchetes]` o acentos). `dist\` y `vendor\` están en `.gitignore`: no se versionan.

## Primer uso: inicio de sesión por código de dispositivo

La aplicación **nunca pide la contraseña de TIDAL**: sólo se escribe en el navegador.

1. Ejecutá `dist\tidal-desktop\tidal-desktop.exe` en Windows (o `target/release/tidal-desktop` en Linux/macOS). Si no hay una sesión guardada, la vista de inicio de sesión arranca automáticamente el flujo de código de dispositivo.
2. La app muestra un código (por ejemplo `ABCDEF`) y la URL `https://link.tidal.com/XXXXX`. El botón **Abrir en navegador** abre esa URL en el navegador predeterminado; también podés abrirla manualmente en tu navegador.
3. Iniciá sesión en TIDAL en el navegador y autorizá el dispositivo. La app queda esperando la autorización y, al aceptarla, entra a **Inicio**.
4. Los tokens y las preferencias se guardan en `config.json` dentro del directorio de configuración de cada sistema: `%APPDATA%\tidal-desktop\config.json` (Windows), `~/.config/tidal-desktop/config.json` (Linux, por defecto) o `~/Library/Application Support/tidal-desktop/config.json` (macOS). En los siguientes arranques la sesión se restaura y se renueva automáticamente mientras el *refresh token* siga siendo válido. No compartas tu carpeta de perfil.
5. Si el código expira, se cancela o se deniega el acceso, la vista muestra el estado y el botón **Reintentar**.

## Funciones

- **Inicio:** saludo y carruseles con **Mixes diarios**, **Mixes de descubrimiento** y **Novedades**; abrí un mix o un álbum para reproducirlo. El carrusel **Recientes** guarda las últimas 20 pistas reproducidas, registradas cuando se confirma la reproducción, sin duplicados y con la más reciente primero; hacé clic en una pista o presioná `Enter` para reproducirla. Es historial local del dispositivo que sobrevive cerrar sesión y no se sincroniza; **Limpiar** pide confirmación antes de borrarlo.
- **Buscar:** campo con *debounce* de 350 ms (mínimo 2 caracteres), resultados en pestañas de pistas, álbumes, artistas y playlists con contador, y paginación con **Cargar más**. `Ctrl+F` abre la vista y enfoca el campo.
- **Biblioteca:** pestañas de pistas, álbumes, artistas y playlists guardadas; en playlists, sub-pestañas **Tuyas / Guardadas / De Tidal**. Orden por nombre, fecha o artista. Me gusta / quitar me gusta y seguir / dejar de seguir artistas se reflejan en TIDAL.
- **Álbumes y artistas:** vista de detalle con portada, metadatos, pistas y álbumes/EPs/singles; acciones de reproducción, cola, me gusta, seguir, radio, añadir a playlist, copiar enlace y navegación entre artista y álbum.
- **Playlists:** crear, renombrar, borrar (con confirmación), reordenar (subir/bajar), quitar pistas, añadir la pista actual a una playlist existente o nueva desde el selector, y guardar/quitar de la biblioteca las playlists de TIDAL. **Reproducir**, **Aleatorio**, la activación de una fila, **Añadir todo a la cola** y **Descargar** cargan automáticamente las páginas restantes antes de actuar (también en mixes), para usar la playlist completa; **Cargar más** sigue disponible para explorar de a poco.
- **Cola y letras (panel derecho):** pestañas **Cola** y **Letras**. La cola muestra "Sonando ahora" y "A continuación", con subir/bajar, quitar, vaciar próximas y clic para saltar. Las letras sincronizadas (LRC) resaltan la línea activa y permiten clic para buscar esa posición; si sólo hay letra plana, se muestra seleccionable.
- **Barra Now Playing:** muestra la portada actual y el título es clickeable para abrir la vista **Canción** (artistas, álbum, duración, calidad, fecha de lanzamiento y número de pista/disco, con acciones de reproducir, cola, descargar, favorito, añadir a playlist, radio y copiar enlace); el artista abre su página y el álbum abre el álbum. Incluye play/pausa, anterior/siguiente, aleatorio, repetir (desactivado / cola / pista), volumen con silencio, barra de progreso con seek y badge de calidad (`FLAC 16-bit · 44.1 kHz` o `AAC 320`). El *gapless* está siempre activo.
- **Descargas:** descargar pistas, álbumes y playlists desde los menús; estados (en cola, resolviendo, descargando, etiquetando, fallida, cancelada), progreso y cancelación; filtro por título, artista o álbum; secciones **En curso** y **Descargadas**; reproducir, borrar con confirmación, abrir o cambiar la carpeta. Ver [Descargas y reproducción sin conexión](#descargas-y-reproducción-sin-conexión).
- **Ajustes:** cuenta (ID, país, cerrar sesión con confirmación), reproducción (calidad preferida, estado de gapless: siempre activo, no configurable, y un temporizador de apagado: pausar en 15/30/60 min o detener al finalizar la pista actual; se puede reemplazar o cancelar, funciona con la ventana minimizada u oculta, y no se guarda al cerrar la app), descargas (carpeta y concurrencia 1–4), apariencia (idioma, tema oscuro e interruptor de fondo adaptativo según la portada, que tiñe sutilmente el fondo central, los encabezados de detalle y la barra Now Playing con la paleta de la portada, con respaldo estático), almacenamiento (tamaño de la caché de portadas y borrarla), actualizaciones (interruptor de búsqueda automática al iniciar, búsqueda manual, estado/progreso, acciones de instalar o abrir releases), isla dinámica (mostrar, editar, plantillas/preajustes, click-through) y acerca de (versión, licencia, atribución y avisos).
- **Actualizaciones (build instalada de Windows):** verifica el manifiesto firmado de la release y el SHA-256 del instalador, descarga al iniciar si la búsqueda automática está activada e instala silenciosamente al reiniciar; la búsqueda manual ofrece **Reiniciar e instalar**; las builds portables y las que no son Windows ofrecen la página de versiones. Ver [Instalador de Windows y releases](#instalador-de-windows-y-releases).
- **Integración con el sistema (controles multimedia):** controles multimedia SMTC de Windows (overlay de "Ahora suena" con título, artista, álbum y portada desde caché local) y teclas multimedia (play/pausa, siguiente, anterior, detener), en un hilo dedicado con ventana oculta y bucle de mensajes Win32 para recibir también los botones de auriculares aunque la ventana esté en segundo plano; MPRIS en Linux sobre el bus de sesión D-Bus (zbus en Rust puro mediante la feature `use_zbus` de souvlaki); controles multimedia en macOS mediante el backend de plataforma de souvlaki; avance/retroceso de 10 s cuando el sistema envía *seek*.
- **Isla dinámica:** overlay flotante opcional (`Ajustes → Isla dinámica`, desactivada por defecto) que queda siempre encima de otras ventanas —incluso de juegos en pantalla completa en ventana (*borderless*)— con un lienzo transparente y sin bordes. Edición libre total: arrastrá y redimensioná cada elemento (portada, título, artista, álbum, tiempo, barra de progreso con clic para saltar, controles, letra y calidad), ajustá colores, borde, radio, opacidad, tamaño/peso/alineación de fuente y formatos de tiempo, o partí de las plantillas integradas **Horizontal**, **Vertical** y **Cuadrado**; guardá, cargá y eliminá tus propios presets. En modo normal, arrastrar desde cualquier zona no interactiva mueve la isla, anterior/play-pausa/siguiente controlan la reproducción, la letra sigue la línea sincronizada (o el texto plano) y el **click-through** opcional deja pasar los clics a la app de atrás (se desactiva automáticamente al editar). La posición y el tamaño del lienzo se recuerdan entre reinicios y se recuperan si quedan fuera de pantalla. No está garantizado sobre apps en pantalla completa exclusiva ni avisos de UAC/escritorio seguro (no compite con ellos); minimizar la ventana principal mantiene la isla visible, mientras que cerrarla termina la app y cierra la isla.
- **Persistencia y cierre:** se guardan prefs, sesión, cola y posición, índice de descargas y tamaño de ventana; al cerrar se detiene mpv y los workers y se vuelcan los cambios pendientes en forma acotada, sin dejar un proceso `mpv` huérfano (`mpv.exe` en Windows).

### Atajos de teclado

| Atajo | Acción |
|---|---|
| `Ctrl+←` | Pista anterior (funciona también mientras escribís). |
| `Ctrl+→` | Pista siguiente (funciona también mientras escribís). |
| `Ctrl+F` | Abrir **Buscar** y enfocar el campo (con sesión activa). |
| `Ctrl+Q` | Cerrar la aplicación con cierre ordenado. |
| `Espacio` | Reproducir / pausar cuando no hay un campo de texto enfocado. |
| `Shift+←` | Retroceder 10 s. |
| `Shift+→` | Avanzar 10 s. |
| `Ctrl+↑` | Subir el volumen 5%. |
| `Ctrl+↓` | Bajar el volumen 5%. |
| `M` | Silenciar / reactivar el sonido. |
| `S` | Alternar aleatorio. |
| `R` | Cambiar repetición: desactivada → cola → pista. |
| `L` | Me gusta / quitar me gusta de la pista actual (cuando la pertenencia a favoritos está cargada). |
| `?` / `F1` | Abrir / cerrar la ayuda de atajos de teclado. |
| `Esc` | Cerrar el modal, confirmación o selector superior (incluida la ayuda de atajos); si no hay ninguno, quitar el foco de la búsqueda. Si la app no lo maneja, egui lo recibe para cerrar menús y popups. |

`Espacio`, `Shift+←`/`Shift+→`, `Ctrl+↑`/`Ctrl+↓` y los atajos `M`, `S`, `R`, `L` y `?`/`F1` sólo actúan cuando no hay un campo de texto enfocado; `Ctrl+←`, `Ctrl+→`, `Ctrl+F` y `Ctrl+Q` funcionan también mientras escribís. La ayuda de atajos también está disponible en **Ajustes → Acerca de → Ver atajos de teclado**.

### Idiomas

La interfaz está disponible en **español** e **inglés**. En **Ajustes → Apariencia → Idioma** se elige **Sistema**, **Español** o **English**. El cambio es inmediato (sin reiniciar) y se guarda en `config.json`. **Sistema** usa el idioma del sistema operativo: si el locale empieza con `es` usa español; cualquier otro caso cae a inglés.

## Descargas y reproducción sin conexión

- **Formatos:** FLAC lossless (16-bit/44.1 kHz, una o varias URLs) cuando la pista y la cuenta lo permiten; si no, AAC 320 en `.m4a`. La preferencia **Calidad preferida** de Ajustes decide si se intenta lossless primero (`Lossless preferido (FLAC)`) o se usa directamente AAC (`Alta eficiencia (AAC 320)`).
- **Organización:** cada pista se guarda en `<carpeta de descargas>/<Artista>/<Álbum>/<NN> - <Título>.<ext>` (los separadores de ruta dependen del sistema; en Windows se usa `\`); en álbumes multidisco el archivo lleva el prefijo `<disco>-<NN>` (por ejemplo `2-05 - Título.flac`). Si el nombre ya existe, se agrega ` (<track_id>)` (y un contador si hace falta).
- **Etiquetas y portada:** al finalizar se incrustan título, artista, artista del álbum, álbum, número de pista/disco y año con `lofty`, más la portada descargada si está disponible.
- **Índice:** las descargas completadas se registran en `downloads.json` dentro del directorio de configuración de cada sistema (`%APPDATA%\tidal-desktop\downloads.json` en Windows, `~/.config/tidal-desktop/downloads.json` en Linux, `~/Library/Application Support/tidal-desktop/downloads.json` en macOS). Cada entrada guarda la carpeta (`root`) en la que se descargó, así que **cambiar la carpeta de descargas no migra ni invalida lo ya descargado**: sólo afecta a los trabajos nuevos. Los archivos se escriben como `.part` y se renombran al publicarse; los parciales huérfanos se limpian al iniciar.
- **Sin conexión ni sesión:** **Descargas** y **Ajustes** siguen accesibles aunque no haya sesión válida (por ejemplo, token vencido sin red) o no haya red. Reproducir una descarga usa el archivo local y no necesita red ni login; las portadas de descargados se leen sólo de la caché local. Al volver la red y si el *refresh token* sigue siendo válido, la sesión se renueva sin volver a iniciar sesión.
- **Sin reanudación:** las descargas pendientes o en curso **no se reanudan** después de cerrar la aplicación: al salir se cancelan, se limpian sus `.part` y lo ya completado se conserva. Para bajar algo que quedó a medias hay que volver a encolarlo.
- **Uso personal:** las descargas son sólo para uso personal. La app no elude DRM ni redistribuye contenido; respetá los términos de TIDAL y la ley aplicable.

## Dónde se guardan los datos

| Ruta | Contenido |
|---|---|
| `%APPDATA%\tidal-desktop\config.json` · `~/.config/tidal-desktop/config.json` (Linux, por defecto) · `~/Library/Application Support/tidal-desktop/config.json` (macOS) | Tokens de sesión, preferencias (idioma, calidad, volumen, aleatorio/repetir, carpeta y concurrencia de descargas, tamaño de ventana, orden) y overrides opcionales de `client_id` / `client_secret`. |
| `%APPDATA%\tidal-desktop\session.json` · `~/.config/tidal-desktop/session.json` (Linux, por defecto) · `~/Library/Application Support/tidal-desktop/session.json` (macOS) | Cola, pista actual y posición de reproducción (se restaura en pausa al reiniciar). |
| `%APPDATA%\tidal-desktop\downloads.json` · `~/.config/tidal-desktop/downloads.json` (Linux, por defecto) · `~/Library/Application Support/tidal-desktop/downloads.json` (macOS) | Índice de descargas completadas. |
| `%APPDATA%\tidal-desktop\*.lock` · `~/.config/tidal-desktop/*.lock` (Linux, por defecto) · `~/Library/Application Support/tidal-desktop/*.lock` (macOS) | Locks internos de perfil, sesión y descargas. |
| `%LOCALAPPDATA%\tidal-desktop\cache\covers` · `~/.cache/tidal-desktop/cache/covers` (Linux, por defecto) · `~/Library/Caches/tidal-desktop/cache/covers` (macOS) | Caché de portadas (tope de 128 MiB con evicción; se puede borrar desde Ajustes). |
| `%LOCALAPPDATA%\tidal-desktop\cache\manifests` · `~/.cache/tidal-desktop/cache/manifests` (Linux, por defecto) · `~/Library/Caches/tidal-desktop/cache/manifests` (macOS) | Manifiestos temporales de reproducción (se limpian al salir). |
| `%LOCALAPPDATA%\tidal-desktop\updates` | Instaladores de actualización de Windows descargados y verificados (`RusTidal-Setup-<versión>.exe`; sólo builds instaladas de Windows). |
| `%APPDATA%\tidal-desktop\updates.disabled` ? `~/.config/tidal-desktop/updates.disabled` (Linux, por defecto) ? `~/Library/Application Support/tidal-desktop/updates.disabled` (macOS) | Marcador lateral del opt-out de actualizaciones automáticas para que un cliente viejo que reescribe `config.json` no vuelva a habilitar actualizaciones desatendidas en silencio (se borra al reactivarlas). |
| `%LOCALAPPDATA%\tidal-desktop\logs` · `~/.cache/tidal-desktop/logs` (Linux, por defecto) · `~/Library/Caches/tidal-desktop/logs` (macOS) | Logs diarios `tidal-desktop.log.AAAA-MM-DD` (nivel `warn` por defecto; se controla con la variable `TIDAL_DESKTOP_LOG`). |
| `%USERPROFILE%\Music\Tidal Desktop` · `~/Music/Tidal Desktop` (o carpeta de música XDG localizada) | Carpeta de descargas por defecto (o la carpeta de audio localizada del sistema). |

En Linux, las rutas `~/.config`, `~/.cache` y `~/.local/share` mostradas arriba son valores por defecto. Las rutas de configuración y caché salen de `dirs`: si `XDG_CONFIG_HOME` o `XDG_CACHE_HOME` tienen rutas absolutas, `config.json`, `session.json`, `downloads.json` y `*.lock` quedan bajo `$XDG_CONFIG_HOME/tidal-desktop` y las cachés de portadas/manifiestos y los logs bajo `$XDG_CACHE_HOME/tidal-desktop`; `XDG_DATA_HOME` reubica igualmente el directorio administrado de mpv. Si `config.json` o `session.json` están corruptos, la app los aparta como `.corrupt` y arranca con valores por defecto. Los tokens nunca se escriben en los logs.

## Limitaciones conocidas

- **Sistemas operativos soportados:** Windows 10/11 x64, Linux x86_64 y macOS. Windows sigue siendo la plataforma de referencia con el paquete `dist` armado por PowerShell; las releases de Linux también incluyen un `tar.gz` precompilado desde `ubuntu-latest`, mientras que macOS todavía no tiene asset precompilado (compilalo desde fuente con `cargo build --release`). Los tres están cubiertos por compilación/tests unitarios en CI, pero la verificación interactiva con cuenta real en Linux/macOS sigue pendiente.
- **Actualización automática:** sólo las builds instaladas de Windows son elegibles (se detectan por `installer.marker` junto al ejecutable) y las actualizaciones requieren una release de GitHub con un manifiesto firmado válido; las builds portables, Linux y macOS sólo consultan el manifiesto para mostrar disponibilidad y enlazar a la página de versiones. El instalador no está firmado comercialmente, así que SmartScreen puede advertir.
- **Calidad:** lossless FLAC **16-bit / 44.1 kHz** o AAC 320 como alternativa/fallback. **No hay hi-res, MQA ni Atmos**: el flujo de inicio de sesión por dispositivo (cliente de TV) no recibe `HI_RES_LOSSLESS`; los badges MAX de TIDAL son sólo informativos. La calidad real depende del plan y de las credenciales.
- **Credenciales no oficiales:** las credenciales públicas de cliente embebidas pueden ser revocadas o cambiadas por TIDAL, y los endpoints no son una API pública garantizada. Si eso pasa, el inicio de sesión, el catálogo o la reproducción pueden dejar de funcionar; no hay garantía de disponibilidad. Se pueden sobrescribir `client_id` y `client_secret` en `config.json` (no hay interfaz para hacerlo).
- **Una sola instancia activa por perfil:** la app no impide abrir una segunda ventana, pero está pensada para una sola instancia. Los locks de perfil serializan las escrituras de configuración y el worker de descargas mantiene `downloads.json.worker.lock` mientras vive. Una segunda instancia muestra *"Las descargas no están disponibles. Puede que otra instancia esté usando este perfil."* y no puede descargar ni administrar descargas; su worker recién se reintenta al reiniciar esa instancia. Evitá usar dos instancias a la vez sobre el mismo perfil.
- **Descargas:** no se reanudan tras cerrar la app; cambiar la carpeta no migra archivos existentes; no se guardan como álbum empaquetado sino pista por pista; la calidad se define globalmente en Ajustes. La concurrencia se limita a **1–4** descargas simultáneas.
- **Reproductor:** sin ecualizador, selector de dispositivo de salida, crossfade ni ReplayGain. El *gapless* está siempre activo y no se puede desactivar. El tema es sólo oscuro.
- **Ventana:** tamaño mínimo **1024×680**; el tamaño inicial es 1280×800 y se recuerda el último tamaño usado. No hay multiventana ni bandeja del sistema.
- **Cierre acotado:** si otro proceso retiene un lock del perfil, los cambios que no se puedan guardar dentro del plazo de cierre se registran en el log y pueden no persistirse (por ejemplo, los últimos ajustes de ventana).
- **Recientes y temporizador:** el carrusel **Recientes** es historial local del dispositivo: no se sincroniza entre dispositivos ni cuentas y sólo se borra con **Limpiar** en Inicio o eliminando el perfil; el temporizador de apagado es sólo de sesión y no persiste entre reinicios.
- **Pruebas:** no hay tests E2E automáticos contra los servidores de TIDAL; las pruebas son unitarias/de integración local con fixtures y `wiremock`, ejecutadas en CI en Linux, Windows y macOS. La verificación con cuenta real es manual.

## Solución de problemas

- **«No se encontró mpv» (Windows)** (aviso al intentar reproducir): falta mpv o no está en las rutas que busca la app. La app busca `mpv.exe` en este orden de prioridad: `<carpeta del exe>\mpv\mpv.exe`, `<carpeta del exe>\mpv.exe`, `%LOCALAPPDATA%\tidal-desktop\mpv\mpv.exe` y, recién al final, las carpetas del `PATH`. Ojo: `scripts\fetch-mpv.ps1` descarga mpv **0.41+** en `vendor\mpv\mpv.exe`, pero la app **no busca** en `vendor\`. Después de ejecutarlo, elegí una de estas opciones:
  - ejecutar `powershell -ExecutionPolicy Bypass -File scripts\build-release.ps1` y usar `dist\tidal-desktop\tidal-desktop.exe` (la release copia `mpv\mpv.exe` y su `VERSION.txt`);
  - para el build de `target\release`, copiar `vendor\mpv\mpv.exe` a `target\release\mpv\mpv.exe` (o a `%LOCALAPPDATA%\tidal-desktop\mpv\mpv.exe`);
  - o instalar `shinchiro.mpv` (0.41+) y asegurarte de que `mpv.exe` esté en el `PATH` (sólo se usa si no hay una copia en las rutas anteriores).
  Si tenías un mpv anterior a 0.41, ejecutá `scripts\fetch-mpv.ps1 -Force` (el script de fetch tampoco reutiliza versiones viejas): eso actualiza **sólo** `vendor\mpv\mpv.exe` (y su `PROVENANCE.txt`), no las copias que están junto al ejecutable de la app. Si hay un `mpv.exe` viejo en una ruta de mayor prioridad, actuá según el ejecutable que uses:
  - **`dist\tidal-desktop\tidal-desktop.exe`:** volvé a ejecutar `powershell -ExecutionPolicy Bypass -File scripts\build-release.ps1` (actualiza `dist\tidal-desktop\mpv\mpv.exe` y su `VERSION.txt`, no otras copias) o reemplazá `dist\tidal-desktop\mpv\mpv.exe` por el nuevo `vendor\mpv\mpv.exe`, y reiniciá el ejecutable de `dist`.
  - **`target\release\tidal-desktop.exe`:** `scripts\build-release.ps1` **no** copia mpv a `target\release`; si ahí queda un mpv viejo (`target\release\mpv\mpv.exe` o `target\release\mpv.exe`), ese ejecutable lo seguirá usando aunque rearmes la release. Reemplazá esa copia de mayor prioridad por el nuevo `vendor\mpv\mpv.exe` y reiniciá `target\release\tidal-desktop.exe`; la alternativa es lanzar/reiniciar el ejecutable rearmado `dist\tidal-desktop\tidal-desktop.exe` (que sí usa el mpv actualizado de `dist`).
  Instalar o actualizar mpv en el `PATH` no reemplaza una copia vieja junto a la app porque las rutas del ejecutable se buscan antes que el `PATH`.
- **«No se encontró mpv» (Linux/macOS)** (aviso al intentar reproducir): instalá mpv **0.41 o posterior** (en Unix no existe `mpv.exe`). En Linux usá el gestor de paquetes de tu distribución (por ejemplo `sudo apt-get install mpv`) o un build nativo/fuente más nuevo si el paquete de la distro es anterior a 0.41; en macOS usá Homebrew (`brew install mpv`) u otro build 0.41+. Verificá con `mpv --version` y luego elegí una de estas opciones:
  - asegurate de que `mpv` esté en el `PATH` (se busca después de las rutas incluidas/administradas y antes de los directorios de respaldo);
  - colocalo en `target/release/mpv/mpv` o `target/release/mpv` (las rutas `<exe_dir>` tienen prioridad; una copia vieja ahí tapa el `PATH` y los respaldos);
  - o colocalo en `~/.local/share/tidal-desktop/mpv/mpv` (Linux) / `~/Library/Application Support/tidal-desktop/mpv/mpv` (macOS).
  Los respaldos `/opt/homebrew/bin/mpv`, `/usr/local/bin/mpv` y `/usr/bin/mpv` también se revisan al final cuando la app se lanza con un `PATH` mínimo. Después de instalar o reemplazar mpv, reiniciá `target/release/tidal-desktop`; si todavía se selecciona un mpv más viejo en una ruta de mayor prioridad (por ejemplo `target/release/mpv/mpv` o `target/release/mpv`), reemplazá esa copia también.
- **Release interrumpida durante `scripts\build-release.ps1` (Windows):** si el proceso se corta mientras reemplaza `dist\tidal-desktop`, queda el marcador `dist\.publish-backup.txt` con la ruta del backup `.old-*`. Volver a ejecutar `scripts\build-release.ps1` recupera el estado automáticamente al inicio (restaura el backup si falta `dist\tidal-desktop`, o conserva la release válida y limpia el backup/marcador viejos) y después arma la nueva release. Si la recuperación no puede completarse (por ejemplo, el backup viejo está bloqueado y no se puede borrar, o falla el borrado del marcador), el script **se detiene con error antes de publicar** y deja intactos el backup y el marcador: verificá que `dist\tidal-desktop` esté completa, liberá el bloqueo/eliminá el backup viejo (o reintentá) y volvé a ejecutar `scripts\build-release.ps1`. Como alternativa manual: si `dist\tidal-desktop` no existe, renombrar a `dist\tidal-desktop` la carpeta `.old-*` indicada en `dist\.publish-backup.txt` y borrar el marcador; si la carpeta final existe y el marcador quedó huérfano, comprobar que la release esté completa (12 archivos para las releases actuales; la recuperación automática también acepta backups intactos de 11 archivos del layout anterior) y recién entonces borrar el marcador y el backup `.old-*` si ya no hace falta.
- **Sesión expirada o rechazada:** la app vuelve a la vista de inicio de sesión; autorizá de nuevo con el código de dispositivo. Si sólo venció el *access token* y el *refresh token* sigue vigente, la renovación es automática (incluso si la app arrancó sin red y la conexión volvió después). Para cerrar sesión: **Ajustes → Cuenta → Cerrar sesión** (conserva descargas completadas y preferencias; cancela descargas pendientes y limpia la cola y la reproducción).
- **Sin conexión:** Inicio, Buscar, Biblioteca, Playlists y streaming necesitan red; aparece el banner **Sin conexión**. **Descargas** reproduce lo descargado sin red ni sesión. Comprobá tu conexión y reintentá.
- **«Las descargas no están disponibles. Puede que otra instancia esté usando este perfil.»:** hay otra instancia de RusTidal (o un proceso que retiene `downloads.json.worker.lock`) usando el mismo perfil. Cerrá las demás instancias y reiniciá la app.
- **Una descarga falló o quedó cancelada:** los parciales se limpian; podés volver a encolarla desde el menú. Si cerraste la app, las descargas pendientes no se retoman solas.
- **Caché de portadas:** en **Ajustes → Almacenamiento** se ve el tamaño usado y se puede **Borrar caché** (la app sólo borra archivos de portada propios; no toca tus descargas).
- **`cargo` no se reconoce o el build falla buscando el linker MSVC (Windows):** abrí una terminal nueva después de `setup-toolchain.ps1` o agregá `%USERPROFILE%\.cargo\bin` al `PATH`. Verificá que exista `.cargo\config.toml` (lo genera `setup-toolchain.ps1`; no se versiona) y que el repo use el host GNU: `rustc -vV` debe mostrar `host: x86_64-pc-windows-gnu` y `rustup override list` debe listar este repositorio con `stable-x86_64-pc-windows-gnu`. Si tenías Rust MSVC, volvé a correr `setup-toolchain.ps1` (instala y selecciona el toolchain GNU para el repo) o ejecutá a mano `rustup toolchain install stable-x86_64-pc-windows-gnu --profile minimal` y `rustup override set stable-x86_64-pc-windows-gnu` dentro del repositorio. Si `setup-toolchain.ps1` indica que hay un `cargo` sin `rustup`, instalá rustup desde <https://rustup.rs> o quitá ese `cargo` del `PATH`.
- **Dependencias de build en Linux / linker o librerías faltantes:** instalá los paquetes de CI `sudo apt-get install -y libdbus-1-dev libegl1-mesa-dev libgl1-mesa-dev libwayland-dev libx11-dev libxcursor-dev libxi-dev libxkbcommon-dev libxrandr-dev pkg-config`, luego confirmá que `pkg-config --version` funcione y que Rust sea estable con `rustc -vV`. Los errores de `dbus-1`, Wayland/X11, EGL/GL o `pkg-config` faltante en tiempo de build se corrigen instalando esos paquetes y volviendo a ejecutar `cargo build --release`. En macOS, instalá Xcode Command Line Tools (`xcode-select --install`), asegurate con `rustup component add rustfmt clippy` y compilá con `cargo build --release`; no hacen falta paquetes extra.
- **Logs:** están en `logs\tidal-desktop.log.AAAA-MM-DD` dentro del directorio de caché de cada sistema: `%LOCALAPPDATA%\tidal-desktop\logs` (Windows), `~/.cache/tidal-desktop/logs` (Linux por defecto; `$XDG_CACHE_HOME/tidal-desktop/logs` si `XDG_CACHE_HOME` está definido), `~/Library/Caches/tidal-desktop/logs` (macOS). Para más detalle, definí `TIDAL_DESKTOP_LOG` en `debug` (o `info`) y lanzá la app desde esa misma terminal. PowerShell: `$env:TIDAL_DESKTOP_LOG = 'debug'; & .\dist\tidal-desktop\tidal-desktop.exe` (o `Start-Process`); `cmd.exe`: `set TIDAL_DESKTOP_LOG=debug`; bash/zsh en Linux/macOS: `TIDAL_DESKTOP_LOG=debug target/release/tidal-desktop`. La variable sólo aplica a los procesos lanzados desde esa ventana; se quita con `Remove-Item Env:TIDAL_DESKTOP_LOG` (PowerShell) o `unset TIDAL_DESKTOP_LOG` (bash/zsh). Los logs no incluyen tokens ni secretos.
- **Actualización automática en Windows:** la búsqueda automática requiere la build instalada (`installer.marker` junto a `tidal-desktop.exe`) y una release de GitHub accesible con `latest.json` + `latest.json.sig` válidos; los fallos automáticos sólo se registran en el log. Si una búsqueda manual encuentra una actualización, usá **Ajustes > Actualizaciones > Reiniciar e instalar** (o el enlace a la página de versiones en builds portables o que no son Windows). Instalar sobre una instalación por usuario existente conserva las preferencias, sesión y descargas de `%APPDATA%`.

## Tests y verificación (desarrollo)

GitHub Actions CI (`.github/workflows/ci.yml`) corre sobre una matriz `ubuntu-latest`, `windows-latest`, `macos-latest`: Linux instala los paquetes de sistema indicados arriba y después los tres ejecutan `cargo test --locked`, `cargo clippy --all-targets --locked` y `cargo build --release --locked`; `cargo fmt --all -- --check` corre en Linux. En local, desde la raíz del repositorio:

```powershell
# Windows (PowerShell)
$env:CARGO_BUILD_JOBS = '1'   # opcional: limita CPU/RAM
cargo fetch                   # con red, una vez: cachea las dependencias para poder correr offline después
cargo fmt --all -- --check
cargo test
cargo clippy --all-targets
powershell -ExecutionPolicy Bypass -File scripts\build-release.ps1
```

```bash
# Linux / macOS (bash/zsh)
export CARGO_BUILD_JOBS=1   # opcional: limita CPU/RAM
cargo fetch                 # con red, una vez: cachea las dependencias para poder correr offline después
cargo fmt --all -- --check
cargo test
cargo clippy --all-targets
cargo build --release
```

- `cargo test` no usa la red durante su ejecución: usa fixtures JSON y `wiremock`; si existe `vendor\mpv\mpv.exe` (Windows) o `vendor/mpv/mpv` (Unix) con versión 0.41+, también se ejecutan las pruebas de integración locales del reproductor contra mpv real (archivos de audio silenciosos generados en el momento) y se omiten limpiamente si el binario no está. No hay pruebas automáticas contra TIDAL. **Para trabajar sin conexión**, la primera vez Cargo necesita descargar las dependencias de crates.io: ejecutá `cargo fetch` (o `cargo build` / `cargo test`) con conexión antes de desconectarte; después podés correr `cargo test --offline`.
- `cargo fmt --all` formatea; `cargo clippy --all-targets` analiza todos los targets; CI usa `--locked` para tests, clippy y builds release.
- Las pruebas del actualizador usan fixtures locales de `wiremock` y claves Ed25519 efímeras; ningún test toca la red ni lanza un instalador real (los constructores de test no tienen worker del actualizador, y las pruebas de cierre ordenado sólo registran la ruta del instalador). El workflow de release (`.github/workflows/release.yml`) arma y prueba en silencio el instalador Windows en `windows-latest`, compila y empaqueta el tarball Linux x86_64 en `ubuntu-latest` y firma el manifiesto con el secreto `UPDATER_SIGNING_KEY`; el armado local del instalador es `scripts\build-installer.ps1 -Version X.Y.Z` (Inno Setup 6.3+; la firma es `cargo run --release --locked --bin sign_release_manifest -- ...`, sin paquetes Python extra).
- `scripts\build-release.ps1` (sólo Windows) compila release y arma `dist\tidal-desktop\` (en staging + swap atómico bajo lock con marcador de recuperación que detiene la publicación si no puede completar la limpieza; incluye mpv validado en staging, `mpv\VERSION.txt` derivado de esa copia con `Upstream mpv source` commit/tag y procedencia validada contra el staging o su línea explícita de no registrada, `THIRD_PARTY_LICENSES.txt`, `THIRD_PARTY_NOTICES.md` con la oferta escrita GPLv2 §3(b) de mpv, ambos README (`README.md` y `README.es.md`) y `licenses\*`; no copia `PROVENANCE.txt` a `dist`); después podés ejecutar `dist\tidal-desktop\tidal-desktop.exe` para la verificación manual. En Linux/macOS usá `cargo build --release`; el workflow de release además genera el tarball de Linux, mientras que macOS no tiene asset precompilado. Si cambia `Cargo.lock` o se agrega/quita una dependencia, regenerá los avisos con `python scripts\generate_third_party_licenses.py` (requiere Python 3 y las fuentes de los crates en la caché de Cargo; `--check` verifica que `THIRD_PARTY_LICENSES.txt` esté al día).

## Licencia y créditos

RusTidal se publica bajo **GNU General Public License v3.0 o posterior** (`GPL-3.0-or-later`). El texto completo está en [`LICENSE`](LICENSE). Los avisos y textos de terceros están en [`THIRD_PARTY_NOTICES.md`](THIRD_PARTY_NOTICES.md) (resumen, componentes no-Rust, ubicaciones de las fuentes upstream de mpv y la **oferta escrita GPLv2 §3(b)** para obtener el código fuente correspondiente del `mpv\mpv.exe` empaquetado de Windows) y [`THIRD_PARTY_LICENSES.txt`](THIRD_PARTY_LICENSES.txt) (avisos de copyright, autores, licencias SPDX y textos completos de licencias de los 341 crates de Rust resueltos para el target Windows empaquetado, con textos deduplicados). La release de Windows copia ambos archivos (incluida la oferta escrita) y suma `licenses\OFL-Inter.txt` (Inter), `licenses\mpv-Copyright.txt`, `licenses\GPL-2.0.txt` y `licenses\LGPL-2.1.txt` (mpv, textos completos upstream), además de `mpv\VERSION.txt` con la versión exacta empaquetada, el `Upstream mpv source` (commit si la versión tiene sufijo `-g<hash>`, o tag/release si no lo tiene) y la procedencia del build obtenida de `vendor\mpv\PROVENANCE.txt` cuando coincide con la copia en staging (etiqueta/asset/revisión de shinchiro o `winget shinchiro.mpv`), o la indicación explícita de que no está registrada; `THIRD_PARTY_NOTICES.md` explica ambas búsquedas de fuente y la procedencia.

`THIRD_PARTY_LICENSES.txt` en el repositorio cubre los 341 crates resueltos para el target Windows empaquetado (`x86_64-pc-windows-gnu`). El tarball de release de Linux incluye su propio `THIRD_PARTY_LICENSES.txt` generado para `x86_64-unknown-linux-gnu` al empaquetar (`scripts/generate_third_party_licenses.py --target x86_64-unknown-linux-gnu --output ...`), porque Linux usa crates específicos del target desde `Cargo.lock` (por ejemplo la pila `zbus` en Rust puro habilitada por la feature `use_zbus` de souvlaki). macOS no tiene asset precompilado de release, así que sus crates de plataforma no se distribuyen en un inventario generado; `cargo build --release` usa `Cargo.lock`. Los avisos de mpv de Windows y la oferta escrita GPLv2 §3(b) no cambian.

- **Riptide** (Fezzik the Giant, GPL-3.0, <https://github.com/fezzik-the-giant/riptide>): referencia de autenticación, endpoints y parsers de la API de TIDAL; este proyecto adapta esa lógica y por eso es GPL-3.0.
- **tidalapi / tiddl**: origen de las credenciales públicas de cliente usadas por la app (no oficiales; TIDAL puede revocarlas).
- **egui / eframe / egui_extras** (MIT OR Apache-2.0), **Inter** (SIL OFL 1.1, <https://github.com/rsms/inter>), **mpv** (0.41+; GPLv2+ / LGPLv2.1+ según build, distribuido como ejecutable separado con sus textos completos en `licenses\`, su versión en `mpv\VERSION.txt` y la oferta escrita de código fuente correspondiente GPLv2 §3(b) en `THIRD_PARTY_NOTICES.md`), **souvlaki** (controles multimedia: SMTC en Windows, MPRIS en Linux mediante `zbus` en Rust puro con la feature `use_zbus` sobre el bus de sesión D-Bus, backend de plataforma en macOS), **lofty**, **rfd**, **tokio**, **reqwest** y el resto de los crates listados en `THIRD_PARTY_LICENSES.txt` / `Cargo.lock`.
- Proyecto: <https://github.com/MaxiGP0/RusTidal-desktop>
