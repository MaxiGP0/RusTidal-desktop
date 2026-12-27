# Isla dinámica de RusTidal — Diseño

- Fecha: 2026-12-27
- Estado: aprobado (2026-12-27)
- Proyecto: `tidal-desktop`

## 1. Intención y por qué

Agregar a RusTidal una **isla flotante** (overlay) que muestre y controle la reproducción por encima de otras aplicaciones. El usuario la quiere usar tanto en el **escritorio** como mientras juega en **pantalla completa en ventana** (*borderless windowed*): necesita ver portada, título, artista, tiempo, letra y controles sin cambiar de ventana, y poder ubicarla en cualquier lugar de la pantalla.

La personalización elegida es **libre/total (freeform)**: no alcanza con tres plantillas y checkboxes de visibilidad; el usuario quiere poder mover y redimensionar cada elemento por separado, elegir colores, tipografía, bordes, radios, opacidad y guardar presets. También pidió los **controles básicos** (anterior, play/pausa, siguiente).

## 2. Objetivos, no-objetivos y anti-objetivos

### Objetivos (v1)

- Isla como **viewport adicional de eframe/egui** dentro de la misma app y proceso, sin IPC ni duplicar estado.
- Ventana **sin bordes, transparente, always-on-top**, fuera de la barra de tareas/Alt+Tab y que **no robe foco** al hacer clic en sus controles.
- Funcionar sobre el escritorio y sobre juegos en **pantalla completa en ventana**; opción de **click-through** (solo visualizar) para juegos.
- Arrastrar la isla entera a cualquier posición; recordar posición y tamaño entre reinicios; recuperación si quedó fuera de pantalla.
- Edición libre de un lienzo con elementos absolutos:
  - portada, título, artista, álbum (opcional), tiempo, barra de progreso, letra, controles (anterior / play-pausa / siguiente) y badge de calidad (opcional);
  - por elemento: visibilidad, posición, tamaño y estilo (colores RGBA, tamaño de fuente, peso, alineación, wrap, radios, grosores, formato de tiempo, líneas de letra, etc.);
  - por isla: tamaño de lienzo, fondo (color con transparencia), borde y radio.
- **Plantillas integradas** Horizontal, Vertical y Cuadrado; **presets propios**: guardar el diseño actual con un nombre, cargarlo y eliminarlo.
- **Edición en vivo**: mover/redimensionar elementos directamente sobre la isla, más panel de propiedades y valores numéricos exactos en Ajustes.
- Letra sincronizada (línea activa + siguientes) usando el estado de letras existente; fallback a letra plana.
- Controles básicos funcionales y barra de progreso con búsqueda por clic/arrastre.
- UI bilingüe ES/EN vía `Strings`, sin textos hardcodeados.
- Bajo consumo: sin decodes pesados por frame ni repintado continuo innecesario cuando está pausada/detenida.

### No-objetivos (v1)

- Garantizar overlay sobre **fullscreen exclusivo**, UAC/escritorio seguro, pantalla de bloqueo o juegos que bloquean overlays; no se usan hooks, inyección ni bypass de anti-cheat.
- Editar metadatos de TIDAL: la isla solo presenta la reproducción actual.
- Widgets arbitrarios, visualizadores de audio/espectro, reloj o clima; la isla está acotada a elementos musicales.
- Bandeja del sistema / seguir vivo tras cerrar la ventana principal. Minimizar la ventana principal mantiene la isla; cerrarla termina la app.
- Atajos globales de teclado, múltiples islas simultáneas o familias tipográficas externas (se usa la Inter embebida; sí se configura tamaño, peso, color y alineación).
- Paridad nativa Windows de `WS_EX_NOACTIVATE`/reafirmación de topmost en Linux/macOS (allí la isla funciona con las capacidades del viewport de egui y se documenta como best-effort).

### Anti-objetivos

- No robar foco ni teclado al juego/app en primer plano.
- No bloquear el hilo de UI con disco/red; no leer portadas de disco por frame más allá del mecanismo cacheado existente.
- No introducir dependencias nuevas ni acceso a red adicional (portadas/letras siguen el flujo actual).
- No romper atajos de teclado, SMTC, cola ni ninguna vista existente.

## 3. Restricciones y hechos verificados

- `eframe`/`egui` 0.38 con renderer `wgpu` (feature default). Soporta viewports adicionales:
  - `Context::show_viewport_immediate` se renderiza inline en el frame del viewport padre y admite préstamos `&mut App`; eframe wgpu lo implementa (`render_immediate_viewport`).
  - wgpu/eframe ejecuta el UI del padre si algún viewport hijo visible lo necesita (`is_viewport_or_descendant_visible`), por lo que la isla puede seguir dibujándose con la ventana principal minimizada.
  - `ViewportBuilder` 0.38 ofrece `with_decorations(false)`, `with_transparent(true)`, `with_taskbar(false)`, `with_always_on_top()`, `with_active(false)`, `with_inner_size`, `with_position`, `with_mouse_passthrough`, `with_has_shadow`; `ViewportCommand` ofrece `InnerSize`, `OuterPosition`, `MousePassthrough(bool)`, `WindowLevel`, `Close`, etc.
  - `ViewportCommand::MousePassthrough` lo implementa winit en Windows con `set_cursor_hittest` (`WS_EX_TRANSPARENT | WS_EX_LAYERED`).
- `App` ya centraliza: `queue.current()`, `playback` (`status`, `duration`, `current_position()`), `lyrics: LyricsState` + `lyrics::active_line`, portadas vía `widgets::show_cover`/`CoverCache`, y acciones `toggle_play_pause()`, `next_manual()`, `previous_manual()`, `seek_to()`. No hace falta ningún request nuevo de API.
- `QueueTrack` contiene `title`, `artists`, `artist`, `album`, `cover`, `duration`, `quality_badge`.
- En Windows ya existe la dependencia directa `windows = 0.62` (features `Win32_Foundation`, `Win32_System_LibraryLoader`, `Win32_UI_WindowsAndMessaging`); se pueden agregar features de la misma versión sin crates nuevos.
- Enfoque A (elegido): viewport egui + capa nativa Win32. Enfoque B (descartado): overlay Win32 con render propio en proceso/hilo separado e IPC; da más control pero duplica render de texto, imágenes, controles y editor, con mucho más código y riesgo para el tamaño de esta app. A cubre el caso borderless porque el juego es una ventana top-level normal.
- Config actual: `Prefs` con `#[serde(default)]` en `Config`/`Prefs`; los campos nuevos deben tener default compatible con configs viejas.
- Tests actuales: 923 pasan; CI en Windows/Linux/macOS; formato `${CARGO_BUILD_JOBS}=1`; UI bilingüe obligatoria.

## 4. Diseño

### 4.1 Arquitectura y flujo

```
App (estado único: cola, playback, letras, covers, prefs)
 ├─ viewport principal (eframe root: shell + Ajustes → Isla)
 └─ viewport inmediato "RusTidal Island" (sin bordes, transparente, topmost, no-activate)
      └─ ui::island::show(ui, app) → elementos + overlay de edición
```

- Nuevo módulo de modelo/layout `src/island.rs` (datos serializables, plantillas, clamping, geometría de edición, formato de tiempo/progreso, presets; sin egui salvo tipos puros si hace falta).
- Nuevo módulo de UI `src/ui/island.rs` (render de la isla + edición en vivo) y `src/ui/island_native.rs` o subdirectorio `island` para el shim Win32 (`#[cfg(target_os = "windows")]`).
- `App::ui`: después de `ui::show(ui, self)`, si `prefs.island.enabled`, llamar a `ctx.show_viewport_immediate(ISLAND_VIEWPORT_ID, island_builder(...), |ui, _| crate::ui::island::show(ui, self))`. La isla se dibuja en un `CentralPanel` transparente sin márgenes, con el tamaño exacto del lienzo.
- El viewport se identifica con `ViewportId` estable (`ViewportId::from_hash_of("rustidal_island")`) y título de ventana único `"RusTidal Island"` (necesario para encontrarlo desde Win32).
- Runtime de edición/selección/arrastre en `App` (p. ej. `IslandUiState`), no persistido salvo preferencias indicadas.

### 4.2 Modelo de datos (`Prefs.island: IslandPrefs`)

Todos los campos con `#[serde(default)]` y saneamiento al cargar. Colores como `[u8; 4]` RGBA sRGB (la UI usa `Color32::from_rgba_unmultiplied`). Coordenadas de elementos en puntos lógicos relativos al lienzo (origen arriba-izquierda); la posición de la ventana entera usa píxeles físicos (ver más abajo). Límites saneados: lienzo `140..=1600` × `56..=1200`; rects de elementos dentro del lienzo con mínimos por tipo; fuentes `8..=72`; radios `0..=200`; grosores `0..=8`.

```rust
pub struct IslandPrefs {
    pub enabled: bool,                 // default false
    pub click_through: bool,           // default false (solo visualizar)
    /// Esquina superior izquierda exterior de la ventana en píxeles físicos
    /// del escritorio virtual (Windows). None = posición por defecto.
    pub position: Option<[i32; 2]>,
    pub canvas: [f32; 2],              // default [440.0, 88.0]
    pub background: IslandBackground,  // color RGBA, corner_radius, border_color, border_width
    pub elements: IslandElements,      // uno por tipo, cada uno con visible + rect + estilo
    pub presets: Vec<IslandPreset>,    // presets propios (máx. 20), cada uno { name, canvas, background, elements }
}

pub struct IslandElements {
    pub cover: CoverElement,       // visible, rect, corner_radius
    pub title: TextElement,        // visible, rect, font_size, weight (Regular|Semibold), color, align, wrap
    pub artist: TextElement,
    pub album: TextElement,        // default hidden
    pub time: TimeElement,         // visible, rect, font_size, color, align, format (Elapsed|Remaining|ElapsedTotal)
    pub progress: ProgressElement, // visible, rect, track_color, fill_color, radius, seek_on_click
    pub lyrics: LyricsElement,     // visible, rect, font_size, active_color, inactive_color, align, max_lines (1..=3), weight_active
    pub controls: ControlsElement, // visible, rect, icon_size, icon_color, accent_color, button_bg, button_radius, spacing
    pub quality: BadgeElement,     // visible, rect, font_size, text_color, bg_color, radius; default hidden
}
```

**Espacios de coordenadas:** todo lo que vive *dentro* del lienzo (tamaño `canvas`, `rect` de cada elemento, fuentes, radios, márgenes) usa **puntos lógicos** relativos al viewport, de modo que el diseño escala igual con el DPI. La **posición de la ventana entera** se persiste en **píxeles físicos** del escritorio virtual (Windows), porque Windows no tiene un único espacio lógico entre monitores con escalas distintas. El shim Win32 es el dueño de esa posición: lee/escribe con `GetWindowRect`/`SetWindowPos`, mueve con `GetCursorPos` y valida/reubica contra los monitores físicos (`MonitorFromRect`/`GetMonitorInfo` o `EnumDisplayMonitors`). `canvas` sigue siendo lógico: al cambiar de monitor, el tamaño se reescala según el DPI del monitor actual (comportamiento estándar de winit/egui). En Linux/macOS se usa el mejor equivalente disponible (posición lógica convertida a píxeles físicos con el factor de escala de la ventana), best-effort.

- `IslandPreset` guarda `name`, `canvas`, `background`, `elements` (snapshot completo). Guardar con nombre vacío o duplicado se rechaza o reemplaza con confirmación simple; eliminar pide confirmación en el panel. Las 3 plantillas integradas no se guardan en `presets`.
- Saneamiento: `sanitize()` al cargar y tras cada cambio; `clamp_elements_to_canvas()` al reducir lienzo. Tests puros cubren ida/vuelta serde, defaults, límites y que ninguna plantilla deje elementos fuera del lienzo.
- Defaults: isla deshabilitada; plantilla Horizontal como layout inicial; al habilitarla por primera vez se aplica Horizontal y posición por defecto (centrada arriba en el monitor primario, margen 24 pt).

### 4.3 Plantillas integradas

Las plantillas fijan `canvas`, `background` y `elements` (posiciones/tamaños/estilos). El usuario puede modificar todo después; son puntos de partida, no modos rígidos. Las coordenadas exactas se definen como constantes en `island.rs` con tests de que cada rect visible cae dentro del lienzo.

- **Horizontal** (`440×88`): portada 64×64 a la izquierda (12,12, radio 14); título (90,12,210×26, 16 semibold) y artista (90,38,210×22, 12.5 regular, color secundario); progreso (90,68,210×5); tiempo (306,62,120×18, 11.5, alineado a la derecha, formato ElapsedTotal); controles (312,22,116×44, tres botones); letra, álbum y calidad ocultos. Fondo oscuro translúcido, radio 28, borde sutil 1 px.
- **Vertical** (`280×400`): portada 140×140 centrada arriba (70,20, radio 18); título centrado (20,176,240×28, 17 semibold); artista centrado (20,206,240×22, 12.5); progreso (24,242,232×5); tiempo centrado (24,252,232×18); controles centrados (70,282,140×44); letra (20,338,240×48, 2 líneas, centrada) visible.
- **Cuadrado** (`320×320`): portada 120×120 (16,16, radio 18); título (152,22,152×26, 16.5 semibold, una línea); artista (152,50,152×22, 12.5); progreso (152,88,152×5); tiempo (152,98,152×18, alineado a la derecha); controles (152,132,152×44); letra (16,190,288×112, 3 líneas) visible; álbum y calidad ocultos.
- Estilo visual por defecto consistente con la app: fondo `Color32` oscuro translúcido (p. ej. `#0F141E` con alpha ~235), acento cian de `theme::ACCENT` para progreso/línea activa/play, textos `theme::TEXT`/`TEXT_SECONDARY`. Todos los colores son editables.

### 4.4 Render de elementos e interacciones

Orden de pintado fijo (de atrás hacia adelante): fondo → portada → progreso → textos (título/artista/álbum/tiempo/calidad) → letra → controles → overlay de edición. Si hay solapamientos, el hit-test de edición sigue el orden inverso; el panel permite seleccionar cualquier elemento aunque esté tapado.

- **Portada**: `widgets::show_cover(ui, app, cover, CoverSize::Large, lado, radio)` con `lado = min(rect.w, rect.h)`, centrada en el rect (mantiene aspecto cuadrado; el rect define el área). Sin track: placeholder existente; en edición, placeholder visible.
- **Título / artista / álbum**: datos de `app.playback.track.or(app.queue.current())`. Texto con `wrap` configurable (si no, truncado con elipsis) dentro del rect; si no hay track, en modo normal texto localizado de inactivo (p. ej. "Sin reproducción") o vacío según elemento; en edición se muestra el placeholder localizado para poder dimensionar.
- **Tiempo**: `app.current_position()` y `duration`; formatos: `Elapsed` (`m:ss`), `Remaining` (`-m:ss`), `ElapsedTotal` (`m:ss / m:ss`); horas como `h:mm:ss`. Sin duración: `0:00`.
- **Progreso**: barra redondeada dentro del rect con fracción `clamp(pos/duration, 0..1)`; si `seek_on_click` y no está en edición ni click-through, clic/arrastre dentro del rect llama `app.seek_to(frac * duration)`. No captura el arrastre de la isla en modo normal cuando el elemento está visible.
- **Letra**: usa `app.lyrics` y `lyrics::active_line(&synced, app.current_position())`; `max_lines` líneas: activa en `active_color` + semibold, siguientes en `inactive_color`; si `synced` está vacío pero hay `plain`, muestra las primeras `max_lines` líneas estáticas; si está cargando/no encontrada/vacía, no dibuja nada en modo normal (ghost en edición). Si `lyrics` está `Empty` y hay track, asegura `app.request_lyrics_for_current()` (el flujo normal ya suele pedirlo; no duplica requests). Sin scroll animado en v1.
- **Controles**: tres botones dibujados en el rect (anterior, play/pausa, siguiente), repartidos uniformemente; iconos vectoriales/glifos consistentes con el dock existente; estado play/pausa según `PlaybackStatus::Playing`; tooltips localizados; clic llama `previous_manual()`, `toggle_play_pause()`, `next_manual()` respectivamente. Deshabilitados visualmente si la cola está vacía. Estilo configurable (`icon_size`, colores, fondo/radio de botón, spacing).
- **Badge de calidad**: `quality_badge` del track en píldora con colores/radio/fuente configurables; en edición sin track muestra `FLAC` como muestra.
- **Sin track / detenido**: la isla permanece visible si está habilitada, con portada placeholder, controles deshabilitados y textos localizados de inactivo; permite editar el layout sin reproducir.

### 4.5 Edición libre y panel de Ajustes

- Nueva sección **"Isla dinámica"** en Ajustes (después de Apariencia): switch "Mostrar isla", switch "Permitir clics a través" (solo visualizar), botón "Editar isla" (toggle), botones de plantillas "Horizontal / Vertical / Cuadrado", gestor de presets (selector + campo nombre + Guardar / Cargar / Eliminar), tamaño de lienzo (ancho/alto), fondo (color RGBA, radio, borde color/grosor) y lista de elementos con checkbox de visibilidad + inspector del elemento seleccionado (x, y, ancho, alto, colores, fuente, peso, alineación, wrap, formato de tiempo, líneas de letra, radio, etc.). Todos los textos en `Strings` (ES/EN).
- **Editar isla** sólo está habilitado si "Mostrar isla" está activo. Si se desactiva "Mostrar isla" mientras se está editando, la edición termina y el viewport se cierra. Si se intenta activar edición con la isla apagada, el botón está deshabilitado con una nota localizada ("Activá Mostrar isla para editar").
- **Salida del modo click-through:** en v1 no hay bandeja del sistema ni atajo global, así que la forma documentada de salir es restaurar la ventana principal desde la barra de tareas/Alt+Tab y desactivar el switch en Ajustes. El panel muestra una nota de advertencia localizada al activar click-through explicando esto.
- **Editar isla** activa edición en vivo en el viewport de la isla:
  - borde punteado del lienzo y un tirador de esquina para redimensionar la isla entera (además de los campos numéricos);
  - cada elemento visible dibuja un contorno sutil; al hacer clic se selecciona y se sincroniza con el panel; se dibujan 4 tiradores de esquina;
  - arrastrar dentro del elemento lo mueve; arrastrar un tirador lo redimensiona; se aplica clamp al lienzo y mínimos por tipo en vivo;
  - elementos ocultos se muestran como *ghost* punteado con su nombre localizado para poder ubicarlos antes de activarlos (no interactúan con controles reales);
  - arrastrar el fondo mueve la isla entera;
  - al salir de edición se quitan contornos/ghost y se vuelve al modo normal (o click-through si estaba activado).
- En modo normal (sin edición): arrastrar desde cualquier zona no interactiva (fondo, portada, textos, letra) mueve la isla; controles y progreso responden a clic; no hay contornos.
- Click-through: desactiva toda interacción de la isla (los clics llegan a la app/juego de atrás). Mientras edición está activa, click-through se fuerza a `false`; al salir vuelve al valor guardado. El switch de click-through se maneja desde Ajustes (la isla no intercepta clics en ese modo).
- El panel se actualiza en vivo con la isla; los cambios se persisten con el mecanismo de `ConfigWriter`/`persist_prefs` existente (sin escribir por frame: debounce para arrastres/resizes y guardado al soltar o al cambiar un control).

### 4.6 Ventana, topmost y foco (Windows)

- **ViewportBuilder**: sin decoraciones, transparente, sin taskbar, no resizable por borde del SO, no activo al crear, always-on-top, sin sombra del SO, tamaño `canvas`, posición `position` o default. `with_mouse_passthrough(click_through && !editing)`.
- **Shim Win32** (`#[cfg(target_os = "windows")]`), tras crear la ventana y cada vez que haga falta:
  - localizar el HWND del viewport enumerando ventanas top-level del proceso actual (`GetCurrentProcessId` + título `"RusTidal Island"`), cachearlo y revalidar con `IsWindow`;
  - aplicar `WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE` **limpiando `WS_EX_APPWINDOW`** (winit lo agrega al crear la ventana y forzaría taskbar/Alt+Tab), preservando el resto de `GWL_EXSTYLE` con `SetWindowLongPtrW` + `SetWindowPos(..., SWP_FRAMECHANGED | SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOOWNERZORDER)`; además, instalar un hook de ventana en proceso que intercepta `WM_MOUSEACTIVATE` devolviendo `MA_NOACTIVATE` (agregar `WS_EX_NOACTIVATE` después de crear la ventana no alcanza para no activarse al clic) y reenvía el resto de mensajes al wndproc previo;
  - afirmar `HWND_TOPMOST` con `SetWindowPos(HWND_TOPMOST, SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_NOOWNERZORDER)` al crear, al activar/desactivar click-through, y como máximo ~1 vez por segundo mientras la isla está habilitada (para recuperar prioridad si otra ventana topmost se puso encima). No se compite con pantallas seguras/UAC ni fullscreen exclusivo.
  - `WS_EX_NOACTIVATE`: los clics en controles llegan a nuestra ventana sin activarla; el foco/teclado permanece en el juego. Click-through sigue usando `ViewportCommand::MousePassthrough` (winit).
  - No se usan hooks, inyección ni captura global de teclado.
- **Mover la isla**: en lugar de `ViewportCommand::StartDrag` (que depende de activación/área de título), el arrastre de la **ventana completa** lo posee el shim Win32: en mouse-down sobre una zona arrastrable se llama `SetCapture(hwnd)` y se guarda `GetCursorPos()` + `GetWindowRect()`; cada actualización (aunque el puntero salga de la ventana) lee `GetCursorPos()`, calcula el delta en píxeles físicos y mueve con `SetWindowPos(..., SWP_NOACTIVATE | SWP_NOSIZE)`; al soltar se libera la captura (`ReleaseCapture`) y se persiste la posición. No se usan coordenadas relativas de egui para mover la ventana, porque al moverse bajo el cursor dejan de reflejar el desplazamiento real. El arrastre/redimensionado de **elementos dentro del lienzo** sí usa el puntero relativo de egui (la ventana no se mueve). El redimensionado del **lienzo entero** desde el tirador de esquina usa el mismo anclaje nativo global que el arrastre de ventana (captura + cursor global) y luego fija `InnerSize`/guarda `canvas`.
- **Posición y DPI**: la posición guardada está en píxeles físicos (ver §4.2); al arrancar, si el rect exterior no intersecta el área de trabajo de ningún monitor, se reubica centrada arriba en el monitor primario (en píxeles físicos). Se permite mover libremente entre monitores; el tamaño lógico se mantiene y el shim usa `GetDpiForWindow`/`AdjustWindowRectEx` sólo si hace falta para conversiones exactas.
- **Ciclo de vida**: al habilitar se crea el viewport; al deshabilitar se deja de dibujar y se envía `ViewportCommand::Close` (sin afectar la ventana principal). El viewport inmediato sigue renderizando con la ventana principal minimizada (ver §3). Cerrar la ventana principal cierra la app y la isla. Si la creación del viewport falla, se loguea warning y la app sigue sin isla (sin pánico).
- **Linux/macOS**: mismo viewport egui con `always_on_top`, `transparent`, `taskbar(false)`; sin shim Win32; arrastre con `OuterPosition`/`StartDrag` best-effort y posición lógica convertida; el resto de la lógica es común. Se compila y testea en CI; verificación real best-effort.

### 4.7 Repintado y rendimiento

- Mientras hay reproducción activa y la isla está visible, solicitar repintado periódico (~250 ms, suficiente para tiempo/progreso/letra) sólo si hay elementos dependientes del tiempo visibles; pausado/detenido no hace falta repintar por tiempo.
- Mientras la isla está habilitada se permite un repintado de baja frecuencia (~1 s) para la reafirmación de topmost en Windows; no ejecuta trabajo pesado.
- Portadas: reutilizar `show_cover`/`CoverCache` (ya evita decodes por frame); letras: `active_line` O(n) sobre líneas, aceptable; sin requests nuevos por frame.
- El shim Win32 solo actúa en creación/cambios de estilo y en el chequeo periódico; no asigna ventanas nuevas ni crea hilos.

### 4.8 Persistencia, i18n y documentación

- `Prefs.island` en `config.rs` con default y `sanitize`; no se persiste el estado de edición/selección/arrastre.
- Strings nuevos en `src/i18n.rs` para ambos idiomas: sección, controles, plantillas, nombres de elementos, tooltips, placeholders ("Sin reproducción", "Sin letra", etc.), presets, confirmaciones.
- README.md y README.es.md: nueva viñeta de la isla (edición libre, plantillas, presets, click-through, limitaciones fullscreen exclusivo/UAC). Release esperada: **v0.5.0**; sin crates nuevos (solo features de `windows` ya presente), por lo que `THIRD_PARTY_LICENSES.txt` no cambia de paquetes; actualizar versión/notices como en releases anteriores.

## 5. Verificación

### Tests automatizados

- **Modelo (`island.rs`)**: defaults/serde roundtrip de `Prefs.island` (config vieja sin campo carga default), saneamiento de límites, clamping al redimensionar lienzo, geometría de plantillas dentro del lienzo, presets (guardar/cargar/eliminar/límite/nombres), formato de tiempo (minutos/horas/remaining), fracción de progreso, selección de líneas de letra (sincronizada/plana/vacía), matemática pura de drag/resize/hit-test de elementos (incluye clamp y mínimos), matemática pura de arrastre de ventana en píxeles físicos (ancla global + delta) y recuperación de posición fuera de pantalla contra rects de monitores simulados, flags de estilo Win32 (test puro de máscaras).
- **UI headless de la isla**: render de título/artista/tiempo/portada placeholder/controles/letra; estado sin track; clic en anterior/play-pausa/siguiente ejecuta las acciones existentes (usando el harness de tests de `App`); clic en progreso llama seek; modo edición: arrastrar mueve, tirador redimensiona, ghost de ocultos, cambios reflejados en prefs; click-through no intercepta.
- **Ajustes**: sección Isla visible en ES/EN, toggles/plantillas/presets funcionan y persisten; "Editar isla" deshabilitado con isla apagada; apagar "Mostrar isla" en edición la cierra; la nota de recuperación de click-through aparece al activarlo; el test de secciones existente se actualiza.
- **Regresión**: `cargo test --locked`, `cargo fmt --all -- --check`, `cargo clippy --all-targets --locked`; CI 3 SO.

### Verificación manual (Windows + juego borderless)

1. Instalar build debug/release local, habilitar isla, arrastrarla a otro lugar/monitor y reiniciar: posición/tamaño se conservan; si se fuerza una posición fuera de pantalla, vuelve a un lugar visible.
2. Abrir un juego en **pantalla completa en ventana** (o ventana borderless a pantalla completa): la isla queda por encima; con el juego en foco, hacer clic en play/pausa y siguiente cambia la reproducción **sin que el juego pierda foco** (verificar `GetForegroundWindow` antes/después); el arrastre de la isla tampoco activa/roba foco.
3. Activar click-through: los clics atraviesan la isla hacia el juego; desactivarlo desde Ajustes restaura la interacción.
4. Minimizar la ventana principal: la isla sigue visible y funcional; cerrar la principal cierra todo.
5. Editar Horizontal/Vertical/Cuadrado, mover/redimensionar elementos, cambiar colores/fuentes/opacidad/borde/radio, formato de tiempo, letra (activar/desactivar, 1–3 líneas), portada y controles; guardar/cargar/eliminar preset; validar legibilidad y que nada se sale del lienzo.
6. Reproducción con letra sincronizada y solo plana; pausa/detenido; títulos largos; track sin portada.
7. Consumo en reposo con isla visible y pausada (sin repintado continuo noticeable ni uso de CPU anómalo).
8. Compilación/tests en Linux/macOS por CI y, si hay entorno, humo visual de la isla con always-on-top básico.

## 6. Decisiones dejadas al implementador

- Layout exacto de archivos dentro de `src/island*` y `src/ui/island*` y nombres internos de helpers.
- Widgets exactos de egui para los controles del panel (sliders, drag values, color pickers, combos) manteniendo el estilo visual y accesibilidad existentes.
- Coordenadas exactas de las plantillas dentro de los rangos descriptos, siempre que pasen los tests de encaje y se vean equilibradas.
- Estrategia de debounce exacta para persistir arrastre/redimensión (sin escribir por frame).
- Detalles de animación/hover de controles de la isla (sin alterar el comportamiento ni el bajo consumo).
- Textos exactos de placeholders/tooltips en ES/EN, respetando el tono y la terminología de la app.
