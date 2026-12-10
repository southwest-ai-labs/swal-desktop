# Auditoría swal-files (periferia) — plan de producción

- Fecha: 2026-12-10
- Base: `origin/main` = `4648105a199895fdf19ecddc2f798c46ec450486`
- Alcance: solo evidencia. Este documento no cambia código.
- Verificación previa: `git grep swal-files-audit origin/main` → sin coincidencias
  (exit 1); el archivo no existía en `origin/main`.

## 1. Mapa de arquitectura — `crates/swal-files`

Crate único (lib + bin) dentro del workspace `swal-desktop` (9 miembros).
33 módulos en `src/`: **11.737 LOC**; tests en `crates/swal-files/tests/`:
2.160 LOC en 10 archivos; 1 ejemplo (`font_probe.rs`, 27 LOC).

| Módulo | LOC | Rol |
|---|---:|---|
| `archive.rs` | 1077 | Inspección de archives (tar/zip) sin extraer, tags por lote |
| `native_window_app.rs` | 918 | Ventana Wayland nativa xdg-toplevel, wl_shm + ab_glyph |
| `cli.rs` | 808 | Dispatcher CLI headless y controlador de sesión EWW |
| `tui.rs` | 593 | TUI de terminal (SSH/headless) |
| `cloud_sync.rs` | 558 | Abstracción P2P/remoto (virtual FS) |
| `platform.rs` | 549 | Abstracción OS/FS cross-plataforma |
| `app_runtime.rs` | 503 | Selector de modo runtime/ventana (sin uso en `main.rs`) |
| `gui.rs` | 440 | Payload JSON para el overlay EWW |
| `watcher.rs` | 424 | Watcher inotify (`notify`) |
| `clipboard_ops.rs` | 402 | Portapapeles persistente (copy/cut/paste) |
| `agent_protocol.rs` | 397 | Cliente Xavier/Hermes (ver §3: solo heurística local) |
| `properties.rs` | 396 | Metadatos de ítems (`properties-json`) |
| `trash_ops.rs` | 371 | Papelera + borrado permanente con guarda |
| `open_with.rs` | 356 | Desktop entries, «abrir con», terminal aquí |
| `file_ops.rs` | 341 | rename / new-folder / duplicate |
| `storage.rs` | 320 | Discos montados y uso |
| `context_menu.rs` | 257 | Registro y JSON de menú contextual |
| `scanner.rs` | 248 | Escaneo/filtro/agrupación de directorios |
| `text_viewer.rs` | 241 | Visor de texto + extracción al portapapeles |
| `preview.rs` | 236 | QuickLook / preview lateral |
| `config.rs` | 225 | Config JSON (pines, presets de filtro) |
| `native_window.rs` | 216 | Builder A2UI `NativeFilesWindowBuilder` (ver nota ↓) |
| `tabs_extended.rs` | 207 | Metadatos/reordenación de pestañas |
| `dual_pane.rs` | 193 | Estado/controlador dual-pane (librería) |
| `memory_graph.rs` | 187 | Grafo semántico en memoria (sin persistencia remota) |
| `entry.rs` | 180 | `FileEntry` y metadatos |
| `session.rs` | 179 | Persistencia de `SessionState` en JSON |
| `lib.rs` | 152 | Re-exporta módulos; define `FileTab`/`FileManagerSession` |
| `git.rs` | 148 | Estado git por directorio (vía binario `git`) |
| `agent.rs` | 65 | Acciones locales de agente (resúmenes canned) |
| `main.rs` | 53 | Punto de entrada y modos (ver abajo) |
| `omnibar.rs` | 45 | Parser de omnibar (navigate/search/`@agente`/comandos) |

Nota — código muerto en ruta de producción: `NativeFilesWindowBuilder::
build_native_a2ui_tree` (`native_window.rs:21`) solo se invoca desde su
propio test (`native_window.rs:207`); la ventana nativa real
(`native_window_app.rs`) reimplementa el layout a mano con `fill_rect`/
`draw_text` y no consume el árbol A2UI. `app_runtime.rs` tampoco es
invocado desde `main.rs`.

### Modos en `main.rs`

| Invocación | Comportamiento | Evidencia |
|---|---|---|
| `--gui-force` | Ventana Wayland nativa directa (dev/debug) | `main.rs:18-21` |
| `--gui` | **No** abre la nativa: abre overlay EWW `swal_files` + `notify-send` de aviso | `main.rs:23-29,36-53` |
| `<cmd>` / ruta | CLI headless (`run_cli`) | `main.rs:31` → `cli.rs:794` |
| (sin args) | Toggle del overlay EWW vía `handle_command` | `cli.rs:111-115` |

### Dependencias clave (`crates/swal-files/Cargo.toml`)

`serde`/`serde_json`, `tokio` (full), `chrono`, `dirs`, `walkdir`, `notify`,
`libc`, `tar` + `flate2` + `zip` (archives), `crossterm` (TUI),
`swal-a2ui-engine` (path, solo para el builder A2UI muerto),
`wayland-client 0.31.14` + `smithay-client-toolkit 0.19.2` (feature
`calloop`) + `xkeysym` + `ab_glyph` (render nativo wl_shm).
**Sin cliente HTTP** (ni `reqwest` ni `ureq`): relevante para §3.
Dev-dependency: `tempfile`.

## 2. Bug de la ventana nativa «negra»

### 2.1 Lo que afirma el código hoy

`main.rs:23-25`: «The native wl_shm + ab_glyph renderer renders black
(xdg-toplevel configure loop not completing frame commits reliably)».

### 2.2 Evidencia empírica (2026-12-10, compositor de la sesión, DP-2 1920×1080)

Se ejecutó el binario de este árbol con `--gui-force` bajo
`WAYLAND_DEBUG=client` y captura `grim` a los 3 s. Resultados:

1. **El bucle configure/commit SÍ completa.** Log de protocolo (resumen):
   - commit inicial vacío → `xdg_surface.configure(317060)` →
     `ack_configure` **dos veces** para el mismo serial →
     `create_pool(7979520)`, `create_buffer(1920×1039)`,
     `attach` + `damage_buffer(0,0,1920,1039)` + `commit`.
   - `wl_buffer.release` llega; el compositor reprograma a tamaño tileado
     (`xdg_toplevel.configure 1044×1023 → 1040×1019`) →
     `xdg_surface.configure(317061)` → doble ack →
     `attach(wl_buffer@19, 1040×1019)` + commit → releases.
   --frame callback: **ninguno** en todo el log (nadie pide
     `wl_surface.frame`); el cliente solo vuelve a pintar cuando un evento
     de entrada lo despierta.
2. **La captura muestra la ventana mapeada pero ilegible**: rectángulos de
   sidebar/preview/fila seleccionada y la barra de disco se ven; **todo el
   texto está colapsado en la primera celda de cada línea** (en la captura
   se ven fragmentos de 1–2 caracteres apilados al inicio de cada renglón,
   p. ej. junto al borde izquierdo de la lista y en los pines del sidebar).
   Sobre un fondo `BG = 0xFF020617` (slate casi negro,
   `native_window_app.rs:47`) eso se percibe como «ventana negra».

### 2.3 Causa raíz exacta

En `draw_text_trunc` (`native_window_app.rs:620-669`) el cursor horizontal
`cx` avanza por carácter (`:667`) y se usa para el límite de truncado
(`:636-639`), **pero el dibujo usa el origen de la cadena `x`, no `cx`**:

```rust
653: outline.draw(|gx, gy, cov| {
657:     let xx = x as i32 + ox + gx as i32;   // ← debería ser cx, no x
658:     let yy = y as i32 + oy + gy as i32;
```

Cada glifo se dibuja en el mismo x inicial; los caracteres se sobreimprimen
en la primera celda (≈8 px) y el resto de la línea queda en el color de
fondo. Es un bug de una línea; explica el 100 % del síntoma «negro/vacío»
de la captura, incluidos sidebar (x=12, `:352,360,366`), lista
(`:432,480`) y preview (`:497,529,542`).

Factores que agravan la percepción (no son la causa raíz):

- Paleta sobre fondo `0xFF020617` / paneles `0xFF0F172A` (`:47-54`): sin
  texto legible, la ventana es visualmente negra aunque el frame exista.
- Emoji de iconos (📁📄🦀…) ausentes en DejaVu: `gid == 0` se salta y
  avanza (`:641-647`), dejando huecos al inicio de cada línea.

### 2.4 Defectos secundarios del bucle Wayland (verificados contra el ejemplo canónico)

El ejemplo oficial de sctk 0.19 (`examples/simple_window.rs` del crate)
dibuja **dentro** del handler `configure` en el primer configure, retiene
el `Buffer` en `self.buffer: Option<Buffer>`, pide frame callback en cada
draw (`wl_surface().frame(qh, …)`) y repaint desde
`CompositorHandler::frame`. Frente a eso, `native_window_app.rs`:

| # | Defecto | Evidencia |
|---|---|---|
| D1 | `draw_frame()` inicial es código muerto: retorna si `!configured` | `:117-119` vs guarda `:316-318`; el comentario «window maps even before configure» (`:117`) es falso |
| D2 | El handler `configure` no dibuja ni hace commit; solo marca `redraw=true` para después del `blocking_dispatch` | `:852-861`; el commit llega recién al volver al loop principal (`:120-126`) |
| D3 | **Nunca se pide frame callback** y `CompositorHandler::frame` está vacío: sin eventos de entrada no hay repaint (p. ej. tras resize sin input, el primer frame depende de que el compositor emita configure de nuevo) | ausencia de `.frame(qh` en todo el archivo; `:700` |
| D4 | El `Buffer` de sctk no se retiene entre frames: se toma `.0` de la tupla y el wrapper se dropea al salir de `draw_frame`; no hay doble-buffering cuando `canvas()` devuelve `None` por buffer aún en uso | `:560-563`; compárese con simple_window (`get_or_insert_with` + segundo buffer si `canvas` es `None`) |
| D5 | Al reconfigurar no se invalida el pool/buffer anterior (sin `pool=None` ni equivalente a `buffer=None` del ejemplo) | `:852-861`; existió en `0ab92f9` («Reset SHM SlotPool on size changes») y se perdió en refactors posteriores (`7e4400b`, `4b6e921`) |
| D6 | Doble `ack_configure(serial)`: sctk ya acknowledgea antes de llamar al handler (fuente del crate, `shell/xdg/window/inner.rs:75-79`); la app ackea otra vez | `:859`; confirmado en wire log (dos acks por configure) |
| D7 | `draw_frame` hace I/O en el hilo de UI en cada frame: `FileManagerConfig::load()` (`:335`), escaneo de discos (`:357`), `read_dir`/`read_to_string` del preview (`:501,512`) | congela el loop ante FS lento |

Conclusión del §2: la premisa de `main.rs:23-25` está **desactualizada**
para HEAD (`4648105`): configure→ack→attach→commit→release completa
(verificado en wire log). La causa raíz del «negro» es D0 = glifos
sobreimprimidos por usar `x` en vez de `cx` (`:657`), amplificada por la
paleta oscura. D1–D7 son fragilidad real que explica la
inconsistencia percibida en resize/repaint y debe corregirse en el plan
de producción, pero no son necesarios para reproducir el negro.

## 3. Superficie de agente actual

### 3.1 CLI headless (`cli.rs:111-792` + islas)

Dispatcher por string-match con alias `kebab`/`snake`. Comandos propios
de `cli.rs`: `menu-json`, `context-open/close`, `menu-run`, `view-json`
(+`json`), `editor-json`, `properties-json`, `nav`, `select-item`,
`select-toggle`, `select-range`, `select-all`, `select-clear`,
`open-item`, `pin`/`unpin`/`toggle-pin-current`, `open-editor`,
`set-group`, `set-filter`/`clear-filter`/`cycle-filter`/
`save-filter`/`load-filter`/`delete-filter`, `set-sort`,
`set-preview-mode`/`toggle-preview-mode`, `toggle-density`/`set-density`,
`toggle-wrap`/`set-wrap`, `col-width`, `col-reset`,
`toggle-maximize`/`set-maximize`, `tab-new`/`tab-close`/`tab-switch`,
`toggle-hidden`, `toggle-view`, `omnibar`, `reset-session`.
Islas pre-despachadas (`cli.rs:120-137`): `clip-copy/cut/paste/status/clear`
(clipboard_ops), `rename-item`/`new-folder`/`duplicate-item` (file_ops),
`trash-item`/`delete-item`/`trash-status` (trash_ops), `properties-json`
(properties), `view-text`/`copy-line`/`copy-range` (text_viewer),
`apps-json`/`open-with`/`reveal-terminal`/`terminal-here` (open_with).
Sin argumentos o con comando desconocido/ruta: abre el overlay EWW
(`cli.rs:780-782` cae a `open_gui(cmd)` en silencio).

La salida para agentes es texto/JSON por stdout (`view-json`,
`menu-json`, `apps-json`, `properties-json`); el estado compartido es
`SessionState` persistido en JSON por `session.rs` (sin lock: procesos
CLI concurrentes pueden pisarse).

### 3.2 Protocolo de agente (`agent_protocol.rs` + `agent.rs`)

- Tipos serde: `AgentEndpointConfig` (http `:8006`, MCP `:8100`,
  `auth_token`, `fallback_to_local`) `:15-32`, `AgentQueryRequest`
  `:36-41`, `AgentQueryResponse`/`AgentActionItem` `:45-60`.
- `send_query` (`:127-210`): si el puerto TCP responde
  (`check_tcp_port`, timeout 150 ms, `:98-105`), **no envía ningún HTTP**:
  fabrica una respuesta con `confidence: 0.96` y una acción sintética.
  Si no responde y `fallback_to_local`, delega en
  `execute_local_agent_action` (`agent.rs:20-65`), que para
  `summarize`/`index_memory`/`spawn_issue`/`audit_git` devuelve resúmenes
  canned sin tocar la red («Indexed into Xavier…» es un string, no una
  llamada). `auth_token` nunca se usa en transporte. El cliente completo
  solo se ejercita desde tests (`:284-397`); ningún comando CLI lo invoca.
- `discover_local_nodes` (`:75-95`) solo sondea dos puertos TCP y un
  socket Unix fijo (`/tmp/swal_hermes_orb.sock`).

### 3.3 Qué falta frente a un bus tipo DDS

| Capacidad DDS | Estado hoy |
|---|---|
| Descubrimiento de participantes | Solo probe TCP a 2 puertos fijos, sin anuncios ni lease/vida |
| Publicación/suscripción por tópico | Inexistente: request/response síncrono fabricado o heurística local |
| Fiabilidad (historial, reintentos, ack) | Sin cola offline persistente; fallback = respuesta local inventada |
| Seguridad (authZ/authN por tópico) | Campo `auth_token` sin uso; sin TLS ni firma |
| Tipado/versionado en el wire | Structs serde internos, sin schema ni negociación de versión |
| Streaming / eventos push | El watcher inotify existe (`watcher.rs`) pero no se publica a ningún bus |
| Observabilidad | Sin métricas ni trazas; errores como strings |

## 4. Comparación de los tres árboles

| | Periferia: `swal-desktop/crates/swal-files` | Standalone: `otras apps/swal-files` (`iberi22/swal-files`) | `otras apps/swalfilesv2` (`iberi22/swalfilesv2`) |
|---|---|---|---|
| Forma | 1 crate (lib+bin) en workspace desktop | Workspace de 5 crates (core/git/preview/agent/app) | 1 binario GPUI + `logic.rs` |
| Tamaño | 11.737 LOC `src/` + 2.160 tests | 12.941 LOC `src/` (40 archivos) | 1.110 LOC (768 `main.rs` + 85 logic + 257 tests) |
| Binario real | Sí: CLI + EWW + TUI + ventana nativa WIP | **No**: `swal-files-app/src/main.rs` es un `println!` stub; sin deps de ventana (el README anuncia wgpu 120 Hz, no implementado) | Sí: frontend GPUI 0.2.2 (Wayland) |
| Backend | Implementado (scanner, sesión, clipboard, trash, archives, git-status…) | Librerías ricas en git (detector/diff/commit ≈2.350 LOC), preview (image/syntax ≈1.470) y agent-tagger (742) sin shell que las sirva | **Depende del backend de periferia** por path (`swal-files = { path = "../../periferia/swal-desktop/crates/swal-files" }`) y comparte `SessionState`/payload EWW |
| Historia | Repo desktop activo; `origin/main` en PR #154 (2026-10-12) | 41 commits, `origin/main` PR #64 (2026-10-27); copia local 3 detrás | **1 solo commit** («chore: initial import», 2026-10-27) |
| Papel real | Backend + CLI vivos, consumidos por EWW y por el frontend GPUI | Cantera de módulos (git diff, preview, tagger) | Experimento de frontend sobre el backend de periferia |

### Recomendación: único árbol vivo = periferia

`iberi22/swal-desktop` (`crates/swal-files`) debe ser el único árbol vivo:

1. Es el backend que ya consumen los otros dos frentes (EWW/CLI hoy,
   GPUI v2 por path-dependency): invertir la elección obligaría a
   reescribir consumidores.
2. Es el único con binario completo (CLI headless operativo, TUI, EWW)
   y suite de tests en el CI del desktop.
3. El standalone no tiene aplicación ejecutable (stub): su valor son
   librerías; lo correcto es **portar** `swal-files-git` (diff/commit),
   `swal-files-preview` y `swal-files-agent` como módulos de periferia y
   archivar el repo, no mantenerlo como árbol paralelo.
4. `swalfilesv2` no es un árbol competidor: es un frontend de un commit
   sobre periferia. Debe absorberse como crate/frontend del repo desktop
   (sustituyendo su path-dependency frágil `../../periferia/...` por una
   dependencia de workspace) o quedar etiquetado como experimento
   desechable; no puede ser «el árbol» porque sin periferia no compila
   como producto standalone.

## 5. Riesgos para el plan de producción

1. **Estado compartido sin lock ni dueño**: `SessionState` en JSON
   releído/escrito por cada invocación CLI (`session.rs`, sin flock) y
   por la ventana nativa. Dos agentes en paralelo se pisan.
2. **Agente fabricado**: `send_query` online y `index_memory` devuelven
   éxito sin red; cualquier plan que asuma «Xavier integrado» parte de
   una ficción. Hay que construir el cliente HTTP real o un bus (§3.3).
3. **PID/flags en `/tmp` predecibles** (`cli.rs:12,27`,
   `native_window_app.rs:114-115`): colisión entre usuarios/sesiones y
   falsos «ventana abierta» si el proceso muere sin limpiar.
4. **Fuente por escaneo de `/nix/store`** (`native_window_app.rs:136-187`):
   toma los primeros 80 entries, paniquea si no encuentra DejaVu válido;
   en un sistema sin fuentes DejaVu la ventana nativa ni arranca.
5. **Teclado sin xkbcommon**: keycodes X11 a mano (`:733-737,758-800`);
   en layouts no-US las teclas se desplazan silenciosamente.
6. **UI en el hilo de eventos**: `draw_frame` hace I/O completa por frame
   (D7); `load_session`/`save_session` dentro de handlers de teclado.
7. **Doble superficie muerta**: builder A2UI y `app_runtime` no se usan;
   mantenerlos sin marcar confunde a cualquier plan de «GPU renderer».
8. **Sin `shell.nix` en el repo**: la verificación documentada
   («dentro de nix-shell con el `shell.nix` del repo») no es
   reproducible tal cual; solo hay `flake.nix` sin devShell.

## 6. Verificación ejecutada (esta auditoría)

- `git grep swal-files-audit origin/main` → sin coincidencias.
- `nix-shell -p openssl pkg-config --run "cargo check -p swal-files"`
  → **OK**, `Finished dev profile in 43.98s` (wall 50,6 s). No existe
  `shell.nix` en el repo, se usó el `nix-shell` efímero indicado.
- `cargo build -p swal-files` (mismo entorno) → OK en 1m43s.
- `WAYLAND_DEBUG=client target/debug/swal-files --gui-force` (4 s) →
  configure→attach→commit→release completan dos veces; doble
  `ack_configure` por serial; cero peticiones de frame callback.
- Captura `grim` a los 3 s → ventana mapeada, texto colapsado (§2.2).
- Los archivos temporales del probe (`/tmp/swal-files.pid`,
  `/tmp/swal_files_visible.flag`) se retiraron al terminar.

## 7. Secuencia sugerida para producción (sin ejecutar aquí)

1. Fix de una línea `x → cx` (`native_window_app.rs:657`) + test de
   regresión que pinte una cadena y verifique píxeles más allá de la
   primera celda; corregir el comentario de `main.rs:23-25`.
2. Alinear el loop con el ejemplo canónico sctk: dibujar en el primer
   `configure`, retener `Buffer`, pedir frame callback, invalidar
   buffer al reconfigurar, quitar el doble ack (D1–D6).
3. Sacar I/O de `draw_frame` (cachear config/discos/preview) (D7).
4. Decidir bus de agente real (§3.3) y dejar de fabricar respuestas;
   lock o daemon dueño del `SessionState`.
5. Portar módulos valiosos del standalone (git/preview/tagger),
   absorber o descartar el frontend GPUI v2, y corregir la
   reproducibilidad del entorno (`shell.nix`/devShell en el repo).
