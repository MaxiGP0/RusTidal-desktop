# Isla dinámica de RusTidal — Plan de implementación

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Agregar a RusTidal una isla flotante, always-on-top, transparente y totalmente configurable (elementos libres, plantillas, presets, controles básicos, letra, portada, progreso) que funcione sobre el escritorio y juegos borderless sin robar foco.

**Architecture:** Un segundo viewport inmediato de egui/eframe dentro de la misma app comparte `&mut App` y se renderiza con los datos existentes de cola/playback/letras/portadas. Un shim Win32 maneja los estilos de ventana (`WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW`), topmost, posición en píxeles físicos, captura de mouse y cursor global para arrastrar/redimensionar. La edición libre vive en la isla (mover/redimensionar elementos) y en una sección nueva de Ajustes (propiedades numéricas, estilos, plantillas y presets).

**Tech Stack:** Rust (edition 2024), eframe/egui 0.38 (wgpu), `windows 0.62` (ya presente), serde/serde_json, tests unitarios/headless de egui.

**Spec:** `docs/superpowers/specs/2026-12-27-dynamic-island-design.md`

## Global Constraints

- Target principal Windows 10/11 x64; el proyecto debe seguir compilando y pasando tests en Linux y macOS (CI 3 SO). El shim Win32 es `#[cfg(target_os = "windows")]`; en otras plataformas hay fallback no-op/best-effort.
- Sin crates nuevos: solo features adicionales del `windows = "0.62"` ya existente (`Win32_Graphics_Gdi`, `Win32_System_Threading`). `THIRD_PARTY_LICENSES.txt` no debe cambiar de paquetes.
- Toda copia visible al usuario va en `src/i18n.rs` (`Strings`), con tablas ES y EN completas; prohibido hardcodear texto de UI.
- No romper los 923 tests existentes ni el comportamiento de cola, reproducción, letras, portadas, SMTC ni atajos. `CARGO_BUILD_JOBS=1`; nunca ejecutar `cargo` en paralelo.
- No commitear `dist/`, `target/`, `vendor/`, `.cargo/`, `.superpowers/`.
- La isla no debe robar foco (`WS_EX_NOACTIVATE`), debe quedar sobre juegos borderless, respetar click-through y mantener bajo consumo cuando está pausada.
- Todos los límites del spec: lienzo `140..=1600 × 56..=1200`; `max_lines` de letra `1..=3`; máx. 20 presets; el botón "Editar isla" solo se habilita con "Mostrar isla" activo; click-through se sale desde la ventana principal (hay nota visible).
- Versión objetivo de la release: `0.5.0`; README.md y README.es.md equivalentes (mismas secciones/viñetas).

## Review Focus

1. **Clics sobre juegos borderless sin robar foco:** presionar play/next/prev debe actuar sin activar la isla ni pausar el juego; el shim debe aplicar `WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW` y el hit-test de controles debe funcionar con puntero. Test: Task 10 crea una ventana oculta real en Windows y verifica los bits de estilo; Task 6 verifica clics de controles en headless; check manual con juego borderless.
2. **Posición fuera de pantalla / multi-monitor / DPI mixto:** una posición guardada en un monitor desconectado debe recuperarse arriba-centro del primario; el arrastre debe usar píxeles físicos y no oscilar. Test: Task 3 prueba `recover_window_position` con monitores negativos/desconectados y `dragged_window_position`.
3. **Letras y textos vacíos, largos o sin track:** sin reproducción, sin letra, letra plana, títulos/artistas largos o con acentos no deben entrar en pánico ni desbordar el rect. Test: Tasks 5 y 6 renderizan esos casos y verifican textos/truncado/estado vacío.
4. **Duración cero / desconocida / NaN en progreso y tiempo:** clic en progreso no debe hacer seek ni dividir por cero; tiempos deben mostrar `0:00`. Test: Tasks 3 y 6 cubren `duration=0`, `NaN` y click en progreso deshabilitado.
5. **Ciclo edición / click-through / apagado de isla:** editar debe forzar click-through a `false`, apagar "Mostrar isla" durante edición debe terminar la edición y cerrar el viewport, y el botón de edición debe estar deshabilitado con la isla apagada. Test: Tasks 4, 7 y 8 cubren el estado y los comandos de viewport.

---

## File Structure

| Archivo | Responsabilidad |
|---|---|
| `src/island.rs` (crear) | Modelo puro serializable, defaults, plantillas, sanitize, presets, geometría de edición, formato de tiempo/letra/progreso, matemática de ventana/posición. Sin egui. |
| `src/island_native.rs` (crear) | Fachada cross-platform + shim Win32 (buscar HWND del proceso, estilos, topmost, rect/posición, cursor global, captura, monitores). |
| `src/ui/island.rs` (crear) | `IslandUiState`, viewport inmediato, render de la isla, controles/progreso/letra, overlay de edición y arrastres. |
| `src/ui/island_settings.rs` (crear) | Sección "Isla dinámica" de Ajustes: toggles, plantillas, presets, lienzo/fondo, lista e inspector de elementos. |
| `src/config.rs` (modificar) | `Prefs.island: IslandPrefs`, default, sanitize al cargar, tests de config vieja. |
| `src/i18n.rs` (modificar) | Nuevos campos `Strings` ES/EN para toda la isla y sus ajustes. |
| `src/app.rs` (modificar) | Campo `island_ui`, constructores, llamada a `show_window`, flush de prefs con debounce, `clear_color` transparente, cierre en shutdown, métodos de estado. |
| `src/ui/mod.rs` (modificar) | Declarar `island` e `island_settings`. |
| `src/ui/settings.rs` (modificar) | Llamar a `island_settings::show_section`; hacer `section` visible al módulo hermano; actualizar tests de secciones. |
| `src/main.rs` (modificar) | `mod island; mod island_native;`. |
| `Cargo.toml` / `Cargo.lock` (modificar) | Features Windows extra y versión `0.5.0` al final. |
| `README.md`, `README.es.md`, `THIRD_PARTY_NOTICES.md`, `THIRD_PARTY_LICENSES.txt` (modificar) | Documentación y versión de release. |

---

### Task 1: Modelo `IslandPrefs`, defaults, plantillas y sanitize

**Files:**
- Create: `src/island.rs`
- Modify: `src/main.rs`, `src/config.rs`
- Test: tests dentro de `src/island.rs` y `src/config.rs`

**Interfaces:**
- Consumes: nada previo.
- Produces: `IslandPrefs`, `IslandBackground`, `IslandElements`, `CoverElement`, `TextElement`, `TimeElement`, `ProgressElement`, `LyricsElement`, `ControlsElement`, `BadgeElement`, `IslandRect`, `IslandTemplate`, `IslandPreset`, `IslandElementKind`, `TextWeight`, `TextAlign`, `TimeFormat`; `IslandPrefs::sanitize(&mut self)`, `apply_template(&mut self, IslandTemplate)`, `IslandElements::{rect, rect_mut, visible, visible_mut}`, `IslandElements::template(IslandTemplate)`, `Prefs.island`.

- [ ] **Step 1: Escribir tests que fallan** en `src/island.rs`:
  - `island_defaults_and_serde_roundtrip`: default `enabled=false`, `canvas=[440.0,88.0]`, `click_through=false`, `position=None`; serde JSON roundtrip preserva todo; plantilla Horizontal por defecto.
  - `templates_fit_canvas_and_sanitize_keeps_elements_inside`: para `IslandTemplate::ALL`, cada elemento con `visible || !visible` cumple `x>=0,y>=0,x+w<=canvas[0],y+h<=canvas[1]`; `apply_template` cambia `canvas/background/elements` pero conserva `enabled`, `click_through`, `position`, `presets`.
  - `sanitize_clamps_extreme_values`: canvas `[1.0, 99999.0]` → `ISLAND_MIN_CANVAS`/`ISLAND_MAX_CANVAS`; rects fuera de lienzo se reubican dentro; `font_size` 0/999 → `8..=72`; radios >200 → 200; `max_lines` 0/99 → `1..=3`; presets >20 se truncan; nombres vacíos se descartan.
  - En `src/config.rs`: `legacy_config_without_island_loads_default_island` (JSON sin campo `island` deserializa y `Prefs::default().island` coincide; `load_config` aplica `sanitize()` a valores fuera de rango).
- [ ] **Step 2: Ejecutar** `cargo test --locked island_ -- --nocapture` y confirmar que falla por módulo/tipos inexistentes.
- [ ] **Step 3: Implementar**:
  - `src/main.rs`: `mod island;`.
  - `src/island.rs`: constantes `ISLAND_VIEWPORT_TITLE = "RusTidal Island"`, `ISLAND_MIN_CANVAS = [140.0, 56.0]`, `ISLAND_MAX_CANVAS = [1600.0, 1200.0]`, `ISLAND_MAX_PRESETS = 20`; structs/enums del spec con `#[serde(default)]` y derives `Clone, Debug, PartialEq, Serialize, Deserialize`; defaults de plantilla Horizontal con rects aproximados del spec (coordenadas exactas en constantes, pasando los tests de encaje); `IslandPrefs::sanitize` y `apply_template`; `IslandElements` accessors por `IslandElementKind` (índice estable 0..8 en orden: Cover, Title, Artist, Album, Time, Progress, Lyrics, Controls, Quality); `IslandElementKind::ALL`.
  - `src/config.rs`: `pub island: crate::island::IslandPrefs` en `Prefs`; default `IslandPrefs::default()`; en `load_config` llamar `config.prefs.island.sanitize();` antes de devolver.
- [ ] **Step 4: Ejecutar** `cargo test --locked island_` y `cargo test --locked config::` — todos verdes.
- [ ] **Step 5: Commit** `git add src/island.rs src/config.rs src/main.rs && git commit -m "feat: modelo y plantillas de la isla dinamica"`.

---

### Task 2: Presets y geometría pura de edición

**Files:**
- Modify: `src/island.rs`
- Test: tests en `src/island.rs`

**Interfaces:**
- Consumes: tipos de Task 1.
- Produces: `PresetError { EmptyName, LimitReached }`; `IslandPrefs::{save_preset, load_preset, delete_preset}`; `IslandRect { moved, resized, contains }`; `ResizeCorner { TopLeft, TopRight, BottomLeft, BottomRight }`; `IslandElementKind::min_size() -> [f32;2]`; `IslandElements::hit_test(&self, point: [f32;2], include_hidden: bool) -> Option<IslandElementKind>`; `corner_handles(rect: IslandRect, size: f32) -> [(ResizeCorner, IslandRect); 4]`.

- [ ] **Step 1: Escribir tests que fallan**:
  - `presets_save_overwrite_load_delete_and_limit`: nombre vacío/espacios → `Err(EmptyName)`; guardar “Noche” con canvas/elements actuales; modificar prefs y `load_preset(0)` restaura canvas/background/elements pero NO `enabled/click_through/position/presets`; guardar mismo nombre reemplaza (len sigue 1); 20 presets y el 21º distinto → `Err(LimitReached)`; `delete_preset` fuera de rango devuelve false.
  - `moving_rect_clamps_inside_canvas`: rect `(10,10,100,40)` movido `(-50,-50)` con canvas `[300,200]` y min `[40,20]` → `(0,0,100,40)`; movido `(500,500)` → `x+w=300,y+h=200`.
  - `resizing_each_corner_respects_min_and_canvas`: para las 4 esquinas, agrandar dentro del canvas y achicar por debajo del mínimo; nunca sale del canvas ni baja de `min_size`.
  - `hit_test_prefers_topmost_visible_and_falls_back_to_hidden`: solapar controles sobre título → devuelve Controls; ocultar controles → Title; con `include_hidden=false` no devuelve ocultos; con `true` devuelve ocultos si ningún visible coincide.
  - `corner_handles_are_centered_on_four_corners`: 4 handles de tamaño `size` centrados en las esquinas del rect.
- [ ] **Step 2: Ejecutar** `cargo test --locked island::` y ver fallas en los tests nuevos de presets/geometría.
- [ ] **Step 3: Implementar** en `src/island.rs`:
  - `PresetError` con derives `Clone, Copy, Debug, PartialEq, Eq`.
  - `save_preset` recorta nombre, reemplaza coincidencia exacta o agrega si `< ISLAND_MAX_PRESETS`; snapshot `IslandPreset { name, canvas, background, elements }`.
  - Mínimos: Cover `[24,24]`, textos/Time `[40,14]`, Progress `[40,4]`, Lyrics `[60,16]`, Controls `[72,20]`, Quality `[28,14]`.
  - Orden de pintado para hit-test inverso: Controls, Lyrics, Quality, Time, Album, Artist, Title, Progress, Cover; primero visibles y si no hay match y `include_hidden`, ocultos en el mismo orden.
- [ ] **Step 4: Ejecutar** `cargo test --locked island::` — verde.
- [ ] **Step 5: Commit** `git add src/island.rs && git commit -m "feat: presets y geometria de edicion de la isla"`.

---

### Task 3: Tiempo, progreso, letras y matemática de ventana

**Files:**
- Modify: `src/island.rs`
- Test: tests en `src/island.rs`

**Interfaces:**
- Consumes: `IslandRect`, constantes de Tasks 1–2; `crate::lyrics::{LyricLine, ParsedLyrics, active_line}`.
- Produces: `format_time(secs: f64) -> String`; `format_time_value(elapsed: f64, duration: f64, format: TimeFormat) -> String`; `progress_fraction(elapsed: f64, duration: f64) -> f32`; `seek_target(fraction: f32, duration: f64) -> f64`; `LyricDisplayLine { text: String, active: bool }`; `lyric_display_lines(lyrics: &ParsedLyrics, position_secs: f64, max_lines: u8) -> Vec<LyricDisplayLine>`; `control_button_rects(rect: IslandRect, spacing: f32) -> [IslandRect; 3]`; `dragged_window_position(anchor_window: [i32;2], anchor_cursor: [i32;2], cursor: [i32;2]) -> [i32;2]`; `rect_intersects_any_monitor(rect: [i32;4], monitors: &[[i32;4]]) -> bool`; `default_window_position(primary_work: [i32;4], size_px: [i32;2]) -> [i32;2]`; `recover_window_position(saved: [i32;2], size_px: [i32;2], monitors: &[[i32;4]], primary_work: [i32;4]) -> [i32;2]`; `clamp_canvas_size(size: [f32;2]) -> [f32;2]`.

- [ ] **Step 1: Escribir tests que fallan**:
  - `time_formatting_handles_minutes_hours_and_invalid_values`: `format_time(0)=="0:00"`, `65.9=="1:05"`, `3661=="1:01:01"`, `-5/NaN/inf=="0:00"`; Remaining `(65,180)` → `"-1:55"`, duración 0 → `"0:00"`; ElapsedTotal `(65,180)` → `"1:05 / 3:00"`.
  - `progress_and_seek_clamp_and_ignore_invalid_duration`: `progress_fraction(50,200)==0.25`, `(300,200)==1.0`, `(-1,200)==0.0`, duración 0 o NaN → 0.0; `seek_target(0.5,200)==100.0`, clamp 0..1, duración NaN/0 → 0.0.
  - `lyrics_lines_pick_active_and_following_or_plain_fallback`: synced `[0:01 A, 0:05 B, 0:10 C, 0:15 D]`; pos 6, max 2 → `[B active, C inactive]`; pos 0 (antes de la primera) → `[A false, B false]`; `max_lines` 0/9 se limita a 1/3; sin synced pero plain `"linea1\n\nlinea2\nlinea3"` → primeras 3 no vacías inactivas; vacío → vec vacío.
  - `control_buttons_split_rect_evenly_with_spacing`: rect `(0,0,120,40)`, spacing 6 → tres rects de `(120-12)/3=36` de ancho, x `0,42,84`, misma y/h.
  - `window_drag_uses_global_anchor_delta`: anchor window `[100,200]`, anchor cursor `[500,500]`, cursor `[530,480]` → `[130,180]`.
  - `window_recovery_keeps_visible_and_recenters_offscreen`: monitor `[0,0,1920,1080]` y `[-1280,0,1280,1024]`; rect dentro se conserva; rect en `[3000,3000]` → top-center del primario `x=(1920-w)/2, y=24`; monitor con coordenadas negativas cuenta como visible; `default_window_position` centra arriba con margen 24.
  - `canvas_size_clamps_to_spec_limits`: `[1,1]→[140,56]`, `[9999,9999]→[1600,1200]`, valores normales se conservan.
- [ ] **Step 2: Ejecutar** `cargo test --locked island::` y ver fallas en los tests nuevos de tiempo/letras/ventana.
- [ ] **Step 3: Implementar** las funciones en `src/island.rs` con las reglas exactas de los tests (redondeo de segundos hacia abajo; `active_line` reutilizado; rectángulo de monitor `[x,y,w,h]`; intersección estricta `ax < bx+bw && ax+aw > bx ...`).
- [ ] **Step 4: Ejecutar** `cargo test --locked island::` — verde.
- [ ] **Step 5: Commit** `git add src/island.rs && git commit -m "feat: helpers de tiempo, letras y posicion de la isla"`.

---

### Task 4: i18n, estado de UI y sección básica de Ajustes

**Files:**
- Create: `src/ui/island.rs`, `src/ui/island_settings.rs`
- Modify: `src/i18n.rs`, `src/ui/mod.rs`, `src/ui/settings.rs`, `src/app.rs`
- Test: tests en `src/i18n.rs`, `src/ui/settings.rs`, `src/ui/island_settings.rs`, `src/app.rs`

**Interfaces:**
- Consumes: `IslandPrefs`, `IslandTemplate`, `PresetError`, `IslandElementKind`.
- Produces:
  - `src/ui/island.rs`: `#[derive(Default)] pub struct IslandUiState { pub editing: bool, pub selected: Option<IslandElementKind>, pub viewport_open: bool, pub last_inner_size: Option<[f32;2]>, pub last_mouse_passthrough: Option<bool>, pub prefs_dirty_since: Option<Instant>, pub preset_name: String, pub preset_error: Option<PresetError> }` (campos extra se agregan en Tasks 8/11).
  - `App` campo `pub(crate) island_ui: IslandUiState` inicializado en `App::new` y `App::new_for_tests`; métodos `set_island_enabled(&mut self, bool)`, `set_island_click_through(&mut self, bool)`, `set_island_editing(&mut self, bool)`, `apply_island_template(&mut self, IslandTemplate)`, `mark_island_prefs_dirty(&mut self)`, `flush_island_prefs_if_due(&mut self, now: Instant)`, `persist_island_prefs_now(&mut self)`.
  - `src/ui/island_settings.rs`: `pub fn show_section(ui: &mut egui::Ui, app: &mut App, s: &'static Strings)`.
  - `src/ui/settings.rs`: `pub(crate) fn section(...)` y llamada a `island_settings::show_section` después de `appearance_section`.
  - Strings nuevos: `settings_island`, `island_enabled`, `island_enabled_note`, `island_edit`, `island_edit_stop`, `island_edit_needs_enabled`, `island_click_through`, `island_click_through_note`, `island_templates`, `island_template_horizontal/vertical/square`, `island_presets`, `island_preset_name`, `island_preset_save/load/delete`, `island_preset_empty`, `island_preset_limit`, `island_canvas`, `island_width`, `island_height`, `island_background`, `island_bg_color`, `island_radius`, `island_border_color`, `island_border_width`, `island_elements`, `island_element_cover/title/artist/album/time/progress/lyrics/controls/quality`, `island_show_element`, y placeholders/tooltips `island_idle`, `island_placeholder_quality`, `island_prev`, `island_play`, `island_pause`, `island_next`. Ambos ES/EN con textos del spec (p. ej. ES: "Isla dinámica", "Mostrar isla", "Editar isla", "Terminar edición", "Permitir clics a través (solo visualizar)", "Activá Mostrar isla para editar."; EN: "Dynamic Island", "Show island", "Edit island", "Finish editing", "Click-through (display only)", "Turn on Show island to edit.").
- [ ] **Step 1: Tests que fallan**:
  - En `src/ui/settings.rs` actualizar `settings_view_renders_all_sections_signed_in_and_signed_out` para incluir `"Dynamic Island"` y `"Isla dinámica"` en las listas esperadas.
  - En `src/ui/island_settings.rs`: `island_section_renders_controls_and_click_through_note` (render headless Settings/Island section; con `click_through=false` no aparece la nota; al activar el checkbox `set_island_click_through(true)` y la nota ES/EN aparece); `edit_button_disabled_until_island_enabled_and_disabling_stops_editing` (isla off → botón Editar deshabilitado y nota; `set_island_enabled(true)` → habilitado; `set_island_editing(true)`; `set_island_enabled(false)` deja `editing=false`, `selected=None`); `template_and_preset_controls_update_prefs` (clic en Vertical aplica plantilla; guardar preset con `preset_name="Noche"` agrega 1 y limpia el campo; borrar lo quita).
  - En `src/app.rs`: `island_prefs_are_debounced_then_persisted` (`mark_island_prefs_dirty`; `flush_island_prefs_if_due(now+100ms)` no escribe; con `now+500ms` llama `persist_prefs` y limpia `prefs_dirty_since`).
- [ ] **Step 2: Ejecutar** tests nombrados y ver fallas de campos/strings faltantes.
- [ ] **Step 3: Implementar**:
  - Strings ES/EN completos en `src/i18n.rs`.
  - `src/ui/mod.rs`: `pub mod island; pub mod island_settings;`.
  - `src/ui/island.rs`: sólo `IslandUiState` por ahora + `Default`.
  - `src/app.rs`: campo/constructores; métodos con `sanitize()` + `mark_island_prefs_dirty()`; `flush_island_prefs_if_due` persiste cuando `elapsed >= 400ms` y pide repaint si falta; `persist_island_prefs_now` persiste si dirty y limpia; llamar `flush_island_prefs_if_due(Instant::now())` al final de `App::ui` y `persist_island_prefs_now()` en `graceful_shutdown` antes de cerrar; `set_island_enabled(false)` termina edición y limpia selección.
  - `src/ui/island_settings.rs`: sección con `settings::section(ui, s.settings_island, |ui| ...)`: checkbox Mostrar isla, nota; checkbox click-through con nota condicional; botón Editar isla (`add_enabled`/deshabilitado si !enabled, texto según editing) + nota si deshabilitado; fila de 3 botones de plantillas; fila de preset (TextEdit `preset_name`, Guardar, lista de presets con Cargar/Eliminar; mensajes `preset_error`); DragValues de canvas ancho/alto y controles de fondo (color RGBA, radio, borde color/grosor) usando helper `color_edit_rgba(ui, label, &mut [u8;4]) -> bool` con `egui::color_picker::color_edit_button_srgba`; cada cambio llama `mark_island_prefs_dirty()`; deshabilitar controles de edición si isla off salvo enable/click-through? (mantener link simple: canvas/background/plantillas visibles siempre, edit button gateado).
  - `src/ui/settings.rs`: hacer `section` `pub(crate)`, llamar sección nueva.
- [ ] **Step 4: Ejecutar** `cargo test --locked ui::island_settings`, `cargo test --locked ui::settings` y `cargo test --locked app::tests::island_prefs`, y luego `cargo test --locked` — verde.
- [ ] **Step 5: Commit** `git add src/i18n.rs src/ui/mod.rs src/ui/island.rs src/ui/island_settings.rs src/ui/settings.rs src/app.rs && git commit -m "feat: ajustes basicos de la isla dinamica"`.

---

### Task 5: Render estático de la isla (fondo, portada, textos, tiempo, calidad, estados vacíos)

**Files:**
- Modify: `src/ui/island.rs`
- Test: tests en `src/ui/island.rs`

**Interfaces:**
- Consumes: `IslandPrefs`/elementos, `App` (`playback.track`, `queue.current()`, `current_position()`, `queue.is_playing()`, `queue.is_empty()`), `widgets::show_cover`, `theme`.
- Produces: `pub(crate) fn show_ui(ui: &mut egui::Ui, app: &mut App)` (dibuja la isla completa; en esta tarea sólo fondo + elementos estáticos, los demás se agregan en Task 6); helpers `color32(rgba: [u8;4]) -> Color32`, `egui_rect(rect: IslandRect) -> egui::Rect`, `with_element_rect<R>(ui: &mut Ui, rect: IslandRect, add: impl FnOnce(&mut Ui) -> R) -> R` (scope con `max_rect` y clip).

- [ ] **Step 1: Tests que fallan** en `src/ui/island.rs` (harness similar a `ui/search.rs`: `test_app`, `seed_track(app, title, artist, album, duration, quality)` usando `QueueTrack`, `render_island(app, size) -> (Vec<String>, FullOutput)` que ejecuta `show_ui` en un `CentralPanel` transparente con `screen_rect` = canvas):
  - `island_renders_background_and_static_fields_from_current_track`: app con `island.enabled=true`, plantilla Vertical (letra visible pero aún vacía), track “Canción Ñandú” artista “Milo J” álbum “La Vida Era Más Corta” duración 180, posición 65.2; render con canvas `[280,400]`; contiene textos `"Canción Ñandú"`, `"Milo J"`, `"1:05 / 3:00"`; hay un `Shape::Rect` de fondo con ancho `280` y alto `400`.
  - `island_renders_idle_placeholders_without_track`: sin track/queue vacía, render no paniquea; el título muestra `strings(app.lang).island_idle` ("Nothing playing"/"Sin reproducción") y el tiempo `"0:00 / 0:00"` si tiempo visible; controles no crash.
  - `island_hides_invisible_elements_and_renders_ghosts_only_in_edit_mode`: `album.visible=false` no muestra álbum en modo normal; con `editing=true` el fantasma/placeholder localizado del álbum aparece aunque no haya track.
  - `island_long_texts_stay_within_rect_and_do_not_panic`: título de 200 caracteres y artista con emojis/acentos; render no paniquea y outputs de texto/galley no exceden el canvas (verificar bounding boxes de shapes de texto dentro del rect del elemento + 2px).
  - `island_quality_badge_renders_when_visible_and_present`: `quality.visible=true`, track con badge `MAX` → texto `"MAX"`.
- [ ] **Step 2: Ejecutar** `cargo test --locked ui::island::tests::island_` y confirmar fallas.
- [ ] **Step 3: Implementar** en `src/ui/island.rs`:
  - `show_ui`: fijar tamaño mínimo al canvas; pintar fondo redondeado con `Color32::from_rgba_unmultiplied` (sin marco del SO); orden fondo→cover→progress(reservado Task 6)→title→artist→album→time→quality→lyrics/controls (Tasks 6); en esta tarea dejar stubs privados `show_progress`/`show_controls`/`show_lyrics` que no dibujan (o implementarlos vacíos).
  - `with_element_rect`: `ui.scope_builder(UiBuilder::new().max_rect(egui_rect), |ui| { ui.set_clip_rect(intersection); add(ui) })`; todas las coordenadas absolutas al canvas.
  - Textos: obtener track clonado (`playback.track.clone().or_else(|| queue.current().cloned())`); `title/artist/album` usan `TextElement`; en edición sin track mostrar `s.island_element_title/artist/album`; en normal sin track, `title` muestra `s.island_idle` y artist/album vacíos; `Label::new(RichText::new(...).font(theme::regular|semibold(font_size)).color(...))` con `.truncate()` si `wrap=false` o `.wrap()` si true; alinear horizontalmente según `TextAlign` (`Layout::top_down(Align::Min/Center/Max)`) y clipping.
  - Cover: `side = rect.w.min(rect.h)` centrado; `with_element_rect` + `widgets::show_cover(ui, app, track.cover.as_deref(), CoverSize::Large, side, corner_radius)`; sin track `cover=None`.
  - Time: `format_time_value(app.current_position(), app.playback.duration o track.duration, format)`; sin track `format_time_value(0.0, 0.0, format)`.
  - Badge: pill con `bg_color`/`corner_radius` y texto centrado; sin track en edición muestra `s.island_placeholder_quality`.
  - Repintado: si `queue.is_playing()` y (time/progress/lyrics visibles) `ui.ctx().request_repaint_after(Duration::from_millis(250))`.
- [ ] **Step 4: Ejecutar** `cargo test --locked ui::island` — verde.
- [ ] **Step 5: Commit** `git add src/ui/island.rs src/island.rs && git commit -m "feat: render base de la isla con portada, textos y tiempo"`.

---

### Task 6: Progreso interactivo, controles básicos y letra

**Files:**
- Modify: `src/ui/island.rs`
- Test: tests en `src/ui/island.rs`

**Interfaces:**
- Consumes: `control_button_rects`, `progress_fraction`, `seek_target`, `format_*`, `lyric_display_lines`, `App::{current_position, seek_to, toggle_play_pause, next_manual, previous_manual, queue}`, `LyricsState`.
- Produces: `show_ui` completo con `show_progress`, `show_controls`, `show_lyrics`; helpers privados `interactive(prefs, editing) -> bool` (false si `editing || prefs.click_through`).

- [ ] **Step 1: Tests que fallan**:
  - `island_progress_click_seeks_only_when_interactive`: app con track duración 200, posición 0; render canvas, simular pointer press+release en el centro del rect de progreso (helper `click_at(ui, pos)` con dos frames press/release); esperar que `app.playback.position_base`/`app.current_position()` ≈ 100 (±1) o comando PlayerCmd::Seek; con `click_through=true` y con `editing=true` no cambia la posición.
  - `island_progress_click_ignores_zero_or_unknown_duration`: duration 0 o NaN → click no llama seek ni paniquea.
  - `island_controls_trigger_previous_toggle_and_next`: tres centros de `control_button_rects`; click en play/pausa llama toggle (verificar `PlayerCmd` o estado/callback existente en tests de app); next/previous llaman los métodos correspondientes (usar spy/harness de `App` existente o verificar `queue.current()` con cola de 3 tracks); con cola vacía no cambia estado ni paniquea; con `click_through=true`/`editing=true` no dispara acciones.
  - `island_lyrics_render_active_and_following_lines`: `app.lyrics = LyricsState::Loaded { track_id, lyrics: ParsedLyrics { synced: [...], plain: None } }`; posición 6s, `lyrics.max_lines=2`; los textos de líneas activa y siguiente aparecen; activa con color `active_color` (inspeccionar `Shape::Text` galley color) y siguiente con `inactive_color`; sin letra en modo normal no aparece placeholder; en edición aparece placeholder de letra.
  - `island_lyrics_plain_fallback_and_no_lyrics_request_when_visible`: sólo `plain` muestra primeras líneas; `LyricsState::Empty` + track + lyrics visible dispara como máximo un request de letras (verificar en `cmd_rx` que aparece `ApiRequest::Lyrics` una vez, sin duplicar en el siguiente frame); con lyrics ocultas no dispara request extra.
- [ ] **Step 2: Ejecutar** los tests nuevos y ver fallas.
- [ ] **Step 3: Implementar** en `src/ui/island.rs`:
  - `show_progress`: pintar track y fill redondeados; `ui.interact(rect, ui.id().with("island_progress"), Sense::click_and_drag())` sólo si `interactive`; en clicked/dragged calcular fracción local `clamp((px-rect.left)/rect.width,0..1)` y `app.seek_to(seek_target(...))` si `duration > 0` y finito.
  - `show_controls`: `control_button_rects`; pintar botones (fondo redondeado `button_bg`, iconos vectoriales o glifos consistentes: anterior `⏮`/triángulo+barra, play `▶`/pausa `⏸`, siguiente `⏭`; usar painter/labels con `theme::regular/semibold(icon_size)`), tooltips localizados, estados hover/pressed; interactuar con `ui.interact` y en `clicked()` llamar `previous_manual`/`toggle_play_pause`/`next_manual`; deshabilitar (colores atenuados, sin acción) si `queue.is_empty()` y no hay playback.track.
  - `show_lyrics`: si `LyricsState::Empty` y hay track y lyrics visibles llamar `app.request_lyrics_for_current()` antes de pedir préstamos; usar `lyric_display_lines`; pintar líneas apiladas dentro del rect (activa semibold + active_color, siguientes regular + inactive_color; wrap + clip; alinear según `LyricsElement.align`); en edición sin líneas pintar `s.island_element_lyrics` como ghost.
- [ ] **Step 4: Ejecutar** `cargo test --locked ui::island` — verde; luego `cargo test --locked`.
- [ ] **Step 5: Commit** `git add src/ui/island.rs && git commit -m "feat: controles, progreso y letra de la isla"`.

---

### Task 7: Viewport inmediato y ciclo de vida en la app

**Files:**
- Modify: `src/ui/island.rs`, `src/app.rs`, `src/main.rs` (si falta `mod island_native` no en esta tarea)
- Test: tests en `src/ui/island.rs` y smoke manual con build debug

**Interfaces:**
- Consumes: `show_ui`, `IslandUiState`, `App::config.prefs.island`, `App::island_ui`.
- Produces:
  - `pub(crate) fn island_viewport_id() -> egui::ViewportId` (hash estable `"rustidal_island"`).
  - `pub(crate) fn viewport_builder(prefs: &IslandPrefs, editing: bool, position: Option<egui::Pos2>) -> egui::ViewportBuilder`.
  - `pub(crate) fn sync_viewport_commands(prefs: &IslandPrefs, editing: bool, state: &mut IslandUiState) -> Vec<egui::ViewportCommand>`.
  - `pub(crate) fn show_window(ctx: &egui::Context, app: &mut App)`.
  - `App::ui`: tras `ui::show(ui, self)` clonar `ctx` y llamar `crate::ui::island::show_window(&ctx, self)`; implementar `fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] { [0.0, 0.0, 0.0, 0.0] }` para que el viewport transparente tenga alpha 0 (verificar que la ventana principal se ve igual en preview).
- [ ] **Step 1: Tests que fallan**:
  - `viewport_builder_is_borderless_transparent_topmost_and_hidden_from_taskbar`: `ViewportBuilder` resultante tiene `decorations=false`, `transparent=true`, `taskbar=false`, `window_level=Some(WindowLevel::AlwaysOnTop)`, `resizable=false`, `has_shadow=false` (o assertear vía campos públicos de `ViewportBuilder`), `inner_size=canvas`, `mouse_passthrough=true` cuando `click_through=true && !editing` y `false` cuando `editing=true`.
  - `sync_viewport_commands_emit_size_and_passthrough_on_changes_and_never_duplicate`: primer enable → `[InnerSize(canvas), MousePassthrough(...)]` (en el orden definido); segundo frame sin cambios → vacío; cambiar canvas → sólo `InnerSize`; toggle click_through → sólo `MousePassthrough`; activar editing con click_through=true → `MousePassthrough(false)`; salir → `MousePassthrough(true)`; deshabilitar con viewport abierto → `[Close]` una sola vez y `viewport_open=false`.
  - `editing_is_ignored_when_island_disabled`: `sync_viewport_commands` con `enabled=false, editing=true` no devuelve comandos de apertura y `editing` efectivo es false.
- [ ] **Step 2: Ejecutar** los tests y ver fallas.
- [ ] **Step 3: Implementar**:
  - `IslandUiState` ya tiene `viewport_open`, `last_inner_size`, `last_mouse_passthrough`; `sync_viewport_commands` actualiza esos campos y devuelve comandos; `Close` sólo si `viewport_open` era true; al deshabilitar resetea last_*.
  - `show_window`: si `!enabled`: enviar comandos de cierre pendientes y `return`; si enabled: calcular `position` inicial (en Windows dejar `None` para que el shim de Task 11 coloque; en otras plataformas convertir `prefs.position` físico a lógico usando `ctx.pixels_per_point()` o default top-center con `monitor_size`); llamar `ctx.show_viewport_immediate(island_viewport_id(), builder, |ui, _| { egui::CentralPanel::default().frame(egui::Frame::NONE.fill(Color32::TRANSPARENT)).show_inside(ui, |ui| show_ui(ui, app)); })`; enviar los comandos de `sync_viewport_commands` con `ctx.send_viewport_cmd_to(id, cmd)`; actualizar `viewport_open=true`. Cualquier error de creación lo maneja egui (log); no paniquear.
  - `App::ui` integración y `clear_color`; agregar `#[cfg(target_os = "windows")]` nada aún (Task 11).
- [ ] **Step 4: Verificar** con `cargo test --locked` (923+ tests verdes). **Smoke manual:** compilar debug, habilitar isla en Ajustes con una pista sonando, confirmar que aparece una ventana sin bordes/transparente con la plantilla Horizontal; minimizar la principal y ver que sigue; deshabilitar y confirmar que se cierra. Guardar captura local.
- [ ] **Step 5: Commit** `git add src/ui/island.rs src/app.rs && git commit -m "feat: ventana flotante de la isla con viewport inmediato"`.

---

### Task 8: Edición libre en vivo (mover/redimensionar elementos, ghosts, selección)

**Files:**
- Modify: `src/ui/island.rs`
- Test: tests en `src/ui/island.rs`

**Interfaces:**
- Consumes: `IslandRect::{moved, resized}`, `ResizeCorner`, `corner_handles`, `hit_test`, `IslandElementKind::min_size`, `IslandUiState::{editing, selected}`, `App::mark_island_prefs_dirty`.
- Produces: campos extra en `IslandUiState`: `drag: Option<ElementDrag>`, con `struct ElementDrag { kind: IslandElementKind, corner: Option<ResizeCorner>, start_rect: IslandRect, start_pointer: [f32;2] }` (privado o `pub(crate)` para tests); overlay de edición dentro de `show_ui` (`show_edit_overlay`).

- [ ] **Step 1: Tests que fallan** (headless, pointer events en frames sucesivos; helper `press/move/release`):
  - `edit_mode_draws_outlines_and_ghost_for_hidden_elements`: `island_ui.editing=true`, `album.visible=false`, sin track; render contiene `strings.island_element_album` como ghost/placeholder y shapes de contorno; en modo normal no.
  - `edit_drag_moves_selected_element_and_clamps_to_canvas`: plantilla Square, `title.rect=(10,10,120,30)`; click dentro del título lo selecciona; press+move `+40,+25`+release → rect se movió `(40,25)` (redondeo a punto flotante tolerancia 0.5); arrastrar `(-500,-500)` → `(0,0,...)`; `island_ui.selected == Some(Title)`; `prefs_dirty_since.is_some()`.
  - `edit_handle_resizes_element_with_min_size_and_canvas_clamp`: seleccionar cover; arrastrar handle BottomRight `+50,+30` → w/h crecen; arrastrar `-1000,-1000` → w/h quedan en `CoverElement` min `(24,24)` y dentro del canvas; arrastrar TopLeft modifica x/y/w/h manteniendo borde inferior derecho.
  - `edit_mode_blocks_playback_controls_progress_and_canvas_drag`: en edición, click en controles/progreso no llama acciones ni seek; arrastrar fondo en edición no mueve la ventana (sólo deselecciona si no hay drag de elemento); salir de edición restaura interacción.
  - `edit_drag_of_hidden_element_via_ghost_works_if_no_visible_hit`: con `album.visible=false` y rect libre, click en su ghost lo selecciona y permite arrastrarlo; si hay un elemento visible encima, gana el visible.
- [ ] **Step 2: Ejecutar** los tests y ver fallas.
- [ ] **Step 3: Implementar** en `src/ui/island.rs`:
  - En `show_ui`, si `editing`: dibujar borde punteado del canvas (línea simple/segmentada con painter) y contornos sutiles; para elementos ocultos dibujar ghost (rect punteado + nombre localizado del elemento centrado/arriba) usando `IslandElements::hit_test(..., true)` para selección.
  - Selección: en frame de press sin drag: si hay handle del elemento seleccionado bajo el puntero → iniciar resize (`corner=Some(...)`); si no, `hit_test(prefs, pointer, true)` → seleccionar/iniciar move; si no hay hit → `selected=None`. Con drag activo, en cada frame calcular delta desde `start_pointer` y aplicar `start_rect.moved/resized(...)` con `min_size(kind)` y canvas; actualizar `elements.rect_mut(kind)`; marcar dirty; al soltar limpiar drag (mantener selección).
  - En `show_ui` normal: interacción actual de controles/progreso; en edición deshabilitar acciones y no iniciar drags de ventana (los de ventana se agregan en Task 11).
  - Handles: dibujar 4 cuadraditos en `corner_handles(selected_rect, 8.0)` con relleno accent/borde; cursor de resize opcional.
- [ ] **Step 4: Ejecutar** `cargo test --locked ui::island` y `cargo test --locked` — verde.
- [ ] **Step 5: Commit** `git add src/ui/island.rs && git commit -m "feat: edicion libre de elementos de la isla"`.

---

### Task 9: Inspector completo de elementos y estilos en Ajustes

**Files:**
- Modify: `src/ui/island_settings.rs`, `src/i18n.rs`
- Test: tests en `src/ui/island_settings.rs`

**Interfaces:**
- Consumes: `IslandUiState.selected`, todos los elementos/estilos de `island.rs`, `settings::section`, `App::mark_island_prefs_dirty`.
- Produces: UI de lista de elementos + inspector; helpers `color_edit_rgba(ui, label, rgba) -> bool`, `element_rect_fields(ui, prefs, kind) -> bool`; nuevos strings ES/EN: `island_position`, `island_x`, `island_y`, `island_text_color`, `island_color`, `island_font_size`, `island_weight`, `island_weight_regular`, `island_weight_semibold`, `island_align`, `island_align_left/center/right`, `island_wrap`, `island_format`, `island_time_elapsed/remaining/total`, `island_active_color`, `island_inactive_color`, `island_max_lines`, `island_icon_size`, `island_icon_color`, `island_accent_color`, `island_button_bg`, `island_button_radius`, `island_spacing`, `island_track_color`, `island_fill_color`, `island_seek_click`, `island_badge_text_color`, `island_badge_bg`, `island_preset_empty_list`.

- [ ] **Step 1: Tests que fallan**:
  - `element_list_lists_all_nine_elements_with_visibility_toggles`: render sección con isla enabled; aparecen los 9 nombres localizados; togglear visibilidad de Album cambia `prefs.island.elements.album.visible` y marca dirty.
  - `selecting_each_element_shows_its_specific_inspector`: para cada `IslandElementKind`, fijar `selected` y renderizar; verificar que aparecen los labels específicos (Cover: radio; Title/Artist/Album: tamaño fuente, peso, alineación, wrap; Time: formato; Progress: colores pista/relleno, radio, seek; Lyrics: colores activo/inactivo, líneas; Controls: tamaño ícono, colores, radio botón, spacing; Quality: colores y radio) y no paniquea en ES/EN.
  - `inspector_numeric_fields_update_rect_and_sanitize`: cambiar X/Y/W/H vía estado del DragValue o helper directo (si UI event es complejo, llamar helper de actualización y assert clamped); rect queda dentro del canvas y dirty marcado; cambiar formato de tiempo a Remaining actualiza prefs.
  - `preset_empty_list_note_and_preset_load_switches_all_fields`: sin presets aparece `island_preset_empty_list`; guardar preset con plantilla Vertical, cambiar a Horizontal, cargar preset restaura elementos/canvas/fondo; seleccionar otro elemento mantiene coherencia.
- [ ] **Step 2: Ejecutar** tests y ver fallas.
- [ ] **Step 3: Implementar** en `src/ui/island_settings.rs`:
  - Lista de elementos (orden `IslandElementKind::ALL`) con checkbox "Mostrar" y botón/click de fila para `app.island_ui.selected = Some(kind)` (resaltar seleccionado); si no hay seleccionado, mostrar nota localizada o seleccionar Title por defecto (decisión: `selected` arranca en `None` y el panel muestra "Elegí un elemento" — agregar string `island_select_element` ES “Elegí un elemento para editar” / EN “Select an element to edit”).
  - Inspector con `settings::section` interno/hijo o sub-bloque: campos X/Y/W/H (DragValue con clamp; al cambiar `rect` clamp con `moved` o asignación sanitizada); estilos por tipo según spec; colores con `color_edit_button_srgba` y alfa (mostrar swatch + `Alpha::OnlyBlend`), cada cambio `mark_island_prefs_dirty()`.
  - Combos/radios para `TextWeight`, `TextAlign`, `TimeFormat`; checkbox wrap; checkbox seek; `max_lines` DragValue 1..=3; `icon_size` 8..=48; radios 0..=200; spacing 0..=40.
  - Todos los labels desde `Strings`; el panel no persiste por frame (sólo `mark_island_prefs_dirty`).
- [ ] **Step 4: Ejecutar** `cargo test --locked ui::island_settings` y `cargo test --locked` — verde.
- [ ] **Step 5: Commit** `git add src/i18n.rs src/ui/island_settings.rs && git commit -m "feat: inspector completo de elementos de la isla"`.

---

### Task 10: Shim nativo Windows (`island_native.rs`)

**Files:**
- Create: `src/island_native.rs`
- Modify: `src/main.rs`, `Cargo.toml`, `Cargo.lock`
- Test: tests en `src/island_native.rs` (Windows-only los que usan Win32)

**Interfaces:**
- Consumes: `island::{ISLAND_VIEWPORT_TITLE, recover_window_position, default_window_position}`; crate `windows 0.62` con features agregadas `Win32_Graphics_Gdi`, `Win32_System_Threading`.
- Produces (fachada cross-platform, stubs no-op en no-Windows):
  - `pub(crate) fn window_exists(hwnd: isize) -> bool`
  - `pub(crate) fn find_island_window() -> Option<isize>` (EnumWindows, mismo `GetCurrentProcessId`, título exacto `ISLAND_VIEWPORT_TITLE`)
  - `pub(crate) fn apply_island_styles(hwnd: isize)` (`WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW` preservando estilo actual + `SetWindowPos` con `SWP_FRAMECHANGED|SWP_NOACTIVATE|SWP_NOMOVE|SWP_NOSIZE|SWP_NOZORDER|SWP_NOOWNERZORDER`)
  - `pub(crate) fn assert_topmost(hwnd: isize)` (`SetWindowPos(HWND_TOPMOST, SWP_NOACTIVATE|SWP_NOMOVE|SWP_NOSIZE|SWP_NOOWNERZORDER)`)
  - `pub(crate) fn window_rect(hwnd: isize) -> Option<[i32;4]>` (`GetWindowRect` → `[x,y,w,h]`)
  - `pub(crate) fn window_position(hwnd: isize) -> Option<[i32;2]>`
  - `pub(crate) fn set_window_position(hwnd: isize, pos: [i32;2])` (`SetWindowPos(HWND_TOPMOST, pos.x, pos.y, 0, 0, SWP_NOACTIVATE|SWP_NOSIZE|SWP_NOOWNERZORDER)`)
  - `pub(crate) fn cursor_position() -> Option<[i32;2]>` (`GetCursorPos`)
  - `pub(crate) fn begin_mouse_capture(hwnd: isize)` / `pub(crate) fn end_mouse_capture()` (`SetCapture`/`ReleaseCapture`)
  - `pub(crate) fn work_areas() -> Vec<[i32;4]>` (EnumDisplayMonitors + `GetMonitorInfoW().rcWork`)
  - `pub(crate) fn primary_work_area() -> Option<[i32;4]>` (MonitorFromPoint(0,0) o MonitorFromWindow(GetDesktopWindow) + rcWork)
  - `pub(crate) fn with_island_ex_style(current: u32) -> u32` (helper puro para test)
- [ ] **Step 1: Tests que fallan**:
  - `with_island_ex_style_adds_noactivate_and_toolwindow_preserving_bits`: `with_island_ex_style(0)` tiene `WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW`; con bits existentes `0x1` conserva `0x1`; idempotente.
  - Windows-only `windows_shim_styles_and_moves_hidden_window`: crear ventana top-level oculta con clase `"STATIC"` y título `ISLAND_VIEWPORT_TITLE`; `find_island_window()` la encuentra; `apply_island_styles`; leer `GetWindowLongPtrW(GWL_EXSTYLE)` y verificar bits NOACTIVATE/TOOLWINDOW; `set_window_position(hwnd, [123,456])`; `window_position` devuelve `[123,456]` (tolerancia 0); `window_rect` tiene tamaño >0; `assert_topmost` no falla; destruir ventana. (Enumerar sólo el proceso actual evita interferir con la app real.)
- [ ] **Step 2: Ejecutar** tests; fallan por módulo faltante.
- [ ] **Step 3: Implementar** `src/island_native.rs` con `#[cfg(target_os="windows")] mod imp { ... }` y `#[cfg(not(target_os="windows"))] mod imp { stubs }`, `pub(crate) use imp::*;`; agregar `mod island_native;` en `main.rs`; en `Cargo.toml` ampliar features de `windows` y ejecutar `cargo check` para actualizar `Cargo.lock` (sin `--locked`; confirmar que sólo cambian features, no paquetes).
- [ ] **Step 4: Ejecutar** `cargo test --locked island_native` y `cargo test --locked` — verde. Chequear que el binario siga compilando en no-Windows (los stubs cumplen las mismas firmas).
- [ ] **Step 5: Commit** `git add src/island_native.rs src/main.rs Cargo.toml Cargo.lock && git commit -m "feat: shim nativo Win32 para la isla flotante"`.

---

### Task 11: Integración nativa: topmost, posición, arrastre de ventana y redimensionado de lienzo

**Files:**
- Modify: `src/ui/island.rs`
- Test: tests en `src/ui/island.rs` y `src/island.rs` (si falta helper puro); verificación manual Windows

**Interfaces:**
- Consumes: `island_native::*`, `island::{dragged_window_position, recover_window_position, default_window_position, window_exists?}` (usa fachada), `IslandUiState`.
- Produces: campos extra en `IslandUiState`: `native_hwnd: Option<isize>`, `topmost_assert_at: Option<Instant>`, `window_drag: Option<WindowDragState>`, `canvas_resize: Option<CanvasResizeState>`; helpers privados/`pub(crate)`:
  - `struct WindowDragState { hwnd: isize, anchor_window: [i32;2], anchor_cursor: [i32;2] }`
  - `struct CanvasResizeState { start_canvas: [f32;2], anchor_cursor: Option<[i32;2]>, start_pointer: Option<[f32;2]> }`
  - `fn initial_native_position(prefs: &IslandPrefs, outer_size: [i32;2], monitors: &[[i32;4]], primary: [i32;4]) -> [i32;2]` (pura, testable): si `position` Some → `recover_window_position`, si None → `default_window_position`.
  - `fn edited_click_through(prefs: &IslandPrefs, editing: bool) -> bool` ya existente vía `sync_viewport_commands`.

- [ ] **Step 1: Tests que fallan**:
  - `initial_native_position_uses_saved_recovered_or_default`: `position=None` → top-center primario con margen 24; `position=Some` visible → mismo; `position` fuera de monitores → reubicado; tamaño outer `[400,100]`.
  - `window_drag_state_updates_position_from_global_cursor` (puro): con estado `WindowDragState` y secuencia de `anchor_window/anchor_cursor/cursor` los cálculos dan posiciones esperadas usando `dragged_window_position` (test de integración de estado/helper sin Win32).
  - `canvas_resize_from_pointer_delta_clamps_spec_and_marks_dirty` (headless no-Windows path): en edición, arrastrar handle de esquina del lienzo actualiza `prefs.island.canvas` con `clamp_canvas_size` y marca dirty; en Windows el path usa cursor global (test manual; la función pura `clamp_canvas_size` ya está testeada en Task 3).
  - Tests existentes de `sync_viewport_commands`: click-through se mantiene y `close` limpia `native_hwnd`.
- [ ] **Step 2: Ejecutar** tests; fallan.
- [ ] **Step 3: Implementar** en `src/ui/island.rs`:
  - **Después** de crear/llamar al viewport en `show_window`: en Windows:
    - resolver `hwnd`: si `native_hwnd` None o `!window_exists(hwnd)` → `find_island_window()`; al encontrar por primera vez: `apply_island_styles(hwnd)`, `assert_topmost(hwnd)`, leer `window_rect(hwnd)` (outer size), calcular `initial_native_position(...)` con `work_areas()`/`primary_work_area()`; si la posición actual difiere, `set_window_position(hwnd, target)`; setear `prefs.island.position = Some(actual)` y `mark_island_prefs_dirty()`; guardar `hwnd` y `topmost_assert_at=Some(now)`.
    - reafirmar topmost cada ≤1s: si `topmost_assert_at` ausente o elapsed ≥ 1s → `assert_topmost(hwnd)` y `ctx.request_repaint_after(Duration::from_secs(1))`; guardar `Instant::now()`.
    - no hacer nada de esto en no-Windows (fallback: `show_window` usa builder con posición lógica convertida).
  - **Arrastre de ventana completa**: en `show_ui`, al presionar en zona no interactiva (normal) o fondo (edición, tras limpiar selección) iniciar `window_drag`:
    - Windows: si hwnd disponible, `anchor_window = window_position(hwnd)`, `anchor_cursor = cursor_position()`, `begin_mouse_capture(hwnd)`; cada frame mientras `window_drag` Some: leer `cursor_position()`, calcular nueva pos con `dragged_window_position`, `set_window_position`, actualizar `prefs.island.position=Some(new_pos)`, `mark_island_prefs_dirty()`; al soltar (`!pointer.primary_down()`) `end_mouse_capture()`, limpiar drag y forzar `persist_island_prefs_now()`? (o dejar debounce; dejar `mark` y el flush de 400ms lo guarda; además llamar `persist_island_prefs_now` al soltar para no perder posición si cierran la app de inmediato).
    - No-Windows: al presionar emitir `ui.ctx().send_viewport_cmd(ViewportCommand::StartDrag)` y no mantener drag manual.
    - Importante: en modo normal no iniciar drag de ventana si el press cayó en controles/progreso (esos consumen la interacción primero).
  - **Redimensionar lienzo en edición**: dibujar handle (cuadrado accent de 10px) en la esquina inferior derecha del canvas cuando `editing`; al presionarlo iniciar `canvas_resize`:
    - Windows: `begin_mouse_capture(hwnd)`, `anchor_cursor=cursor_position()`, `start_canvas=prefs.canvas`; cada frame leer cursor global, delta físico → lógico dividiendo por `ctx.pixels_per_point()`, `new_canvas = clamp_canvas_size(start + delta)`, actualizar `prefs.canvas = new_canvas`, `sanitize()` (o clamp elements), `ctx.send_viewport_cmd_to(island_viewport_id(), ViewportCommand::InnerSize(vec2(new_canvas[0], new_canvas[1])))`, marcar dirty; al soltar `end_mouse_capture()` y persistir.
    - No-Windows: usar delta de puntero egui.
  - Al cerrar/deshabilitar isla: limpiar `native_hwnd`, drags, captura; al salir de edición garantizar `MousePassthrough` enviado por sync de Task 7.
- [ ] **Step 4: Ejecutar** `cargo test --locked` — verde. **Smoke manual Windows:** build debug con isla y una pista; comprobar:
  1. aparece sobre el escritorio, sin foco hurtado (la ventana activa previa sigue activa al hacer clic en controles);
  2. se arrastra desde el fondo y conserva posición al reiniciar;
  3. handle de esquina en edición redimensiona el lienzo;
  4. topmost sigue activo tras cambiar de app;
  5. minimizar principal mantiene la isla; deshabilitar la cierra;
  6. click-through deja pasar clics.
- [ ] **Step 5: Commit** `git add src/ui/island.rs && git commit -m "feat: topmost, arrastre y posicion nativa de la isla"`.

---

### Task 12: Previews, documentación, versión 0.5.0 y verificación final

**Files:**
- Modify: `README.md`, `README.es.md`, `Cargo.toml`, `Cargo.lock`, `THIRD_PARTY_NOTICES.md`, `THIRD_PARTY_LICENSES.txt`
- Test: suite completa + preview visual + check de licencias

**Interfaces:**
- Consumes: todo lo anterior.
- Produces: release `0.5.0` lista para PR/CI.

- [ ] **Step 1: Tests/verificación de documentación y versión**:
  - `README.md` y `README.es.md`: agregar viñeta en Features (ES/EN) describiendo isla dinámica (siempre encima, edición libre, plantillas/presets, controles, letra, click-through, borderless; aclarar fullscreen exclusivo/UAC no garantizado y que minimizar mantiene la isla/cerrar cierra la app). Mantener mismas secciones y cantidad de líneas entre ambos si el test/CI lo exige (actualmente 294/294).
  - Bump `Cargo.toml`/`Cargo.lock` package `tidal-desktop` a `0.5.0`; actualizar `README` ejemplos de versión (`0.5.0`), encabezados de `THIRD_PARTY_NOTICES.md` y `THIRD_PARTY_LICENSES.txt`.
  - `python scripts/generate_third_party_licenses.py --check` debe decir up to date (sin paquetes nuevos; features de windows no agregan crates).
- [ ] **Step 2: Capturas/preview local**: con arnés temporal (revertido antes de commitear) capturar isla Horizontal con track+portada, plantilla Vertical con letra, Square; verificar transparencia, alineación, legibilidad y que la ventana principal no cambió visualmente con `clear_color` transparente. Guardar en `.superpowers/designs/ui-redesign/phase-d/` (ignorado).
- [ ] **Step 3: Verificación final**:
  - `cargo fmt --all -- --check`
  - `cargo test --locked` (todos verdes; anotar cantidad)
  - `cargo clippy --all-targets --locked` sin warnings nuevos en archivos tocados
  - `python scripts/generate_third_party_licenses.py --check`
  - `git status` sólo con archivos esperados; sin `dist/target/vendor/.cargo/.superpowers`.
- [ ] **Step 4: Commit** `git add README.md README.es.md Cargo.toml Cargo.lock THIRD_PARTY_NOTICES.md THIRD_PARTY_LICENSES.txt && git commit -m "chore: preparar version 0.5.0 con isla dinamica"`.
- [ ] **Step 5: Handoff**: rama, PR, CI 3 SO y checklist manual (Task 11 + juego borderless + monitores/DPI) antes de mergear/publicar release.

---

## Self-review checklist (para el implementador/reseña final)

- Cobertura del spec: §4.1→Tasks 7/11, §4.2→Task 1, §4.3→Task 1, §4.4→Tasks 5/6, §4.5→Tasks 4/8/9, §4.6→Tasks 10/11, §4.7→Tasks 6/11, §4.8→Tasks 4/9/12, §5→tests por task + smoke manual.
- No hay pasos “TBD”/“manejar casos”: todos los límites y nombres están fijados arriba.
- Los tests de Review Focus 1–5 quedan en Tasks 10/3/5-6/3-6/4-8.
