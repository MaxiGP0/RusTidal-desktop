# Avisos de terceros (Third-Party Notices)

RusTidal / Tidal Desktop (`tidal-desktop` 0.4.2) se distribuye bajo la **GNU General Public License v3.0 o posterior** (`GPL-3.0-or-later`); el texto completo está en [`LICENSE`](LICENSE).

Este documento enumera los componentes de terceros usados por la aplicación, su licencia y su origen. Las versiones de los crates de Rust corresponden a `Cargo.lock` y su licencia se tomó de los metadatos publicados en crates.io. Los textos completos de licencias y avisos de copyright quedan incluidos en el repositorio y en la carpeta de release así:

- [`LICENSE`](LICENSE): texto completo de la GPLv3 (licencia del proyecto).
- [`assets/fonts/OFL.txt`](assets/fonts/OFL.txt) (en la release: [`licenses/OFL-Inter.txt`](licenses/OFL-Inter.txt)): texto completo de la SIL OFL 1.1 de la fuente Inter.
- [`THIRD_PARTY_LICENSES.txt`](THIRD_PARTY_LICENSES.txt): avisos de copyright, autores, licencias SPDX y textos completos de las licencias/avisos de los **341 crates de Rust** usados para compilar y empaquetar `tidal-desktop.exe` (dependencias directas y transitivas de runtime y build para `x86_64-pc-windows-gnu`), con textos idénticos deduplicados. Se genera con `scripts/generate_third_party_licenses.py` a partir de `cargo metadata` y de los archivos `LICENSE*`/`COPYING*`/`NOTICE*` de cada paquete; los crates que no traen archivo de licencia usan el texto canónico SPDX correspondiente. Los crates sólo de desarrollo/pruebas no se distribuyen y no se incluyen. El tarball de Linux incluye su propia copia generada al empaquetar con `--target x86_64-unknown-linux-gnu` (el archivo versionado en el repositorio corresponde al target Windows).
- [`assets/licenses/`](assets/licenses/) (en la release: `licenses/`): `mpv-Copyright.txt`, `GPL-2.0.txt` y `LGPL-2.1.txt` (textos completos upstream de mpv), que acompañan al ejecutable separado `mpv\mpv.exe`; `scripts/build-release.ps1` valida la copia de mpv en staging y registra la versión empaquetada en `mpv\VERSION.txt`. La oferta escrita de código fuente correspondiente (GPLv2 §3(b)) para mpv está en la sección dedicada de este documento.

Los componentes que no se distribuyen como código (Riptide como referencia, tidalapi/tiddl como origen de credenciales) se documentan en este archivo con sus enlaces. Si hubiera alguna discrepancia, prevalece la licencia del componente original.

RusTidal es un cliente **no oficial** y no está afiliado, patrocinado ni respaldado por TIDAL. «TIDAL» es una marca de sus respectivos titulares.

## Proyectos de referencia y credenciales

### Riptide

- **Autor / copyright:** Fezzik the Giant.
- **Licencia:** GNU General Public License v3.0 (`GPL-3.0`).
- **Origen:** <https://github.com/fezzik-the-giant/riptide>
- **Uso en este proyecto:** referencia y adaptación de la lógica de autenticación (flujo de dispositivo OAuth), endpoints y parsers de la API de TIDAL (catálogo JSON:API v2, *playback info* v1, letras) y del enfoque de reproducción con mpv. Varias partes de `src/api/*`, `src/auth.rs` y `src/lyrics.rs` derivan de ese conocimiento. Por eso RusTidal se publica bajo `GPL-3.0-or-later`.

### tidalapi y tiddl (credenciales públicas de cliente)

- **tidalapi (python-tidal, EbbLabs):** GNU Lesser General Public License v3.0 (`LGPL-3.0`) — <https://github.com/EbbLabs/python-tidal>
- **tiddl:** Apache License 2.0 (`Apache-2.0`) — <https://github.com/oskvr37/tiddl>
- **Uso en este proyecto:** el `client_id` y el `client_secret` públicos del cliente de TV embebidos por defecto en `src/auth.rs` son las credenciales públicas que usan proyectos abiertos como Riptide, tidalapi y tiddl. No se copió código de tidalapi ni de tiddl. Son credenciales **no oficiales** que TIDAL puede revocar o cambiar en cualquier momento; se pueden reemplazar con `client_id` / `client_secret` propios en `config.json`.

## Interfaz, audio y recursos

### egui / eframe / egui_extras

- **Componentes:** `egui` 0.38.1, `eframe` 0.38.1, `egui_extras` 0.38.1.
- **Copyright:** egui contributors (Emil Ernerfeldt y colaboradores).
- **Licencia:** MIT OR Apache-2.0.
- **Origen:** <https://github.com/emilk/egui>
- **Uso:** interfaz gráfica inmediata, ventana nativa (`eframe`/`wgpu`) y widgets adicionales (`egui_extras`, feature `image`). Los avisos y textos MIT/Apache-2.0 aplicables están en `THIRD_PARTY_LICENSES.txt`.

### Fuente Inter

- **Archivos:** `assets/fonts/Inter-Regular.ttf` e `assets/fonts/Inter-SemiBold.ttf` (Inter 4.1, builds estáticos TrueType), embebidos en `tidal-desktop.exe` mediante `include_bytes!`.
- **Copyright:** Copyright (c) 2016 The Inter Project Authors (<https://github.com/rsms/inter>).
- **Licencia:** SIL Open Font License, Version 1.1 (`OFL-1.1`). Texto completo en el repositorio: [`assets/fonts/OFL.txt`](assets/fonts/OFL.txt); en la carpeta de release: [`licenses/OFL-Inter.txt`](licenses/OFL-Inter.txt).
- **Origen:** <https://github.com/rsms/inter> — release <https://github.com/rsms/inter/releases/tag/v4.1>.

### mpv

- **Componente:** `mpv` (ejecutable x86_64 para Windows obtenido por `scripts/fetch-mpv.ps1` desde los builds de shinchiro: <https://github.com/shinchiro/mpv-winbuild-cmake>). La versión empaquetada puede variar entre releases: `scripts/build-release.ps1` exige **mpv 0.41 o posterior** en `vendor\mpv\mpv.exe`, vuelve a validar la copia que copia al staging y registra la versión y la línea de compilación exactas de esa copia en `mpv\VERSION.txt` dentro de la release. Como ejemplo, el binario usado al preparar esta versión era `v0.42.0-3-g902818753` (no es una versión fija). El origen upstream (commit si la versión tiene sufijo `-g<hash>`, o tag si no lo tiene) y la procedencia del build (etiqueta de release de shinchiro, URL, asset y revisión de la receta, o `winget shinchiro.mpv`) se registran en `mpv\VERSION.txt` cuando la copia validada en staging coincide con `vendor\mpv\PROVENANCE.txt`; si no hay procedencia coincidente, `VERSION.txt` lo indica explícitamente. El código fuente correspondiente de mpv y de las dependencias cubiertas por GPL compiladas en el binario se ofrece por escrito en la sección «Oferta escrita de código fuente correspondiente (GPLv2 §3(b)): mpv», más abajo.
- **Autoría / copyright:** proyectos mpv, MPlayer y mplayer2 y sus colaboradores. La línea de copyright del build empaquetado la imprime `mpv --version` y queda registrada como `Version header` en `mpv\VERSION.txt`; `licenses/mpv-Copyright.txt` reproduce el archivo upstream `Copyright` (resumen de licenciamiento y lista de archivos exclusivamente GPL): <https://github.com/mpv-player/mpv/blob/master/Copyright>.
- **Licencia:** GNU General Public License v2 o posterior (`GPL-2.0-or-later`) por defecto; GNU Lesser General Public License v2.1 o posterior (`LGPL-2.1-or-later`) sólo en compilaciones sin archivos exclusivamente GPL. Los textos completos de las licencias de mpv se incluyen en la release como `licenses/mpv-Copyright.txt`, `licenses/GPL-2.0.txt` y `licenses/LGPL-2.1.txt` (fuente en `assets/licenses/`, copiados de los archivos upstream `Copyright`, `LICENSE.GPL` y `LICENSE.LGPL` de <https://github.com/mpv-player/mpv>).
- **Origen:** <https://github.com/mpv-player/mpv> — <https://mpv.io> — build/receta: <https://github.com/shinchiro/mpv-winbuild-cmake>
- **Uso:** se distribuye como **ejecutable separado** (`mpv\mpv.exe` junto a `tidal-desktop.exe`) y se controla por un *named pipe* local; no se enlaza dentro de la aplicación. La versión mínima 0.41 responde a que el modelo de amenaza del IPC depende de los controles de pipe restringido de mpv 0.41+. `vendor\mpv\mpv.exe` no se versiona en el repositorio: lo descarga el script de fetch (que también rechaza versiones anteriores a 0.41).

## Oferta escrita de código fuente correspondiente (GPLv2 §3(b)): mpv

El ejecutable separado `mpv\mpv.exe` incluido en esta release es un build de shinchiro/mpv-winbuild-cmake de mpv, distribuido bajo GNU GPL v2 o posterior (por defecto). La versión exacta y la línea de compilación del binario empaquetado se registran en `mpv\VERSION.txt`, generado por `scripts\build-release.ps1` a partir de la copia validada en staging.

**Oferta escrita (GPLv2, sección 3(b)):** por este medio se ofrece, a cualquier tercero, una copia completa y legible por máquina del Código Fuente Correspondiente (*Corresponding Source*) del build exacto de `mpv\mpv.exe` empaquetado en esta release —incluido el código fuente de mpv y el de las dependencias cubiertas por GPL compiladas dentro de ese binario— en un medio físico (por ejemplo, CD/DVD o memoria USB), por un cargo no mayor que el costo de realizar físicamente la distribución del código fuente. Esta oferta es válida por al menos tres (3) años desde la fecha de distribución de esta release. Para solicitarla, abrí un issue en <https://github.com/MaxiGP0/RusTidal-desktop/issues> indicando la versión exacta que figura en `mpv\VERSION.txt`.

Fuentes correspondientes y ubicaciones:

- **Código fuente de mpv:** <https://github.com/mpv-player/mpv>. La línea `Upstream mpv source:` de `mpv\VERSION.txt` resuelve el origen a partir de la versión validada en staging:
  - si la versión tiene sufijo `-g<commit>` (por ejemplo `v0.42.0-3-g902818753`), el origen es el commit `902818753`: <https://github.com/mpv-player/mpv/commit/902818753>;
  - si la versión no tiene ese sufijo (por ejemplo `mpv 0.41.0`, normalizada `v0.41.0`), el origen es la etiqueta/release upstream `v0.41.0`: <https://github.com/mpv-player/mpv/releases/tag/v0.41.0> (sin búsqueda de commit).
- **Receta de build de Windows, scripts y fuentes/parches de las dependencias (incluidas las cubiertas por GPL):** <https://github.com/shinchiro/mpv-winbuild-cmake>. Cuando el binario se obtuvo del archivo de una release, `mpv\VERSION.txt` registra la etiqueta de release de shinchiro, su URL, el nombre del asset y la revisión de la receta (commit resuelto best-effort con la API de GitHub; si no se pudo resolver, `unresolved` y la URL del tag). El sidecar `vendor\mpv\PROVENANCE.txt` no se copia a `dist`: sus campos sólo se aceptan en `VERSION.txt` si la versión/header registrados coinciden con la copia validada en staging; si falta, es inválido o no coincide, `VERSION.txt` incluye una línea explícita `Build provenance: not recorded for this copy ...`.
- **Avisos y licencias de mpv en la release:** `licenses\mpv-Copyright.txt`, `licenses\GPL-2.0.txt` y `licenses\LGPL-2.1.txt` (textos completos upstream de `Copyright`, `LICENSE.GPL` y `LICENSE.LGPL`).

## Dependencias de Rust (runtime y build)

Todas se obtienen de crates.io. Las licencias de la tabla son las declaradas en los metadatos de cada crate directo; los avisos de copyright, autores, repositorio y textos completos de todos los crates empaquetados para Windows (directos y transitivos, 341 paquetes) están en [`THIRD_PARTY_LICENSES.txt`](THIRD_PARTY_LICENSES.txt); el tarball de Linux incluye un archivo equivalente generado para `x86_64-unknown-linux-gnu`.

| Crate | Versión | Licencia (SPDX) | Origen |
|---|---|---|---|
| `souvlaki` | 0.9.3 | MIT | <https://github.com/Sinono3/souvlaki> |
| `lofty` | 0.26.0 | MIT OR Apache-2.0 | <https://github.com/Serial-ATA/lofty-rs> |
| `rfd` | 0.18.0 | MIT | <https://github.com/PolyMeilex/rfd> |
| `tokio` | 1.54.2 | MIT | <https://github.com/tokio-rs/tokio> |
| `reqwest` | 0.13.5 | MIT OR Apache-2.0 | <https://github.com/seanmonstar/reqwest> |
| `image` | 0.25.10 | MIT OR Apache-2.0 | <https://github.com/image-rs/image> |
| `serde` | 1.0.230 | MIT OR Apache-2.0 | <https://github.com/serde-rs/serde> |
| `serde_json` | 1.0.157 | MIT OR Apache-2.0 | <https://github.com/serde-rs/json> |
| `anyhow` | 1.0.105 | MIT OR Apache-2.0 | <https://github.com/dtolnay/anyhow> |
| `thiserror` | 2.0.21 | MIT OR Apache-2.0 | <https://github.com/dtolnay/thiserror> |
| `futures` | 0.3.34 | MIT OR Apache-2.0 | <https://github.com/rust-lang/futures-rs> |
| `base64` | 0.23.1 | MIT OR Apache-2.0 | <https://github.com/marshallpierce/rust-base64> |
| `chrono` | 0.4.46 | MIT OR Apache-2.0 | <https://github.com/chronotope/chrono> |
| `dirs` | 7.0.0 | MIT OR Apache-2.0 | <https://codeberg.org/dirs/dirs-rs> |
| `open` | 5.4.5 | MIT | <https://github.com/Byron/open-rs> |
| `windows` | 0.62.2 | MIT OR Apache-2.0 | <https://github.com/microsoft/windows-rs> |
| `sys-locale` | 0.3.2 | MIT OR Apache-2.0 | <https://github.com/1Password/sys-locale> |
| `tracing` | 0.1.45 | MIT | <https://github.com/tokio-rs/tracing> |
| `tracing-subscriber` | 0.3.24 | MIT | <https://github.com/tokio-rs/tracing> |
| `tracing-appender` | 0.2.6 | MIT | <https://github.com/tokio-rs/tracing> |
| `rand` | 0.8.8 | MIT OR Apache-2.0 | <https://github.com/rust-random/rand> |
| `ed25519-dalek` | 2.2.0 | BSD-3-Clause | <https://github.com/dalek-cryptography/ed25519-dalek> |
| `sha2` | 0.10.9 | MIT OR Apache-2.0 | <https://github.com/RustCrypto/hashes> |

**Notas de uso:**

- `souvlaki`: integración con Windows System Media Transport Controls (SMTC) y teclas multimedia.
- `lofty`: lectura/escritura de etiquetas y portada embebida en FLAC y M4A durante las descargas.
- `rfd`: selector nativo de carpeta para las descargas.
- `reqwest` (con `rustls`): cliente HTTP; arrastra dependencias criptográficas transitivas (por ejemplo `rustls`, `ring`/`aws-lc-rs`) con sus propias licencias permisivas (ISC, OpenSSL, MIT, Apache-2.0, BSD).
- `tokio`: runtime asíncrono de los workers de API y descargas.
- `windows`: ventana oculta propia y bombeo de mensajes Win32 del hilo de controles multimedia para SMTC en Windows (API WinRT/Win32).
- `ed25519-dalek`: verificación Ed25519 (`verify_strict`) de la firma del manifiesto de actualizaciones `latest.json` publicado en las releases; `sha2`: SHA-256 del instalador descargado y de otros hashes internos.

### Sólo para desarrollo y pruebas (no se distribuyen)

Estos crates no forman parte del binario release ni de `THIRD_PARTY_LICENSES.txt`.

| Crate | Versión | Licencia | Origen | Uso |
|---|---|---|---|---|
| `wiremock` | 0.6.5 | MIT OR Apache-2.0 | <https://github.com/LukeMathWalker/wiremock-rs> | Servidor HTTP simulado en tests; no forma parte del binario release. |
| `tempfile` | 3.27.0 | MIT OR Apache-2.0 | <https://github.com/Stebalien/tempfile> | Directorios temporales en tests; no forma parte del binario release. |

## Dependencias transitivas

Además de las dependencias directas, el binario release incluye crates transitivos resueltos en `Cargo.lock` (el lockfile lista 576 paquetes de crates.io, incluidos los de compilación, tests y plataformas que no son Windows). Para `x86_64-pc-windows-gnu`, `THIRD_PARTY_LICENSES.txt` cubre los 341 paquetes de runtime y build efectivamente resueltos (excluye los 9 paquetes sólo de desarrollo/pruebas), con textos deduplicados: predominan MIT, Apache-2.0, BSD, ISC, Zlib, Unicode-3.0, Unlicense, CC0 y BSL-1.0; también hay componentes bajo MPL-2.0 (`option-ext`, transitiva de `dirs`) y la pila criptográfica de `rustls`. El tarball de Linux incluye una copia de `THIRD_PARTY_LICENSES.txt` generada para `x86_64-unknown-linux-gnu` con los paquetes resueltos para ese target. Para el detalle exacto de cada crate, versión y licencia, ver `THIRD_PARTY_LICENSES.txt` y `Cargo.lock`.

## Marcas y contenido

- TIDAL y sus logotipos son marcas de sus titulares. Este proyecto no reclama ningún derecho sobre ellos ni sobre el catálogo que se reproduce o descarga con la cuenta del usuario.
- Las descargas que realiza la aplicación son para **uso personal**; el usuario es responsable de cumplir los términos de servicio de TIDAL y la legislación aplicable.
