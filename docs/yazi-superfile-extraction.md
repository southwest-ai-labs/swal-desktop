# Yazi / Superfile: diagnóstico de openers y extracción a swal-files

- **Fecha:** 2026-12-10 · **Rama:** `audit/yazi-superfile-ember` (base `origin/main` @ `4648105`)
- **Alcance:** solo documentación + configuración propuesta. **No se aplicó ningún
  cambio a `~/.config/yazi/` ni a `~/.config/mimeapps.list`.**
- **Isla:** este archivo + `docs/yazi-config/{yazi.toml,keymap.toml,init.lua}`.
- **Pre-check:** `git grep yazi-superfile-extraction origin/main` → exit 1 (no existe);
  ningún path `*yazi*` en `origin/main`.
- **Máquina:** Yazi 26.9.1 (Nixpkgs 2026-09-1, `x86_64-unknown-linux-gnu`).

> Nota sobre el encargo: el brief describía el fichero actual como si aún tuviera la
> regla `inode/directory → [edit, open]`. La evidencia (§1) muestra que esa regla
> existió en `yazi.toml.bak-20261210` y fue retirada hoy; el diagnóstico distingue
> ambas generaciones porque explican dos síntomas distintos.

---

## 1. Diagnóstico con evidencia: por qué «Yazi no me abre mis archivos»

### 1.1 Config actual (`~/.config/yazi/yazi.toml`, leído el 2026-12-10)

```toml
[opener]
edit = [ { run = '${EDITOR:-nano} "$@"', block = true, for = "unix" } ]
play = [ { run = 'mpv "$@"', orphan = true, for = "unix" } ]
open = [ { run = 'xdg-open "$@"', desc = "Open", for = "unix" } ]
view = [ { run = 'mpv "$@"', orphan = true, for = "unix" } ]

[open]
rules = [
  { mime = "text/*", use = [ "edit", "open" ] },
  { mime = "image/*", use = [ "view", "open" ] },
  { mime = "video/*", use = [ "play", "open" ] },
  { mime = "audio/*", use = [ "play", "open" ] },
  { mime = "application/pdf", use = [ "open" ] },
]
```

`diff yazi.toml.bak-20261210 yazi.toml` (ambos con fecha de hoy) muestra el único
cambio previo a este audit:

```diff
 rules = [
-	{ mime = "inode/directory", use = [ "edit", "open" ] },
 	{ mime = "text/*", use = [ "edit", "open" ] },
-	{ mime = "image/*", use = [ "open" ] },
+	{ mime = "image/*", use = [ "view", "open" ] },
```

Es decir: **generación A** (`.bak`): Enter sobre carpeta → `edit` (nano) / `open`
(xdg-open). **Generación B** (actual): sin regla de carpeta; imagen → mpv. Sin
`keymap.toml` ni `init.lua` en `~/.config/yazi/` (solo `theme.toml` + `yazi.toml`).

### 1.2 Defaults MIME del sistema (comandos ejecutados)

```
$ xdg-mime query default inode/directory    → swal-files.desktop
$ xdg-mime query default image/jpeg         → brave-browser.desktop
$ xdg-mime query default application/pdf    → brave-browser.desktop
$ gio mime inode/directory                  → nemo.desktop        (¡distinto!)
$ gio mime image/jpeg                       → chromium-browser.desktop
$ gio mime application/pdf                  → chromium-browser.desktop
```

Origen de cada valor:

| MIME | `xdg-mime` (freedesktop) | `gio` (GIO) |
|---|---|---|
| `inode/directory` | `swal-files.desktop` — `~/.local/share/applications/mimeinfo.cache:13` | `nemo.desktop` |
| `image/jpeg` | `brave-browser.desktop` — `/run/current-system/sw/share/applications/mimeinfo.cache:132` | `chromium-browser.desktop` |
| `application/pdf` | `brave-browser.desktop` — ídem `:6` | `chromium-browser.desktop` |

- `~/.local/share/applications/swal-files.desktop`: `Exec=swal-files %U` (nombre
  pelado, sin ruta). El binario existe en `~/.local/bin/swal-files` (ELF, 14 MB,
  2026-09-11) y en `crates/.../target/release/swal-files`, pero
  **`command -v swal-files` falla** en un shell no-login: `~/.local/bin` solo entra
  en el `PATH` vía `.zshrc:40`. Todo contexto que no herede ese `PATH` (lanzadores
  GUI, sesiones sin shell interactivo) resuelve `Exec=swal-files` a *not found*.
  El `.desktop` no está roto en sintaxis; está **roto por resolución de PATH**.
- `brave-browser.desktop` (local): `Exec=~/.local/bin/brave %U` — sí
  existe. Es un **navegador**, no un visor.
- **No hay ningún visor dedicado instalado:**
  `evince zathura okular mupdf eog loupe feh geeqie` → todos `MISSING`.
  Los únicos handlers registrados para imagen/PDF son navegadores
  (brave/chromium/chrome) y `swappy` (screenshot).
- Hay **doble pila MIME divergente** (`xdg-mime` ≠ `gio`): a qué se «abre» algo
  depende de qué herramienta pregunte. `xdg-open` sigue la vía freedesktop.

### 1.3 Dependencias externas (`command -v`)

| Comando | Resultado | Efecto |
|---|---|---|
| `ffmpegthumbnailer` | `/etc/profiles/per-user/belal/bin/ffmpegthumbnailer` | preview de video OK |
| `pdftoppm` | **MISSING** | preview PDF (preloader `pdf`) vacío/error |
| `7z` | **MISSING** | preview de `.7z`/`.rar` falla (zip/tar OK vía `unzip`) |
| `unzip`, `bat`, `nano`, `nvim`, `mpv`, `yazi`, `xdg-open` | presentes | — |
| `xdg-mime`, `gio` presentes; `desktop-file-validate` ausente | — | — |
| `swal-files` | **no en PATH** (ver §1.2) | default de carpeta irrealizable |
| `superfile`/`spf` | MISSING | Superfile no está instalado; es solo referencia de diseño |

`EDITOR=nano` en el shell interactivo (`VISUAL` sin definir).

### 1.4 Prueba empírica en PTY (Yazi 26.9.1, config actual, dir `/tmp/opencode/yazitest/`)

Lanzado en pty 120×40 con la config real de `~/.config/yazi/`; hover sobre `subdir1/`:

| Tecla | Comando Yazi | Resultado observado |
|---|---|---|
| `l` | `enter` | ✅ Entra: título pasa a `Yazi: subdir1`, lista «No items» |
| `<Enter>` (`\r`) | `open` | ❌ **No-op silencioso**: sin regla de carpeta no hay match; título sigue `yazitest`, cero redraw, cero error |

### 1.5 Causas raíz (ordenadas por síntoma)

- **R1 — Carpetas (generación A, hasta hoy):** la regla
  `inode/directory → [edit, open]` interceptaba Enter/`open` sobre carpetas y lo
  enviaba a nano (`edit`) o `xdg-open` → `swal-files.desktop` (ver R2) en vez de
  navegar. «Enter no entra, intenta abrir la carpeta con algo» = esta regla.
- **R1b — Carpetas (generación B, actual):** retirada la regla, Enter sobre
  carpeta es **no-op** en 26.9.1 (evidencia §1.4): hay que usar `l`/→. El síntoma
  «no me abre» persiste, pero ya por ausencia de acción, no por opener erróneo.
  Corrección honesta al supuesto del brief: *quitar la regla evita el opener
  equivocado, pero no convierte Enter en `enter` en esta versión.* Convertir
  Enter-en-carpeta en navegación exige un comando condicional (lua/plugin) o
  aceptar `l` como gesto de entrada (§3 lo deja explícito).
- **R2 — Cadena `open = xdg-open` hereda defaults rotos:** todo lo que cae en
  `open` (antes: imágenes y carpetas; hoy: PDF y fallback interactivo) depende
  de `xdg-mime`. Carpeta → `swal-files.desktop` con `Exec` sin resolver (R2 es
  el «swal-files.desktop roto» del brief); imagen/PDF → navegador (R3).
- **R3 — Sin visores dedicados:** imagen y PDF no tienen aplicación visora
  instalada; el sistema solo ofrece navegadores. Abrir una foto/PDF «funciona»
  abriendo una pestaña, o el usuario percibe que no abre nada útil.
- **R4 — `edit = ${EDITOR:-nano}`:** funciona (nano presente, `EDITOR=nano`),
  pero no es el editor esperado en esta máquina (`nvim` presente) y en contextos
  sin `EDITOR` cae a nano igualmente. Sumado a R1, nano era además el destino de
  las carpetas en la generación A.
- **R5 — Dependencias de preview ausentes:** `pdftoppm` (PDF) y `7z` (`.7z/.rar`)
  faltan → previews en blanco para esos tipos. No afecta a *abrir*, pero sí a la
  percepción de «Yazi no funciona con mis archivos» en PDF/DJI comprimidos.
- **R6 — Doble pila MIME:** `xdg-mime` y `gio` discrepan en los tres tipos
  (§1.2). Diagnosticar solo con una pila induce a conclusiones falsas; cualquier
  arreglo de defaults debe fijarse y verificarse en ambas
  (`xdg-mime default …` escribe la pila freedesktop; GIO lee también
  `~/.config/mimeapps.list` cuando existe).

---

## 2. Extracción Yazi + Superfile → módulos de `crates/swal-files/src/`

Estado verificado contra `origin/main` (worktree de esta rama): 11 735 líneas,
módulos en `crates/swal-files/src/lib.rs`. Esfuerzo: **S** ≤1 sesión, **M** 2–5,
**L** >5 / subsistema nuevo. «Vel.» = relevancia para la meta *«tan rápido como
Yazi»* (scan async no bloqueante, lista virtualizada, inotify): Alta/Media/Baja.

### 2.1 De Yazi

| # | Feature Yazi (mecanismo) | Destino en swal-files | Estado hoy en el crate | Esf. | Vel. |
|---|---|---|---|---|---|
| Y1 | **DDS**: `ya emit`/`ya exec`/`ya pub`/`ya sub` JSON (mensajería entre instancias y plugins) | `agent_protocol.rs` (eventos tipados JSON sobre el transporte existente) + `plugin_system.rs` (consumidores) | `agent_protocol.rs` (397 l.) ya conecta Xavier/Hermes por TCP/HTTP con fallback local; **no** hay bus pub/sub tipado ni comandos `emit/exec` locales | M | Alta — desacopla UI de E/S; cada evento deja de bloquear el render |
| Y2 | **Spotter**: metadatos del hovered, async (`spot` + plugin `folder`/`code`…) | `preview.rs::generate_preview_for_path` → spotter async con caché por path | `preview.rs` (236 l.) genera `PreviewState` **síncrono** leyendo FS en la llamada | M | Alta — el hover no debe leer disco en el hilo de UI |
| Y3 | **Previewer**: render async por tipo (`code`/`image`/`video`/`pdf`/`archive`/`folder`) | `preview.rs` + `text_viewer.rs`; thumbs vía `ffmpegthumbnailer`, PDF vía `pdftoppm` opcional | `preview.rs` cubre texto/imagen/git de forma síncrona; sin pipeline de thumbs ni cancelación por hover | L | Alta |
| Y4 | **Preloader**: MIME + thumbs por adelantado fuera de la vista (fetch/preload workers) | `scanner.rs` (nuevo paso tras el scan) + caché en `preview.rs` | Inexistente: `scanner.rs::scan_directory` es un bucle síncrono que además llama `detect_git_status` **por cada entrada** dentro del scan | L | **Muy alta** — es el cuello de botella principal |
| Y5 | **Scheduler async**: workers `file/plugin/fetch/preload/process`, micro/macro-tasks, progreso cancelable (`w` = tasks) | `app_runtime.rs` (dispatcher de modos) sobre canales de `watcher.rs` | Sin scheduler (`grep -i progress\|tasks` en `src/` → vacío); `watcher.rs` ya usa `notify` + `mpsc` como base reutilizable | L | **Muy alta** — núcleo de la meta de velocidad |
| Y6 | **Linemode `size`**: tamaño a la derecha de cada fila | `entry.rs` (`FileEntry.size_bytes`) + render en `tui.rs`/`native_window_app.rs` | `entry.rs:84`: directorios tienen `size_bytes = 0` siempre; `SortBy::Size` existe pero carpeta ⇒ 0/«—» | S (archivos) / M (carpetas, ver S2) | Media |
| Y7 | **Bulk rename**: renombrar selección múltiple en editor (`r` sobre selección) | `file_ops.rs` (nuevo `bulk_rename_item`) + comando en `cli.rs` junto a `rename-item` | `file_ops.rs::rename_item` es unitario con validaciones sólidas (sin `/`, sin `.`/`..`, sin colisión) reutilizables | M | Baja (UX) |
| Y8 | **Trash**: papelera freedesktop + restaurar/vaciar interactivamente | `trash_ops.rs` | ✅ Existe: `trash_items`, `delete_permanently` (token de confirmación), blacklist de rutas de sistema, `get_trash_status` | S (restaurar/vaciar UI) | Baja |
| Y9 | **Mount manager**: montar/desmontar/expulsar desde el FM (`:mount` / plugin `mount.yazi`) | `storage.rs` + `platform.rs` (acciones sobre `DriveInfo`) | ✅ Lectura: `storage.rs::scan_mounted_drives` (`/proc/mounts` + statvfs) y `platform.rs::DiskInfo`; sin acciones de mount/umount/eject | M | Baja |
| Y10 | **Plugins Lua**: runtime Lua con fetchers/spotters/previewers/preloaders registrados | `plugin_system.rs` (runtime nuevo; el registro actual se conserva como capa manifest) | `plugin_system.rs` (452 l.) = registry de manifests + ejecución de comando externo; **sin runtime Lua** (sin mlua/rquickjs) | L | Media — es aislamiento/extensibilidad, no velocidad bruta |

### 2.2 De Superfile

| # | Feature Superfile | Destino en swal-files | Estado hoy | Esf. | Vel. |
|---|---|---|---|---|---|
| S1 | **Chooser-file**: al salir escribe la ruta elegida para que el shell la recoja (equivalente a `--cwd-file` de Yazi) | `cli.rs` (flag `--chooser-file <path>`) + `main.rs` | `grep -i chooser\|cwd` en `cli.rs`/`main.rs` → vacío | S | Baja (integración con shell/otros programas) |
| S2 | **Folder-size-on-focus**: tamaño recursivo de la carpeta con foco, en el panel de metadatos | `preview.rs` (spotter) disparado desde `properties.rs::compute_properties`, con caché + cancelación | `compute_properties` ya recorre recursivo con `walkdir` **síncrono** (tope 50 000 entradas, flag `truncated`) — correcto pero bloquea; falta el disparo async al enfocar | M | **Alta si se hace sync** (carpetas DJI/proyectos): debe ir async con cancelación, nunca en render |
| S3 | **Multi-panel**: dos paneles operables a la vez | `dual_pane.rs` + `tabs_extended.rs` + render ya dual en `native_window_app.rs` | ✅ `DualPaneState{left_path,right_path,active_pane,split_ratio}` y dibujo de 2 paneles con scroll independiente | S (paridad de operaciones entre paneles) | Media |
| S4 | **Process bar**: barra de progreso de copias/movimientos/compresiones (`M` en Superfile) | Nuevo registro de tareas en `app_runtime.rs` alimentado por `file_ops.rs`/`archive.rs`/`cloud_sync.rs` | Sin progreso en ninguna op (`grep progress` → vacío); las ops son funciones síncronas sin callback | M | Media-alta (percepción de velocidad; requiere ops chunked/cancelables, enlaza con Y5) |
| S5 | **Temas TOML**: `theme.toml` declarativo intercambiable en caliente | `config.rs` (loader TOML junto al `theme_id` JSON actual) reutilizando el dir `themes/` del repo | `config.rs::FileManagerConfig{theme_id,…}` en JSON (`load/save`); sin parser TOML de temas | M | Baja |

### 2.3 Meta de velocidad («tan rápido como Yazi») — orden de ataque

Ya existe la mitad barata; falta la async:

1. **Scan no bloqueante (P0, Y4+Y5):** hoy `scanner::scan_directory` hace
   `read_dir` + `FileEntry::from_path` + `detect_git_status` por entrada en un
   bucle síncrono y devuelve `Vec<FileEntry>` completo. Mover a tarea en
   background con resultados incrementales (primeras entradas pintables ya) y
   git-status como fetcher posterior.
2. **Lista virtualizada (P0, quitar clones):** `tui.rs:474` ya renderiza con
   `skip(scroll_offset).take(height)` y `native_window_app.rs:416` itera solo
   `visible_rows` — pero `native_window_app.rs:445` clona `items` enteros por
   frame (`self.items.clone()`). Eliminar el clon y trabajar sobre `&[FileEntry]`
   con ventana (índice de inicio + filas visibles) completa la virtualización.
3. **inotify (P1, ya está la base):** `watcher.rs` usa `notify::RecommendedWatcher`
   con `RecursiveMode` opcional, eventos `Created/Modified/Deleted` tipados y
   canal `mpsc` — reutilizar tal cual con debounce, sin re-scan al cambiar el FS.
4. **Spotter/previewer/preloader async (P1, Y2–Y4)** y **folder-size-on-focus
   async (P1, S2)**: todo cálculo recursivo o de thumbs fuera del hilo de UI,
   con caché por `(path, mtime)` y cancelación al cambiar el hover.
5. **Scheduler + process bar (P2, Y5+S4):** workers acotados y progreso
   cancelable para que copiar/mover/comprimir no congelen la ventana.

---

## 3. Configuración propuesta (`docs/yazi-config/`)

Copiar manualmente cuando se quiera aplicar (esta rama **no** toca `~/.config`):

```sh
cp docs/yazi-config/yazi.toml   ~/.config/yazi/yazi.toml
cp docs/yazi-config/keymap.toml ~/.config/yazi/keymap.toml
cp docs/yazi-config/init.lua    ~/.config/yazi/init.lua
```

| Archivo | Cambio respecto a hoy | Por qué |
|---|---|---|
| `yazi.toml` | `edit` pasa de `${EDITOR:-nano}` a **`nvim` bloqueante** | R4: editor esperado, presente en la máquina |
| `yazi.toml` | Imagen/video/audio → **`mpv` orphan** (`view`/`play`), sin pasar por `xdg-open` | R2+R3: ya no depende de defaults MIME rotos ni de navegadores-visores |
| `yazi.toml` | **Sin regla `open` para `inode/directory`** | R1: Enter/`open` nunca dispara edit/xdg-open sobre carpetas; entrar = `l`/→ (con la salvedad §1.4: en 26.9.1 Enter-en-carpeta queda no-op, no error) |
| `yazi.toml` | PDF → `use = [ "open" ]` (**fallback** xdg-open) | No hay visor PDF instalado (R3); el fallback queda correcto el día que se instale uno y se fije el default (§4) |
| `keymap.toml` | Solo **prepend**: `g p` → `~/Pictures/DJI Pocket 3`, `g v` → `~/Videos/DJI`, `g s` → `~/proyectosSWAL` | Defaults intactos; teclas libres en el preset; las tres rutas existen (8, 6 y 34 entradas verificadas el 2026-12-10) |
| `init.lua` | Mínimo, todo comentado: plugin git documentado con **`ya pkg add yazi-rs/plugins:git`** y su `require("git"):setup({ order = 1500 })` | Sin activar: el plugin no está instalado; activar `require` sin instalar rompería el arranque |

URLs fijadas en la propuesta: mover el explorador por defecto no se toca;
si se quiere carpeta→nemo u otro FM real, arreglar el default en §4 y no
depender del `Exec=swal-files` sin ruta.

## 4. Fixes de sistema NO incluidos en la config (pendientes, requieren acción en NixOS)

Ninguno aplicado por esta rama; quedan como instrucciones:

1. **Instalar dependencias de preview:** `poppler-utils` (aporta `pdftoppm`) y
   `p7zip`/`7zip` (aporta `7z`) en el perfil/NixOS.
2. **Instalar un visor PDF** (p. ej. `zathura` o `evince`) y fijar el default:
   `xdg-mime default <visor>.desktop application/pdf`.
3. **Decidir el FM por defecto de `inode/directory`:** si debe ser swal-files,
   instalarlo en el `PATH` real (paquete NixOS/perfil) o usar `Exec` con ruta
   absoluta en su `.desktop`; si no, `xdg-mime default nemo.desktop inode/directory`
   (o el FM elegido). Verificar con **ambas** pilas (§1.2, R6). Con la config
   propuesta, Yazi en sí ya no depende de este default para abrir archivos.
4. **(Opcional) Plugin git de Yazi:** `ya pkg add yazi-rs/plugins:git`, registrar
   los dos `[[plugin.prepend_fetchers]]` (`url="*"`, `url="*/"`, `run="git"`,
   `group="git"`) en `yazi.toml` y descomentar `init.lua`.

## 5. Verificación y riesgos residuales

- ✅ `python3 -c 'import tomllib…'` parsea `docs/yazi-config/yazi.toml` y
  `keymap.toml` (salida en el PR). La sintaxis sigue el manpage local de Yazi
  26.9.1 (`[manager]`, opener con `"$@"`), que es el autoritativo en esta máquina.
- ⚠️ **Deriva upstream:** las releases recientes de Yazi renombraron
  `[manager]→[mgr]`, `"$@"→%s`, el MIME de carpeta `inode/directory→folder/*` y
  movieron previewers a `[plugin].prepend/append_previewers` (verificado contra
  `raw.githubusercontent.com/sxyazi/yazi/main/yazi-config/preset/*`). Al
  actualizar Yazi en NixOS habrá que migrar la config copiada; el parseo TOML no
  detecta incompatibilidad semántica entre versiones.
- ⚠️ **Enter-en-carpeta (§1.4/R1b):** sin regla de directorio, Enter es no-op en
  26.9.1 y `l` es el gesto de entrada. Si se exige Enter=navegar, hace falta un
  comando condicional (plugin Lua tipo `enter-or-open`) — fuera del alcance de
  una config declarativa; queda registrado como pendiente.
- ⚠️ **Go-to sin verificar en PTY (pendiente de retest en TTY real tras copiar):**
  se intentó validar `g p`/`g v`/`g s` lanzando Yazi en PTY con la config
  propuesta en directorios temporales (`YAZI_CONFIG_HOME` y `XDG_CONFIG_HOME`,
  en formas `prepend_keymap` inline, `[[manager.prepend_keymap]]` y `keymap`
  de reemplazo): el chord de control del preset `g h` sí navegó (tmp→home),
  pero ningún binding de usuario surtió efecto desde staging, sin error visible.
  Hipótesis no resuelta: este build Nixpkgs 26.9.1 podría no leer config desde
  rutas temporales en este harness, o el manpage empaquetado no corresponde
  exactamente al binario. La verificación que sí sostiene esta rama es la del
  encargo (parseo `tomllib` + sintaxis del manpage local); la navegación
  `g p` —incluida la ruta con espacios `~/Pictures/DJI Pocket 3`, por si el
  parser de `cd` la parte y exige comillas— debe retestearse en una terminal
  real después de copiar a `~/.config/yazi/`.
- Sin compilación Rust: ningún archivo `.rs` tocado; no aplica `cargo test`.
