# Plan de producción de swal-files (2026-12-10)

Síntesis del orquestador a partir de la auditoría de contexto
([swal-files-audit.md](swal-files-audit.md), PR #158) y la extracción
Yazi/Superfile ([yazi-superfile-extraction.md](yazi-superfile-extraction.md), PR #159).
Evidencia en Xavier: `projects/swal-files/auditoria-periferia-2026-12-10` y
`projects/swal-files/yazi-superfile-extraction-2026-12-10`.

## 1. Estado real

- Árbol vivo único: `crates/swal-files` en este repo (periferia). Los otros dos
  (`otras apps/swal-files`, `swalfilesv2`) se retiran: el primero es librerías
  con un binario `println!` stub; el segundo, un frontend de un commit que
  depende por path de periferia.
- Diario hoy: overlay EWW (`SUPER+E` → `swal-shell toggle swal_files`).
  El renderer nativo Wayland (`--gui-force`) es WIP: el loop configure/commit
  sí completa, pero el texto se dibuja colapsado (bug `x` vs `cx`).
- Superficie agente: CLI headless (`view-json`, `nav`, `open-item`…) existe,
  pero `agent_protocol.rs` fabrica respuestas: nunca envía HTTP.

## 2. P0 — ventana nativa usable (bloquea producción)

Del diagnóstico de la auditoría, en orden:

1. `native_window_app.rs`: dibujar cada glifo en `cx` (posición del lápiz),
   no en `x` (origen). Es la causa del «negro» con texto sobreescrito.
2. Pedir frame callback tras cada commit (hoy: nunca) para ritmo vsync y
   evitar el bucle de redibujo continuo.
3. Quitar el doble `ack_configure`.
4. Retener el `Buffer` hasta su `release` y invalidar el pool al reconfigurar.
5. Eliminar I/O por frame: el dibujo no toca disco; el scanner corre aparte.

Criterio de aceptación: `swal-files --gui-force` abre ventana Wayland con
texto legible (evidencia: captura `grim`), `cargo check -p swal-files` en
`nix-shell` y salida de CLI headless sin regresiones.

## 3. Velocidad nivel Yazi (P1)

Yazi gana por: I/O asíncrono con tareas cancelables, lista virtualizada,
watchers y cero trabajo pesado en el hilo de dibujo. Superfile aporta el
tamaño de carpeta bajo demanda (al enfocar el panel de metadatos).

- Scanner async con cancelación (tokio): patrón Yazi scheduler →
  `app_runtime.rs` + scanner/VFS con `notify` (inotify) ya en dependencias.
- Lista virtualizada (ya reclamada en README): mantener, medir con 100k filas.
- Tamaño de carpeta al enfocar (Superfile): cálculo en background con caché
  por ruta+mtime, mostrado en propiedades; nunca en el path de scroll.
- Lint cero en frame: previews fuera del hilo de dibujo
  (spotter/previewer/preloader de Yazi → `preview.rs`/`scanner.rs`).

Metas medibles: arranque a primer frame < 200 ms en SSD local, scroll sin
trabajo de disco, `cargo test -p swal-files` verde.

## 4. Superficie agente real (P1)

Objetivo: que un agente (como este orquestador) pueda operar el explorador
sin GUI, al estilo `ya exec` de Yazi.

- `agent_protocol.rs`: HTTP real contra Xavier (`:8006`) en vez de respuestas
  fabricadas; si el servicio no responde, error explícito, nunca éxito falso.
- CLI JSON estable: `view-json` (listado), `nav`, `open-item`, más ops de
  selección/rename/trash con salida JSON por línea (equivalente a DDS stdout).
- Suite de humo CLI en CI (`cargo test -p swal-files` con casos CLI).

## 5. Empaquetado e integración (P2)

- Instalar el binario nuevo en `~/.local/bin/swal-files` solo tras P0 verde.
- `swal-files.desktop`: `Exec` con ruta absoluta (el `Exec=swal-files %U`
  actual falla donde `~/.local/bin` no está en PATH; ver extracción §1).
- Default MIME `inode/directory` → swal-files **solo** cuando la ventana
  nativa pase el criterio de aceptación; hasta entonces se queda Nemo.
- Pendientes de sistema (NixOS): `poppler-utils` (preview PDF en Yazi),
  `7zip` (archivos .7z/.rar), un visor PDF dedicado.

## 6. Yazi y Superfile en este sistema (ya aplicados)

- Superfile v1.6.1 instalado en `~/.local/bin/spf` (config generada en
  `~/.config/superfile/`).
- Yazi 26.9.1 con config corregida en `~/.config/yazi/`: openers
  (`edit=nvim` bloqueante, imagen/video/audio=`mpv` orphan, sin regla open
  para directorios → Enter/`l` navega), tema SWAL intacto, sección `[mgr]`
  (en 26.9.1 `[manager]` se ignora en keymap) y go-to verificados en TTY:
  `g p` → `~/Pictures/DJI Pocket 3`, `g v` → `~/Videos/DJI`,
  `g s` → `~/proyectosSWAL`.
- Causa raíz de «Yazi no me abre archivos»: defaults xdg rotos
  (carpeta → swal-files caído, imagen/PDF → Brave) + regla de directorio
  que mandaba Enter al opener. Detalle y evidencia en la extracción §1.

## 7. Orden de trabajo

| Orden | Trabajo | Resultado observable |
|---|---|---|
| P0 | Fixes de ventana nativa (cx, frame callback, ack, buffer, sin I/O por frame) | `--gui-force` legible en captura `grim` |
| P1 | agent_protocol HTTP real + CLI JSON estable | Smoke CLI contra Xavier local |
| P1 | Scanner async cancelable + folder-size on-focus | Medición: listado 100k sin I/O en scroll |
| P2 | Empaquetado, .desktop absoluto, defaults MIME | `swal-files` abre por defecto de carpeta |
| P2 | Retirar árboles `otras apps` y `swalfilesv2` | Un solo árbol vivo |
