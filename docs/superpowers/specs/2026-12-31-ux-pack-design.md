# Paquete UX: atajos de teclado, ayuda, recientes y temporizador — Diseño

- **Fecha:** 2026-12-31
- **Estado:** propuesto para aprobación
- **Repo:** `MaxiGP0/RusTidal-desktop` (RusTidal `tidal-desktop`)
- **Release objetivo:** `0.6.0` (features nuevas; sin crates nuevos)

## 1. Intención y por qué

RusTidal ya cubre catálogo, reproducción, descargas, isla dinámica y actualización automática. Faltan dos cosas de uso diario que no requieren tocar la API de TIDAL ni agregar dependencias:

1. **Control más rápido desde el teclado**, con una chuleta de atajos visible para no tener que recordarlos.
2. **Un Home más personal y un temporizador de reproducción**: volver a escuchar lo último que sonó y poder dejar música sin tener que acordarse de pausar/detener.

El pedido del usuario fue "ver en qué se puede mejorar la aplicación y hacerlo" y, tras el relevamiento, eligió **ambas** líneas (atajos + chuleta, y recientes + temporizador).

## 2. Goals

- Atajos nuevos sin romper los actuales (`Space`, `Ctrl+←/→`, `Ctrl+F`, `Ctrl+Q`, `Esc`) ni el gating de campos de texto.
- Modal "Atajos de teclado" bilingüe, accesible por `?`/`F1` y por un botón en Ajustes → Acerca de, cerrable con `Esc`/botón/click afuera.
- Historial local de hasta 20 pistas reproducidas, persistido entre reinicios, sin duplicados, expuesto como carrusel **Recientes** al principio de Home cuando hay entradas; se puede limpiar con confirmación.
- Temporizador de reproducción en Ajustes → Reproducción:
  - **Pausar en 15 / 30 / 60 min** (cuenta regresiva, reemplazable, cancelable).
  - **Detener al finalizar la pista actual** (sin avanzar a la siguiente).
  - Debe funcionar también con la ventana minimizada/tapada (lógica de fondo de `App::logic`/`background_tick`).
- Todo bilingüe ES/EN vía `src/i18n.rs`, con tests, READMEs equivalentes y CI verde en los 3 SO.

## 3. Non-goals

- No cambiar descargas, reanudación de descargas, temas, ecualizador, selector de salida, bandeja del sistema ni instancia única.
- No agregar crates ni cambiar features de `windows`; `THIRD_PARTY_LICENSES.txt` no cambia de paquetes.
- No persistir ni sincronizar entre dispositivos el historial ni el temporizador.
- No agregar controles de temporizador en la barra Now Playing en esta iteración (se evita romper el layout ajustado de 1024 px).
- No cambiar la API de TIDAL ni el formato de sesión/cola.

## 4. Restricciones

- `Prefs` debe seguir siendo compatible con `config.json` viejos (`#[serde(default)]`, defaults y sanitize al cargar).
- Los atajos nuevos no deben dispararse mientras un `TextEdit`/campo de texto tenga foco (salvo los globales existentes).
- El temporizador es estado de ejecución (no se guarda al cerrar la app); al reiniciar arranca apagado.
- El historial jamás guarda tokens ni rutas; sólo metadatos de pista ya presentes en `QueueTrack`.
- `cargo fmt --all -- --check`, suite completa, `cargo clippy --all-targets --locked`, licencias y paridad de READMEs (misma cantidad de líneas) deben quedar verdes.
- `CARGO_BUILD_JOBS=1`; sin builds concurrentes.

## 5. Enfoques considerados

### Atajos y ayuda
- **A (elegido):** ampliar la tabla pura `ShortcutAction`/`shortcut_for_key`/`shortcut_allowed` existente y agregar un modal estático bilingüe renderizado con `egui::Modal`.
- B: keybindings configurables y persistidos en `Prefs`. Mucho más alcance (captura de teclas, conflictos, UI, tests) y no era el pedido.
- C: sólo botones/menús sin atajos. No resuelve el uso diario con teclado.

### Recientes en Home
- **A (elegido):** `Prefs.recent_tracks: Vec<QueueTrack>` (máx. 20), deduplicado, escrito por el `ConfigWriter` existente vía `persist_prefs`; carrusel nuevo en Home reutilizando el estilo de tarjetas de mixes.
- B: archivo separado `history.json` con load/save propio. Duplica persistencia y manejo de locks sin beneficio.
- C: historial vía API de TIDAL. No hay endpoint fiable en el flujo actual y requeriría red.

### Temporizador
- **A (elegido):** estado runtime `SleepTimer` en `App`, verificado desde `background_tick` (corre en `App::logic` también oculta), reutilizando la semántica de pausa de media controls y el control de prefetch/`ClearNext` existente.
- B: timer dentro del worker mpv/script. No es portable ni testeable con el fake pipe.
- C: persistir deadline en config. Un temporizador de apagado que sobrevive a cerrar la app no aporta y complica la semántica.

## 6. Diseño detallado

### 6.1 Atajos de teclado

Tabla final (los nuevos son no-globales: sólo se disparan si no hay campo de texto enfocado, salvo los globales ya existentes):

| Atajo | Acción | Global (mientras se escribe) |
|---|---|---|
| `Space` | Reproducir / pausar | No (existente) |
| `Ctrl+←` / `Ctrl+→` | Pista anterior / siguiente | Sí (existente) |
| `Shift+←` / `Shift+→` | Retroceder / avanzar 10 s | No |
| `Ctrl+↑` / `Ctrl+↓` | Volumen +5 / −5 (clamp 0..=100) | No |
| `M` | Silenciar / reactivar | No |
| `S` | Alternar shuffle | No |
| `R` | Ciclar repetir (off → cola → pista) | No |
| `L` | Me gusta / quitar me gusta de la pista actual | No |
| `?` o `F1` | Abrir/cerrar ayuda de atajos | No |
| `Ctrl+F` | Buscar (enfocar campo) | Sí (existente) |
| `Ctrl+Q` | Salir | Sí (existente) |
| `Esc` | Cerrar modal/confirmación/popup o limpiar foco de búsqueda | No (existente) |

Semántica:
- `Shift+←/→`: sólo con `has_media_target()` y `playback.duration` finito > 0; calcula `seek_to((current_position() ± 10.0).max(0.0))` (el clamp superior ya lo hace `seek_to`). No hace nada sin duración válida.
- `Ctrl+↑/↓`: nuevo `App::adjust_volume(delta: i16)` que suma al volumen actual, clampea 0..=100, llama a `set_volume` y `persist_prefs()`. `M` usa `toggle_mute()` existente.
- `S`/`R`: requieren `has_media_target()` (igual que los botones deshabilitados de la barra) y llaman a `toggle_shuffle_pref()` / `cycle_repeat_pref()`.
- `L`: requiere pista actual (`current_playback_track_id()`), membresía de favoritos conocida (`library.loaded[LibraryTab::Tracks.index()]`) y sesión activa si aplica; llama a `set_track_favorite(id, !is_track_favorite(id))`. Si no se conoce la membresía, no hace nada (como el corazón deshabilitado).
- `?`/`F1`: abre el modal de ayuda. Si ya está abierto, `?`/`F1`/`Esc` lo cierran; mientras está abierto ningún otro atajo dispara acciones.
- Los eventos manejados se consumen del stream de egui como hoy; los no manejados quedan para widgets/menús. `Esc` sólo se consume si `handle_escape` cerró algo.

**Modal de ayuda (`src/ui/shortcuts_help.rs`):**
- Estado `shortcuts_help_open: bool` en `SettingsUiState` (default false).
- Se renderiza en `ui::show` junto a los demás modales (después de `show_sign_out_confirm`, antes de toasts).
- Título + grilla/lista de filas "tecla — descripción" con todas las filas de la tabla; botón Cerrar; `Esc`, click en backdrop y botón cierran. `handle_escape` lo cierra primero.
- Botón "Ver atajos de teclado" en Ajustes → Acerca de que abre el modal.
- Claves mostradas como notación técnica localizada sólo en símbolos (`Ctrl+←`, `Shift+→`, `F1`, etc.); las descripciones salen de `Strings` ES/EN.
- README.md y README.es.md actualizan la tabla de atajos con las filas nuevas (misma cantidad de filas en ambos).

### 6.2 Recientes en Home

**Datos y persistencia**
- `Prefs.recent_tracks: Vec<QueueTrack>` con `#[serde(default)]`, default vacío; `RECENT_TRACKS_MAX = 20`.
- Sanitize al cargar (`load_config`, junto a `island.sanitize()`): descartar pistas con `id == 0` o título vacío/espacios, deduplicar por `id` conservando la primera aparición (más reciente) y truncar a 20.
- `App::record_recent_track(track: &QueueTrack)`: si es válida, quita cualquier entrada con el mismo `id`, inserta al frente (la entrada nueva reemplaza metadatos) y trunca a 20. Si el resultado no cambió (misma pista ya primera e igual), no persiste. Si cambió, llama a `persist_prefs()` (writer ordenado existente, sin archivos nuevos).
- Se registra recién cuando mpv confirma el inicio real: `handle_player_started` en la rama que confirma `awaiting_start` con token válido (cubre reproducción normal, gapless adoptado, radio, descargas locales y reanudaciones) y en la rama de recuperación tras error de media que adopta el prefetch ya confirmado. No se registra al encolar, precargar o fallar una resolución.
- `QueueTrack` ya deriva `Serialize`/`Deserialize` y tiene todos los metadatos necesarios (id, título, artistas, artista, álbum, ids, portada, duración, badge de calidad). Se guarda con `playlist_item_id` tal cual o normalizado a `None` (no se usa al reproducir desde recientes).

**Home**
- En `home::show`, dentro del `ScrollArea` y antes de las secciones de mixes, si `recent_tracks` no está vacío se renderiza la sección **Recientes**:
  - Header con título localizado y botón chico "Limpiar" a la derecha.
  - Carrusel horizontal (`ScrollArea::horizontal`, id salt propio) con tarjetas del mismo tamaño/estilo que las de mixes (portada 160×160, título de pista, subtítulo con artistas, hover/focus/pressed, Enter con foco y `scroll_to_me` al recibir foco).
  - Click o `Enter` con foco en una tarjeta reproduce esa pista ya mismo con un nuevo `App::play_recent_track(&QueueTrack)` que replica el patrón de `play_download_entry`: limpia intención de radio, `queue.play_now(&[track], 0)` y `start_track` (o `stop_playback_internal` si no hay pista). Esto reemplaza la cola por esa pista única. `Space` sigue siendo el atajo global de play/pausa (se consume antes de la UI, igual que con el resto de controles enfocados); las tarjetas se activan con click o `Enter`.
- Si no hay recientes, la sección no se muestra (Home queda igual que antes; tests existentes no se ven afectados).
- **Limpiar:** `HomeState.recent_clear_confirm: bool`; el botón abre un modal de confirmación (patrón `show_sign_out_confirm`/`show_remove_download_confirm`) con texto localizado, botones "Limpiar" (peligro) y "Cancelar". Confirmar vacía `prefs.recent_tracks`, llama a `persist_prefs()` y cierra; Cancelar/Esc/backdrop no cambian nada. `handle_escape` lo cierra; el modal se renderiza desde `ui::show` (p. ej. `home::show_clear_confirm(ctx, app)`).
- Los recientes se muestran también si el usuario está offline/sin sesión siempre que Home sea visible; reproducir una pista no descargada fallará por los caminos existentes (toast de error); una descargada se reproduce local.

### 6.3 Temporizador de reproducción

**Estado runtime**
- `#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)] pub enum SleepTimer { #[default] Off, Countdown { deadline: Instant, minutes: u16 }, EndOfTrack }`. `minutes` recuerda el preset elegido (15/30/60) para resaltar ese botón mientras la cuenta regresiva siga activa aunque el restante ya no coincida con el preset.
- Campo `sleep_timer: SleepTimer` en `App` (no serializado; default `Off`). Se agrega a los constructores/`test_env_parts`.
- `pub fn set_sleep_timer(&mut self, timer: SleepTimer)` con transiciones de prefetch:
  - Al entrar en `EndOfTrack`: cancela el prefetch en curso/encolado y envía `PlayerCmd::ClearNext` (no debe quedar una siguiente encolada en mpv que arranque por gapless).
  - `update_prefetch()` retorna temprano (limpiando prefetch y enviando `ClearNext` si hacía falta) mientras el modo sea `EndOfTrack`, por lo que toggles de shuffle/repeat o un `start_track` manual no vuelven a encolar la siguiente.
  - Al salir de `EndOfTrack` (a `Off` o `Countdown`): llama a `update_prefetch()` para restaurar el gapless/prefetch normal.
  - `arm_sleep_countdown(minutes)` / helpers de UI construyen `Countdown { deadline: Instant::now() + minutes*60 s, minutes }`; `cancel_sleep_timer()` pone `Off` y restaura prefetch. El botón del preset elegido se muestra activo mientras `Countdown.minutes` coincida (aunque el restante ya no sea el inicial).
- **EndOfTrack en EOF:** en `handle_track_ended`, tras las guardas actuales (`status == Playing && !awaiting_start`), si `sleep_timer == EndOfTrack`: pasar a `Off`, no avanzar la cola y llamar a `stop_playback_internal()` (mpv detenido, cola/pista actual conservadas, sin `TrackEnded` de la siguiente). No debe quedar `ClearNext` pendiente ni sonar la siguiente.
- **EndOfTrack y paradas manuales:** `stop_playback_internal` (y `stop_at_failure_cap`/errores terminales equivalentes) limpian `EndOfTrack` para no dejar el estado "se detendrá al finalizar" colgado sin reproducción. `next_manual`/`previous_manual` no lo cancelan: el temporizador sigue armado y detendrá al finalizar la nueva pista actual.
- **Countdown:** `poll_sleep_timer_at(now: Instant)` (llamado desde `background_tick`, por lo que corre también con la ventana minimizada/tapada) comprueba `deadline <= now`; al vencer pasa a `Off` y aplica la misma semántica que un evento `MediaControlEvent::Pause` (pausa absoluta si hay sesión mpv viva, `pause_pending` si está `Loading`, pausa absoluta en gapless awaiting), sin hacer nada si ya está pausado/detenido/sin target. No cierra la app.
- `background_tick` programa `ctx.request_repaint_after` hasta el deadline mientras haya un `Countdown` activo (y la UI de Ajustes refresca cada ≤1 s para mostrar el restante). El temporizador no se persiste entre reinicios.

**UI en Ajustes → Reproducción**
- Debajo de calidad/gapless, bloque "Temporizador de apagado":
  - Nota: "No se guarda al cerrar la app."
  - Fila de botones: "15 min", "30 min", "60 min", "Al finalizar la pista" (small buttons secondary; cuentan como selección si coinciden con el estado activo, p. ej. variante primaria/activo).
  - Si hay `Countdown` activo: texto de estado "Se pausará en {time}" con `mm:ss` restante (plantilla i18n) y botón "Cancelar".
  - Si hay `EndOfTrack` activo: texto "Se detendrá al finalizar la pista actual" y botón "Cancelar".
  - Volver a elegir una opción reemplaza el temporizador existente; Cancelar limpia todo.
- Textos nuevos en `Strings` ES/EN (títulos, opciones, estados, confirmación de limpiar recientes, ayuda de atajos, botón de ayuda).

## 7. Archivos que se tocan (orientativo)

- `src/config.rs`: `Prefs.recent_tracks` (default, sanitize al cargar), tests.
- `src/app.rs`: `ShortcutAction`/mapeo/`handle_shortcuts`/`handle_escape`, `adjust_volume`, `play_recent_track`, `record_recent_track` + hook en `handle_player_started`, `SleepTimer`, `set_sleep_timer`/`cancel_sleep_timer`/`poll_sleep_timer_at`, `update_prefetch`/`handle_track_ended`/`stop_playback_internal`/`background_tick`, campos de estado, tests.
- `src/ui/shortcuts_help.rs` (nuevo): modal de ayuda; `src/ui/mod.rs` lo declara y lo muestra en `show`; `handle_escape` lo cierra.
- `src/ui/settings.rs`: botón en Acerca de + sección de temporizador en Reproducción.
- `src/ui/home.rs`: sección Recientes, tarjeta, modal/confirmación de limpiar.
- `src/ui/now_playing.rs`: sólo si hace falta reutilizar `format_time`/helpers existentes (no se cambia el layout de la barra).
- `src/i18n.rs`: strings ES/EN y listas exhaustivas de paridad.
- `README.md`, `README.es.md`: tabla de atajos, Features (Recientes, temporizador), Known limitations si aplica; paridad de líneas.
- `Cargo.toml`, `Cargo.lock`, `THIRD_PARTY_NOTICES.md`, `THIRD_PARTY_LICENSES.txt`: versión `0.6.0` (encabezados y ejemplos de README).

## 8. Pruebas y verificación

- **Atajos:** mapeo puro para cada tecla/modificador; gating por foco de texto (nuevos no globales, existentes globales intactos); acciones: seek ±10 (y no-op sin duración), volumen ±5 con clamp y `prefs.volume`, mute, shuffle, repeat, like (con membresía conocida vs desconocida), abrir/cerrar ayuda; eventos consumidos; repeat ignorado; Escape cierra ayuda; ayuda bloquea otras acciones.
- **Ayuda:** modal se renderiza con textos ES/EN, botón en Ajustes lo abre, Esc/click/botón cierran; i18n parity.
- **Recientes:** default vacío, legacy config sin campo, sanitize (id 0/título vacío/dedupe/truncado 20), `record_recent_track` en `Started` (normal, gapless, error-recovery), no registra antes de `Started`, dedupe y orden, persistencia vía config writer, Home renderiza tarjetas y no muestra sección vacía, click/Enter reproduce, limpiar pide confirmación y persiste, Esc/Cancelar no borran.
- **Temporizador:** set/cancel/switch de `EndOfTrack` limpia/restaura prefetch y envía `ClearNext`; EOF con `EndOfTrack` detiene sin avanzar y limpia el estado; parada manual limpia `EndOfTrack`; `Countdown` vencido en `background_tick` envía pausa (live Playing, Loading→pause_pending) y limpia; antes del deadline no pausa; UI de Ajustes refleja estado/restante y botones; timer no persiste en config.
- **Regresión:** suite completa (`cargo test --locked`), fmt, clippy sin warnings nuevos, licencias, READMEs 295+ líneas equivalentes (misma cantidad entre sí), CI 3 SO.

## 9. Riesgos y mitigaciones

- **Historial en `config.json`:** crece acotado a 20 pistas con metadatos; escritura sólo al iniciar pista nueva (no por frame); `persist_prefs` ya maneja writer/locks y login pendiente. Riesgo de escrituras extra en tests existentes → revisar tests que asumen estado de config.
- **Recientes es historial local del dispositivo:** `Prefs.recent_tracks` sobrevive a cerrar sesión (no es dato de la cuenta TIDAL ni se sincroniza); sólo se borra con "Limpiar" o al eliminar el perfil. Se documenta en la UI/README y se testea que `sign_out()` no lo borra ni lo expone fuera de Home.
- **Ayuda abierta:** mientras el modal de atajos está abierto, `?`/`F1`/`Esc` lo cierran (los eventos de atajos reconocidos se consumen/ignoran) y ningún otro atajo dispara acciones, incluidos los globales `Ctrl+Q`, `Ctrl+F` y `Ctrl+←/→`.
- **Atajos de una letra:** sólo activos sin foco de texto; se consumen para que widgets enfocados no reaccionen dos veces; se documentan en README y modal. `Enter` sobre una tarjeta enfocada de Recientes la activa; `Space` queda para play/pausa global.
- **`EndOfTrack` vs gapless:** se suprime el prefetch al armar y se limpia la siguiente en mpv; al cancelar/cambiar a countdown se restaura con `update_prefetch()`. Tests cubren ambos caminos.
- **Temporizador oculto:** vive en `background_tick` (`App::logic`), que corre minimizado/tapado; se agenda repaint al deadline. Test unitario llama `background_tick`/`poll_sleep_timer_at` sin UI.
- **Layout de Home:** la sección nueva sólo aparece con historial; los tests existentes con historial vacío no cambian.

## 10. Llamadas del diseñador (corregibles)

- Teclas elegidas: `Shift+←/→` seek ±10 s, `Ctrl+↑/↓` volumen ±5, `M` mute, `S` shuffle, `R` repeat, `L` like, `?`/`F1` ayuda.
- Countdown **pausa** (no cierra app ni borra cola); "Al finalizar la pista" **detiene** sin avanzar y conserva la cola/pista actual.
- Recientes: máximo 20, orden más reciente primero, dedupe por id, click/`Enter` reproduce esa pista sola; historial local del dispositivo que sobrevive cerrar sesión; limpiar requiere confirmación. `Space` sigue siendo play/pausa global también con una tarjeta enfocada.
- Ayuda también accesible desde Ajustes → Acerca de; sin controles de temporizador en la barra Now Playing.
- Release objetivo `0.6.0`.
