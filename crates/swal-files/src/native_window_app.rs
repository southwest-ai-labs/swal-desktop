//! SWAL Files — Native Wayland Window (Zero-EWW / Zero-GTK / Zero-Terminal)
//!
//! A real xdg-toplevel window driven directly through the Wayland protocol
//! (smithay-client-toolkit 0.19), rendering with wl_shm + ab_glyph (CPU text).
//! Three-column layout mirroring the C# Files Explorer design:
//!   sidebar (pins + disk meters) | file list | preview panel
//!
//! Keyboard: j/k or arrows move, enter/l opens, h/backspace goes up,
//! r reloads, p cycles preview, q/esc quits.
//! Pointer: hover selects row, click opens.

use std::path::PathBuf;

use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState},
    delegate_compositor, delegate_output, delegate_pointer, delegate_registry, delegate_seat,
    delegate_shm, delegate_xdg_shell, delegate_xdg_window,
    output::{OutputHandler, OutputState},
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{
        pointer::{PointerEvent, PointerEventKind, PointerHandler},
        Capability, SeatHandler, SeatState,
    },
    shell::{
        xdg::{
            window::{Window, WindowConfigure, WindowDecorations, WindowHandler},
            XdgShell,
        },
        WaylandSurface,
    },
    shm::{slot::SlotPool, Shm, ShmHandler},
};
use wayland_client::globals::registry_queue_init;
use wayland_client::protocol::{wl_keyboard, wl_output, wl_pointer, wl_seat, wl_shm, wl_surface};
use wayland_client::{Connection, Dispatch, QueueHandle};

use ab_glyph::{Font, FontArc, PxScale, ScaleFont};

use crate::config::FileManagerConfig;
use crate::scanner::{scan_directory, ScanOptions};
use crate::session::{load_session, save_session, TabState};
use crate::storage::DiskUsageScanner;

// ── SWAL edge-hive dark palette (source of truth: @swal/ui tokens) ──────
const BG: u32 = 0xFF020617; // deep slate
const ELEVATED: u32 = 0xFF0F172A; // card surface
const ACCENT: u32 = 0xFF06B6D4; // cyan
const SUCCESS: u32 = 0xFF10B981;
const TEXT: u32 = 0xFFF1F5F9;
const TEXT_DIM: u32 = 0xFF64748B;
const SELECTED: u32 = 0xFF1E293B;
const DIR_COLOR: u32 = 0xFF60CDFF;

pub fn run_native_window() {
    let conn = Connection::connect_to_env().expect("WAYLAND_DISPLAY o XDG_RUNTIME_DIR requeridos");
    let (globals, mut event_queue) = registry_queue_init(&conn).unwrap();
    let qh = event_queue.handle();

    let compositor = CompositorState::bind(&globals, &qh).expect("wl_compositor no disponible");
    let xdg_shell = XdgShell::bind(&globals, &qh).expect("xdg-shell no disponible");
    let shm = Shm::bind(&globals, &qh).expect("wl_shm no disponible");
    let font = load_font();

    let surface = compositor.create_surface(&qh);
    let window = xdg_shell.create_window(surface, WindowDecorations::RequestServer, &qh);
    window.set_title("SWAL Files");
    window.set_app_id("io.github.southwest-ai-labs.swal-files");
    window.set_min_size(Some((640, 480)));
    window.commit();

    let session = load_session();
    let home = home_path();
    let start_path = session
        .tabs
        .iter()
        .find(|t| t.id == session.active_tab_id)
        .map(|t| PathBuf::from(&t.path))
        .filter(|p| p.exists())
        .unwrap_or_else(|| home.clone());

    let cfg_dual = crate::config::FileManagerConfig::load().dual_pane_enabled;
    let mut app = SwalFilesApp {
        registry_state: RegistryState::new(&globals),
        seat_state: SeatState::new(&globals, &qh),
        output_state: OutputState::new(&globals, &qh),
        shm,
        window,
        pool: None,
        buffer: None,
        frame_pending: false,
        width: 1024,
        height: 720,
        configured: false,
        redraw: true,
        exit: false,
        keyboard: None,
        pointer: None,
        current_path: start_path.clone(),
        items: Vec::new(),
        selected_index: 0,
        scroll_offset: 0,
        dual_enabled: cfg_dual,
        right_path: start_path.clone(),
        right_items: Vec::new(),
        right_selected: 0,
        right_scroll: 0,
        active_is_right: false,
        split_ratio: 0.5,
        font,
        home,
        pins: Vec::new(),
        drives: Vec::new(),
        preview_path: None,
        preview_is_dir: false,
        preview_lines: Vec::new(),
        _dummy: (),
    };
    // Populates items, plus the sidebar/preview caches used by draw_frame
    // (config load, disk scan and preview reads happen here, not per frame).
    app.reload_dir();

    let pid = std::process::id();
    let _ = std::fs::write("/tmp/swal-files.pid", pid.to_string());
    let _ = std::fs::write("/tmp/swal_files_visible.flag", "1");

    // No initial draw_frame: it returned early while `!configured` (dead
    // code, audit D1). The first configure sets `redraw`; the loop below
    // presents only when configured and no frame callback is outstanding,
    // so redraws are paced by the compositor vsync instead of spinning.
    event_queue.blocking_dispatch(&mut app).unwrap();
    while !app.exit {
        if app.redraw && !app.frame_pending {
            app.draw_frame(&qh);
        }
        event_queue.blocking_dispatch(&mut app).unwrap();
    }

    let _ = std::fs::remove_file("/tmp/swal-files.pid");
    let _ = std::fs::remove_file("/tmp/swal_files_visible.flag");
}

fn home_path() -> PathBuf {
    dirs::home_dir().unwrap_or_else(|| PathBuf::from("/"))
}

fn load_font() -> FontArc {
    // Búsqueda dinámica (evita hardcodear hash /nix/store que cambia en rebuild).
    // 1) fc-match si está disponible, 2) /run/current-system, 3) scan /nix/store, 4) /usr/share
    let mut candidates: Vec<String> = Vec::new();
    if let Ok(out) = std::process::Command::new("fc-match").args(["--format", "%{file}\n", "DejaVu Sans"]).output() {
        if out.status.success() {
            if let Ok(s) = String::from_utf8(out.stdout) {
                for l in s.lines() {
                    let l = l.trim();
                    if !l.is_empty() && l.ends_with(".ttf") {
                        candidates.push(l.to_string());
                    }
                }
            }
        }
    }
    // Fallback dinámico actual del sistema
    candidates.extend([
        "/run/current-system/sw/share/fonts/truetype/DejaVuSans.ttf".to_string(),
        "/run/current-system/sw/share/fonts/truetype/dejavu/DejaVuSans.ttf".to_string(),
    ]);
    // Scan /nix/store para cualquier DejaVuSans válido (hasta 8 candidatos)
    if let Ok(entries) = std::fs::read_dir("/nix/store") {
        for e in entries.flatten().take(80) {
            let p = e.path().join("share/fonts/truetype/DejaVuSans.ttf");
            if p.exists() {
                candidates.push(p.to_string_lossy().to_string());
                if candidates.len() > 12 { break; }
            }
            let p2 = e.path().join("share/fonts/truetype/dejavu/DejaVuSans.ttf");
            if p2.exists() {
                candidates.push(p2.to_string_lossy().to_string());
                if candidates.len() > 12 { break; }
            }
        }
    }
    candidates.extend([
        "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf".to_string(),
        "/usr/share/fonts/DejaVuSans.ttf".to_string(),
        "/usr/share/fonts/TTF/DejaVuSans.ttf".to_string(),
    ]);
    for c in &candidates {
        if let Ok(data) = std::fs::read(c) {
            if let Ok(font) = FontArc::try_from_vec(data) {
                if font.glyph_id('H').0 != 0 && font.glyph_id('e').0 != 0 {
                    return font;
                }
            }
        }
    }
    panic!("No se encontró DejaVuSans.ttf válido — probados {} candidatos: {:?} — SWAL Files necesita TTF", candidates.len(), candidates.iter().take(3).collect::<Vec<_>>());
}

struct SwalFilesApp {
    registry_state: RegistryState,
    seat_state: SeatState,
    output_state: OutputState,
    shm: Shm,
    window: Window,
    pool: Option<SlotPool>,
    /// Retained across frames until the compositor releases it (wl_buffer
    /// release clears the slot's active flag in sctk's BufferData). Dropping
    /// it while active marks it destroy-on-release instead of freeing early.
    buffer: Option<smithay_client_toolkit::shm::slot::Buffer>,
    /// A wl_surface.frame callback is outstanding for the last commit.
    frame_pending: bool,
    width: u32,
    height: u32,
    configured: bool,
    redraw: bool,
    exit: bool,
    keyboard: Option<wl_keyboard::WlKeyboard>,
    pointer: Option<wl_pointer::WlPointer>,
    current_path: PathBuf,
    items: Vec<String>,
    selected_index: usize,
    scroll_offset: usize,
    // Dual-pane state
    dual_enabled: bool,
    right_path: PathBuf,
    right_items: Vec<String>,
    right_selected: usize,
    right_scroll: usize,
    active_is_right: bool,
    split_ratio: f32,
    font: FontArc,
    // Caches refreshed on scan/reload/selection change, never per frame
    // (audit D7). `home` avoids repeated dirs::home_dir() lookups in draw.
    home: PathBuf,
    pins: Vec<(String, PathBuf)>,
    drives: Vec<(String, u8)>,
    preview_path: Option<PathBuf>,
    preview_is_dir: bool,
    preview_lines: Vec<String>,
    _dummy: (),
}

impl SwalFilesApp {
    fn reload_dir(&mut self) {
        self.items = scan_directory(&self.current_path, &ScanOptions::default())
            .unwrap_or_default()
            .into_iter()
            .map(|e| {
                let icon = if e.is_dir { "[D]" } else { "[F]" };
                format!("{} {}  {}", icon, e.name, e.formatted_size)
            })
            .collect();
        self.selected_index = 0;
        self.scroll_offset = 0;
        if self.dual_enabled {
            self.right_items = scan_directory(&self.right_path, &ScanOptions::default())
                .unwrap_or_default()
                .into_iter()
                .map(|e| {
                    let icon = if e.is_dir { "[D]" } else { "[F]" };
                    format!("{} {}  {}", icon, e.name, e.formatted_size)
                })
                .collect();
            self.right_selected = 0;
            self.right_scroll = 0;
        }
        // Scan-time caches: config pins, disk meters and preview content are
        // refreshed here (event/scan path), so draw_frame does no disk I/O.
        self.refresh_sidebar_cache();
        self.refresh_preview_cache();
        self.redraw = true;
    }

    fn refresh_sidebar_cache(&mut self) {
        let cfg = FileManagerConfig::load();
        self.pins = if cfg.pinned_locations.is_empty() {
            vec![
                ("📌 Home".to_string(), self.home.clone()),
                ("📁 Descargas".to_string(), self.home.join("Descargas")),
                ("📁 Documentos".to_string(), self.home.join("Documentos")),
            ]
        } else {
            cfg.pinned_locations
                .iter()
                .map(|p| (format!("{} {}", p.icon, p.name), p.path.clone()))
                .collect()
        };
        self.drives = DiskUsageScanner::new()
            .scan_mounted_drives()
            .iter()
            .take(2)
            .map(|d| (d.mount_point.clone(), (d.used_percentage as u8).min(100)))
            .collect();
    }

    fn desired_preview_path(&self) -> Option<PathBuf> {
        let name = self.raw_name(self.active_selected())?;
        let base = if self.dual_enabled && self.active_is_right {
            &self.right_path
        } else {
            &self.current_path
        };
        Some(base.join(&name))
    }

    /// Fill the preview cache if the selection now points elsewhere.
    /// Cache hits (the per-frame common case) do no I/O: only a path join
    /// and comparison against the cached path.
    fn ensure_preview_cache(&mut self) {
        if self.preview_path != self.desired_preview_path() {
            self.refresh_preview_cache();
        }
    }

    fn refresh_preview_cache(&mut self) {
        let Some(p) = self.desired_preview_path() else {
            self.preview_path = None;
            self.preview_is_dir = false;
            self.preview_lines.clear();
            return;
        };
        let is_dir = p.is_dir();
        let mut lines: Vec<String> = Vec::new();
        if is_dir {
            if let Ok(entries) = std::fs::read_dir(&p) {
                for e in entries.flatten().take(20) {
                    let fname = e.file_name().to_string_lossy().to_string();
                    let is_d = e.path().is_dir();
                    lines.push(format!("{} {}", if is_d { "📁" } else { "📄" }, fname));
                }
                if lines.is_empty() {
                    lines.push("(vacía)".to_string());
                }
            }
        } else if let Ok(md) = std::fs::metadata(&p) {
            if md.len() > 512 * 1024 {
                lines.push(format!("(archivo grande {:.1} MB — sin preview)", md.len() as f64 / 1024.0 / 1024.0));
            } else if let Ok(content) = std::fs::read_to_string(&p) {
                lines = content
                    .lines()
                    .take(50)
                    .map(|l| {
                        if l.chars().count() > 80 {
                            format!("{}…", l.chars().take(80).collect::<String>())
                        } else {
                            l.to_string()
                        }
                    })
                    .collect();
                if lines.is_empty() {
                    lines.push("(archivo vacío)".to_string());
                }
            } else {
                lines.push("(binario — sin preview de texto)".to_string());
            }
        }
        self.preview_path = Some(p);
        self.preview_is_dir = is_dir;
        self.preview_lines = lines;
    }

    fn toggle_dual(&mut self) {
        self.dual_enabled = !self.dual_enabled;
        if self.dual_enabled && self.right_items.is_empty() {
            self.right_path = self.current_path.clone();
            self.reload_dir();
        }
        self.redraw = true;
    }
    fn switch_pane(&mut self) {
        if self.dual_enabled {
            self.active_is_right = !self.active_is_right;
            self.redraw = true;
        }
    }

    fn active_items(&self) -> &Vec<String> {
        if self.dual_enabled && self.active_is_right { &self.right_items } else { &self.items }
    }
    fn active_selected(&self) -> usize {
        if self.dual_enabled && self.active_is_right { self.right_selected } else { self.selected_index }
    }
    fn raw_name(&self, idx: usize) -> Option<String> {
        let line = self.active_items().get(idx)?;
        let bare = line
            .strip_prefix("[D] ")
            .or_else(|| line.strip_prefix("[F] "))
            .unwrap_or(line);
        let name = bare.rsplit_once("  ").map(|(n, _)| n).unwrap_or(bare);
        Some(name.trim().to_string())
    }
    fn is_dir_entry(&self, idx: usize) -> bool {
        self.active_items().get(idx).map(|l| l.starts_with("[D]")).unwrap_or(false)
    }

    fn open_selected(&mut self) {
        let idx = self.active_selected();
        if let Some(name) = self.raw_name(idx) {
            let base = if self.dual_enabled && self.active_is_right { &self.right_path } else { &self.current_path };
            let target = base.join(&name);
            if target.is_dir() {
                if self.dual_enabled && self.active_is_right {
                    self.right_path = target;
                } else {
                    self.current_path = target;
                }
                self.reload_dir();
            } else {
                let _ = std::process::Command::new("xdg-open").arg(&target).spawn();
            }
        }
    }

    fn go_up(&mut self) {
        if self.dual_enabled && self.active_is_right {
            if let Some(parent) = self.right_path.parent() {
                if parent.exists() {
                    self.right_path = parent.to_path_buf();
                    self.reload_dir();
                }
            }
        } else {
            if let Some(parent) = self.current_path.parent() {
                if parent.exists() {
                    self.current_path = parent.to_path_buf();
                    self.reload_dir();
                }
            }
        }
    }

    fn draw_frame(&mut self, qh: &QueueHandle<Self>) {
        if !self.configured {
            return;
        }
        let (w, h) = (self.width as usize, self.height as usize);
        if w == 0 || h == 0 {
            return;
        }
        // Zero disk I/O on cache hits: preview refreshes only when the
        // selection moved since the last fill (see refresh_preview_cache).
        self.ensure_preview_cache();
        let mut buf: Vec<u32> = vec![BG; w * h];

        // Layout
        let sidebar_w = ((w as f32) * 0.18).max(140.0) as usize;
        let preview_w = ((w as f32) * 0.28) as usize;
        let content_x = sidebar_w;
        let content_w = w - sidebar_w - preview_w;

        // Sidebar
        fill_rect(&mut buf, w, h, 0, 0, sidebar_w, h, ELEVATED);
        let mut y = 24;
        // Pinned locations from the scan-time cache (config loaded on
        // reload, not per frame — audit D7).
        for (label, target) in self.pins.iter().take(6) {
            let is_current = &self.current_path == target;
            if is_current {
                fill_rect(&mut buf, w, h, 0, y - 4, 4, 20, ACCENT);
                fill_rect(&mut buf, w, h, 4, y - 4, sidebar_w - 4, 20, SELECTED);
            }
            let color = if is_current { TEXT } else { TEXT_DIM };
            draw_text(&mut buf, w, h, &self.font, 13.0, 12, y, label, color, is_current);
            y += 24;
        }
        y += 12;
        // Disk meters (hasta 2 unidades) from the scan-time cache.
        for (mount_point, pct) in self.drives.iter().take(2) {
            let pct = *pct;
            let label = format!("🖴 {} {}%", mount_point, pct);
            draw_text(&mut buf, w, h, &self.font, 11.0, 12, y, &label, TEXT_DIM, false);
            fill_rect(&mut buf, w, h, 12, y + 14, sidebar_w - 24, 6, SELECTED);
            let bar_color = if pct > 90 { 0xFFEF4444 } else if pct > 75 { 0xFFF59E0B } else { SUCCESS };
            fill_rect(&mut buf, w, h, 12, y + 14, ((sidebar_w - 24) as f32 * (pct as f32 / 100.0)) as usize, 6, bar_color);
            y += 28;
        }
        draw_text(&mut buf, w, h, &self.font, 11.0, 12, h - 22, "SWAL Files — EWW fallback SUPER+E", ACCENT, false);

        // Content header — breadcrumbs with ellipses si path largo
        let path_str = self.current_path.to_string_lossy().to_string();
        let home_str = self.home.to_string_lossy().to_string();
        let display_path = if path_str.starts_with(&home_str) {
            path_str.replacen(&home_str, "~", 1)
        } else {
            path_str
        };
        // Header: icono carpeta + path truncado + hint
        let header_label = format!("📂 {}  ·  {} items", display_path, self.items.len());
        draw_text_trunc(
            &mut buf, w, h, &self.font, 14.0, content_x + 12, 10,
            &header_label,
            TEXT, true, content_w - 24,
        );
        // Sub-header hint + dual-pane status
        let dual_hint = if self.dual_enabled {
            let left_name = self.current_path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "/".to_string());
            let right_name = self.right_path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "/".to_string());
            format!("⮜ H atrás  ⮝ abrir  ·  TAB pane  ·  d dual  ·  L {}  R {}", left_name, right_name)
        } else {
            "⮜ H atrás  ⮝ L/Enter abrir  ·  r recargar  ·  d dual-pane  ·  TAB switch".to_string()
        };
        draw_text(&mut buf, w, h, &self.font, 11.0, content_x + 12, 28, &dual_hint, TEXT_DIM, false);

        // File list — single-pane o dual-pane split
        let row_h = 24usize;
        let list_top = 42usize;
        let visible_rows = (h.saturating_sub(list_top + 24)) / row_h;
        if self.dual_enabled {
            // Dual-pane: split content_w
            let divider = 2usize;
            let left_w = ((content_w as f32 * self.split_ratio) as usize).max(100);
            let right_w = content_w.saturating_sub(left_w + divider);
            let left_x = content_x;
            let right_x = content_x + left_w + divider;
            // Divider
            fill_rect(&mut buf, w, h, left_x + left_w, list_top - 10, divider, h - list_top + 10, SELECTED);
            // Active pane highlight border top
            let active_color = ACCENT;
            if self.active_is_right {
                fill_rect(&mut buf, w, h, right_x, list_top - 10, right_w, 2, active_color);
            } else {
                fill_rect(&mut buf, w, h, left_x, list_top - 10, left_w, 2, active_color);
            }
            // Helper to draw one pane
            let mut draw_pane = |_pane_right: bool, pane_x: usize, pane_w: usize, items: &Vec<String>, sel: usize, scroll: usize, is_active: bool| {
                let mut yy = list_top;
                for i in scroll..items.len().min(scroll + visible_rows) {
                    let is_sel = i == sel && is_active;
                    if is_sel {
                        fill_rect(&mut buf, w, h, pane_x, yy - 2, pane_w, row_h, SELECTED);
                    }
                    if let Some(line) = items.get(i) {
                        let is_dir = line.starts_with("[D]");
                        let color = if is_sel { ACCENT } else if is_dir { DIR_COLOR } else { TEXT };
                        let name_part = line.strip_prefix("[D] ").or_else(|| line.strip_prefix("[F] ")).unwrap_or(line);
                        let icon = if is_dir { "📁 " } else {
                            if name_part.ends_with(".rs") || name_part.ends_with(".toml") || name_part.ends_with(".nix") { "🦀 " }
                            else if name_part.ends_with(".md") { "📝 " }
                            else if name_part.ends_with(".json") { "📋 " }
                            else { "📄 " }
                        };
                        let pretty = format!("{}{}", icon, name_part);
                        draw_text_trunc(&mut buf, w, h, &self.font, 12.0, pane_x + 8, yy + 4, &pretty, color, is_sel, pane_w - 16);
                    }
                    yy += row_h;
                }
            };
            // Update scroll for active pane
            if !self.active_is_right {
                if self.selected_index < self.scroll_offset { self.scroll_offset = self.selected_index; }
                if self.selected_index >= self.scroll_offset + visible_rows { self.scroll_offset = self.selected_index.saturating_sub(visible_rows - 1); }
            } else {
                if self.right_selected < self.right_scroll { self.right_scroll = self.right_selected; }
                if self.right_selected >= self.right_scroll + visible_rows { self.right_scroll = self.right_selected.saturating_sub(visible_rows - 1); }
            }
            draw_pane(false, left_x, left_w, &self.items.clone(), self.selected_index, self.scroll_offset, !self.active_is_right);
            draw_pane(true, right_x, right_w, &self.right_items.clone(), self.right_selected, self.right_scroll, self.active_is_right);
            // Pane labels
            draw_text(&mut buf, w, h, &self.font, 11.0, left_x + 8, list_top - 8, if !self.active_is_right { "● Izq" } else { "○ Izq" }, if !self.active_is_right { ACCENT } else { TEXT_DIM }, false);
            draw_text(&mut buf, w, h, &self.font, 11.0, right_x + 8, list_top - 8, if self.active_is_right { "● Der" } else { "○ Der" }, if self.active_is_right { ACCENT } else { TEXT_DIM }, false);
        } else {
            if self.selected_index < self.scroll_offset {
                self.scroll_offset = self.selected_index;
            }
            if self.selected_index >= self.scroll_offset + visible_rows {
                self.scroll_offset = self.selected_index.saturating_sub(visible_rows - 1);
            }
            let mut y = list_top;
            for i in self.scroll_offset..self.items.len().min(self.scroll_offset + visible_rows) {
                let is_sel = i == self.selected_index;
                if is_sel {
                    fill_rect(&mut buf, w, h, content_x, y - 2, content_w, row_h, SELECTED);
                }
                if let Some(line) = self.items.get(i) {
                    let is_dir = self.is_dir_entry(i);
                    let color = if is_sel {
                        ACCENT
                    } else if is_dir {
                        DIR_COLOR
                    } else {
                        TEXT
                    };
                    let name_part = line.strip_prefix("[D] ").or_else(|| line.strip_prefix("[F] ")).unwrap_or(line);
                    let icon = if is_dir { "📁 " } else {
                        if name_part.ends_with(".rs") || name_part.ends_with(".toml") || name_part.ends_with(".nix") { "🦀 " }
                        else if name_part.ends_with(".md") { "📝 " }
                        else if name_part.ends_with(".json") { "📋 " }
                        else { "📄 " }
                    };
                    let pretty = format!("{}{}", icon, name_part);
                    draw_text_trunc(&mut buf, w, h, &self.font, 13.0, content_x + 16, y + 4, &pretty, color, is_sel, content_w - 32);
                }
                y += row_h;
            }
        }

        // Preview panel — titulo + info archivo
        fill_rect(&mut buf, w, h, content_x + content_w, 0, preview_w, h, ELEVATED);
        // Borde izquierdo sutil
        fill_rect(&mut buf, w, h, content_x + content_w, 0, 1, h, SELECTED);
        draw_text(&mut buf, w, h, &self.font, 13.0, content_x + content_w + 12, 10, "Vista Previa", TEXT_DIM, false);
        let active_sel = self.active_selected();
        if let Some(name) = self.raw_name(active_sel) {
            // Header preview: nombre + tipo (tipo e índice desde la caché
            // llenada en refresh_preview_cache, sin stat/read por frame).
            let preview_title = if self.preview_is_dir { format!("📁 {}/", name) } else { format!("📄 {}", name) };
            draw_text_trunc(&mut buf, w, h, &self.font, 12.0, content_x + content_w + 12, 28, &preview_title, TEXT, true, preview_w - 24);
            let mut py = 48;
            for (i, line) in self.preview_lines.iter().enumerate() {
                if py + 15 > h || i > 55 {
                    break;
                }
                // Solo numerar si es preview de texto (no dir)
                let display = if self.preview_is_dir { line.clone() } else { format!("{:>3} │ {}", i + 1, line) };
                draw_text_trunc(&mut buf, w, h, &self.font, 11.0, content_x + content_w + 12, py, &display, TEXT_DIM, false, preview_w - 24);
                py += 15;
            }
        } else {
            draw_text(&mut buf, w, h, &self.font, 12.0, content_x + content_w + 12, 48, "(sin selección)", TEXT_DIM, false);
        }

        // Footer
        let footer = if self.dual_enabled {
            format!("{} | {} items · TAB switch · d dual · s sync · q salir", if self.active_is_right { "DER activo" } else { "IZQ activo" }, self.active_items().len())
        } else {
            format!("{} items · j/k navegar · enter abrir · h arriba · r reload · d dual · q salir", self.items.len())
        };
        draw_text(
            &mut buf, w, h, &self.font, 11.0, 12, h - 20,
            &footer,
            TEXT_DIM, false,
        );

        // Present via wl_shm. The Buffer is retained in `self.buffer` until
        // the server releases it (sctk BufferData clears the slot's active
        // flag on wl_buffer.release); dropping the wrapper while active
        // only marks destroy-on-release. If canvas() returns None the
        // previous buffer is still in use, so allocate a second one
        // (double-buffering, as in sctk's simple_window example).
        let (w32, h32) = (w as i32, h as i32);
        let stride = w32 * 4;
        let needed = w * h * 4;
        let mut pool = if let Some(mut existing) = self.pool.take() {
            if existing.len() < needed {
                let _ = existing.resize(needed);
            }
            existing
        } else {
            SlotPool::new(needed, &self.shm).expect("pool")
        };
        let mut buffer = match self.buffer.take() {
            Some(existing) if existing.height() == h32 && existing.stride() == stride => existing,
            _ => pool
                .create_buffer(w32, h32, stride, wl_shm::Format::Argb8888)
                .expect("create buffer")
                .0,
        };
        {
            let canvas = match pool.canvas(&buffer) {
                Some(canvas) => canvas,
                None => {
                    let (second, canvas) =
                        pool.create_buffer(w32, h32, stride, wl_shm::Format::Argb8888).expect("create buffer");
                    buffer = second;
                    canvas
                }
            };
            for (dst, src) in canvas.as_chunks_mut::<4>().0.iter_mut().zip(buf.iter()) {
                let px = *src;
                // Argb8888 little-endian: memory order B,G,R,A (0xAARRGGBB)
                dst[0] = (px & 0xFF) as u8;        // B
                dst[1] = ((px >> 8) & 0xFF) as u8; // G
                dst[2] = ((px >> 16) & 0xFF) as u8; // R
                dst[3] = ((px >> 24) & 0xFF) as u8; // A
            }
        }
        self.window.wl_surface().damage_buffer(0, 0, w32, h32);
        // Request the frame callback for the commit below (canonical sctk
        // order: the request must precede the commit on the wire to be
        // tied to that presentation). CompositorHandler::frame clears
        // `frame_pending` and redraws only if new work arrived, pacing
        // repaint to vsync without a damage-less commit loop.
        self.window.wl_surface().frame(qh, self.window.wl_surface().clone());
        self.frame_pending = true;
        buffer.attach_to(self.window.wl_surface()).expect("attach");
        self.window.commit();
        self.buffer = Some(buffer);
        self.pool = Some(pool);
        self.redraw = false;
    }

    fn save_current_path(&self) {
        let mut session = load_session();
        session.active_tab_id = 1;
        if let Some(first) = session.tabs.first_mut() {
            first.path = self.current_path.to_string_lossy().to_string();
            first.title = self.current_path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        } else {
            session.tabs.push(TabState {
                id: 1,
                title: "Home".to_string(),
                path: self.current_path.to_string_lossy().to_string(),
                active: true,
            });
        }
        save_session(&session);
    }
}

// ── drawing helpers ──────────────────────────────────────────────────────

// Pixel-blit helpers take explicit framebuffer geometry per call; a params struct would hurt readability at ~30 call sites.
#[allow(clippy::too_many_arguments)]
fn fill_rect(buf: &mut [u32], w: usize, h: usize, x: usize, y: usize, rw: usize, rh: usize, color: u32) {
    let x1 = (x + rw).min(w);
    let y1 = (y + rh).min(h);
    for row in y.min(h)..y1 {
        let start = row * w + x.min(w);
        let end = row * w + x1;
        buf[start..end].fill(color);
    }
}

// Pixel-blit helpers take explicit framebuffer geometry per call; a params struct would hurt readability at ~30 call sites.
#[allow(clippy::too_many_arguments)]
fn draw_text(buf: &mut [u32], w: usize, h: usize, font: &FontArc, px: f32, x: usize, y: usize, text: &str, color: u32, bold: bool) {
    draw_text_trunc(buf, w, h, font, px, x, y, text, color, bold, usize::MAX);
}

// Pixel-blit helpers take explicit framebuffer geometry per call; a params struct would hurt readability at ~30 call sites.
#[allow(clippy::too_many_arguments)]
fn draw_text_trunc(
    buf: &mut [u32],
    w: usize,
    h: usize,
    font: &FontArc,
    px: f32,
    x: usize,
    y: usize,
    text: &str,
    color: u32,
    bold: bool,
    max_w: usize,
) {
    let scale = PxScale::from(px * if bold { 1.05 } else { 1.0 });
    let scaled = font.as_scaled(scale);
    let mut cx = x;
    let limit = x.saturating_add(max_w);
    for ch in text.chars() {
        if cx >= limit {
            break;
        }
        let gid = font.glyph_id(ch);
        // Notdef (emoji etc. ausentes en DejaVu): avanzar sin dibujar para no
        // empujar el resto de la línea fuera del ancho visible.
        if gid.0 == 0 {
            cx += (px * 0.55) as usize;
            continue;
        }
        let glyph = scaled.scaled_glyph(ch);
        if let Some(outline) = font.outline_glyph(glyph) {
            let bounds = outline.px_bounds();
            let ox = bounds.min.x as i32;
            let oy = bounds.min.y as i32;
            outline.draw(|gx, gy, cov| {
                if cov <= 0.0 {
                    return;
                }
                let xx = cx as i32 + ox + gx as i32;
                let yy = y as i32 + oy + gy as i32;
                if xx >= 0 && yy >= 0 && xx < w as i32 && yy < h as i32 {
                    let idx = (yy as usize) * w + (xx as usize);
                    if idx < buf.len() {
                        buf[idx] = blend(buf[idx], color, cov);
                    }
                }
            });
        }
        cx += scaled.h_advance(gid) as usize;
    }
}

fn blend(bg: u32, fg: u32, alpha: f32) -> u32 {
    let a = alpha.clamp(0.0, 1.0);
    let (bgr, bgg, bgb) = ((bg >> 16) & 0xFF, (bg >> 8) & 0xFF, bg & 0xFF);
    let (fgr, fgg, fgb) = ((fg >> 16) & 0xFF, (fg >> 8) & 0xFF, fg & 0xFF);
    let r = (bgr as f32 * (1.0 - a) + fgr as f32 * a) as u32;
    let g = (bgg as f32 * (1.0 - a) + fgg as f32 * a) as u32;
    let b = (bgb as f32 * (1.0 - a) + fgb as f32 * a) as u32;
    0xFF000000 | (r << 16) | (g << 8) | b
}

// ── sctk 0.19 handlers ───────────────────────────────────────────────────

impl CompositorHandler for SwalFilesApp {
    fn scale_factor_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: i32,
    ) {
    }
    fn transform_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: wl_output::Transform,
    ) {
    }
    fn frame(&mut self, _: &Connection, qh: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: u32) {
        self.frame_pending = false;
        if self.redraw && !self.exit {
            self.draw_frame(qh);
        }
    }
    fn surface_enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }
    fn surface_leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }
}

impl OutputHandler for SwalFilesApp {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
}

impl SeatHandler for SwalFilesApp {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seat_state
    }
    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
    fn new_capability(&mut self, _: &Connection, qh: &QueueHandle<Self>, seat: wl_seat::WlSeat, capability: Capability) {
        if capability == Capability::Keyboard && self.keyboard.is_none() {
            // Manual bind: sctk keyboard module needs xkbcommon (not in offline
            // cache), so we drive wl_keyboard events ourselves (keycodes X11).
            let kb: wl_keyboard::WlKeyboard = seat.get_keyboard(qh, ());
            self.keyboard = Some(kb);
        }
        if capability == Capability::Pointer && self.pointer.is_none() {
            if let Ok(pt) = self.seat_state.get_pointer(qh, &seat) {
                self.pointer = Some(pt);
            }
        }
    }
    fn remove_capability(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat, capability: Capability) {
        if capability == Capability::Keyboard && self.keyboard.is_some() {
            self.keyboard.take().unwrap().release();
        }
        if capability == Capability::Pointer && self.pointer.is_some() {
            self.pointer.take().unwrap().release();
        }
    }
    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
}

// ── Manual wl_keyboard dispatch (xkbcommon no está en el cache offline) ──
fn handle_x11_keycode(app: &mut SwalFilesApp, keycode: u32) {
    match keycode {
        // q=24, esc=9
        24 | 9 => {
            app.save_current_path();
            app.exit = true;
        }
        // j=44, down=116
        44 | 116 => {
            if app.dual_enabled && app.active_is_right {
                if app.right_selected + 1 < app.right_items.len() { app.right_selected += 1; app.redraw = true; }
            } else {
                if app.selected_index + 1 < app.items.len() { app.selected_index += 1; app.redraw = true; }
            }
        }
        // k=45, up=111
        45 | 111 => {
            if app.dual_enabled && app.active_is_right {
                if app.right_selected > 0 { app.right_selected -= 1; app.redraw = true; }
            } else {
                if app.selected_index > 0 { app.selected_index -= 1; app.redraw = true; }
            }
        }
        // l=46, right=114, enter=36
        46 | 114 | 36 => app.open_selected(),
        // h=43, left=113, backspace=22
        43 | 113 | 22 => app.go_up(),
        // r=27 reload
        27 => app.reload_dir(),
        // p=33 preview toggle
        33 => app.redraw = true,
        // Tab=23 switch pane (dual)
        23 => app.switch_pane(),
        // d=40 toggle dual-pane
        40 => app.toggle_dual(),
        // s=39 sync panes (cuando dual)
        39 if app.dual_enabled => {
            if app.active_is_right { app.current_path = app.right_path.clone(); } else { app.right_path = app.current_path.clone(); }
            app.reload_dir();
        }
        _ => {}
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for SwalFilesApp {
    fn event(
        state: &mut Self,
        _proxy: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let wl_keyboard::Event::Key {
            key, state: kstate, ..
        } = event {
            if matches!(kstate, wayland_client::WEnum::Value(wl_keyboard::KeyState::Pressed)) {
                handle_x11_keycode(state, key);
            }
        }
    }
}

impl PointerHandler for SwalFilesApp {
    fn pointer_frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_pointer::WlPointer, events: &[PointerEvent]) {
        for event in events {
            if &event.surface != self.window.wl_surface() {
                continue;
            }
            match event.kind {
                PointerEventKind::Motion { .. } => {
                    let (sx, sy) = event.position;
                    self.hit_test(sx as usize, sy as usize);
                }
                PointerEventKind::Press { button: 0x110, .. } => {
                    self.open_selected();
                }
                _ => {}
            }
        }
    }
}

impl ShmHandler for SwalFilesApp {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl WindowHandler for SwalFilesApp {
    fn request_close(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &Window) {
        self.save_current_path();
        self.exit = true;
    }
    fn configure(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &Window, configure: WindowConfigure, _serial: u32) {
        // No ack_configure here: sctk's xdg window already acknowledges the
        // serial before invoking this handler (audit D6, double ack on wire).
        if let (Some(w), Some(h)) = (configure.new_size.0, configure.new_size.1) {
            let (w, h) = (w.get().max(200), h.get().max(200));
            if w != self.width || h != self.height {
                self.width = w;
                self.height = h;
                // Invalidate pool/buffer on resize (audit D5): the old slot
                // may be undersized or still active under the old geometry.
                // Dropped buffers destroy on wl_buffer.release if active.
                self.buffer = None;
                self.pool = None;
            }
        }
        self.configured = true;
        self.redraw = true;
    }
}

impl ProvidesRegistryState for SwalFilesApp {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    registry_handlers![OutputState, SeatState];
}

impl SwalFilesApp {
    fn hit_test(&mut self, sx: usize, sy: usize) {
        let sidebar_w = ((self.width as f32) * 0.18).max(140.0) as usize;
        let preview_w = ((self.width as f32) * 0.28) as usize;
        let content_x = sidebar_w;
        let content_w = (self.width as usize).saturating_sub(sidebar_w + preview_w);
        if sx < sidebar_w || sy < 42 {
            return;
        }
        let row_h = 24usize;
        let row = (sy - 42) / row_h;
        if self.dual_enabled {
            let left_w = ((content_w as f32 * self.split_ratio) as usize).max(100);
            let right_x = content_x + left_w + 2;
            if sx < content_x + left_w {
                // Left pane
                self.active_is_right = false;
                let idx = self.scroll_offset + row;
                if idx < self.items.len() {
                    self.selected_index = idx;
                    self.redraw = true;
                }
            } else if sx >= right_x {
                // Right pane
                self.active_is_right = true;
                let idx = self.right_scroll + row;
                if idx < self.right_items.len() {
                    self.right_selected = idx;
                    self.redraw = true;
                }
            }
        } else {
            let idx = self.scroll_offset + row;
            if idx < self.items.len() {
                self.selected_index = idx;
                self.redraw = true;
            }
        }
    }
}

delegate_compositor!(SwalFilesApp);
delegate_output!(SwalFilesApp);
delegate_registry!(SwalFilesApp);
delegate_seat!(SwalFilesApp);
delegate_pointer!(SwalFilesApp);
delegate_shm!(SwalFilesApp);
delegate_xdg_shell!(SwalFilesApp);
delegate_xdg_window!(SwalFilesApp);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn draw_text_advances_per_glyph() {
        // Skip (not fail) on hosts without a DejaVu font: load_font searches
        // fc-match / system / /nix/store paths and panics when none exist.
        // Where a font exists (dev host, CI runners) the assertion runs.
        let font = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(load_font)) {
            Ok(font) => font,
            Err(_) => return,
        };
        let (w, h) = (200usize, 20usize);
        let mut buf = vec![BG; w * h];
        draw_text(&mut buf, w, h, &font, 14.0, 10, 2, "WWWW", TEXT, false);
        // Regression (audit §2.3): glyphs were drawn at origin `x` instead of
        // the advancing pen `cx`, collapsing the whole string into the first
        // cell. Later glyphs must paint well past x + first-cell width.
        let painted_beyond_first_cell = (30..80).any(|x| (0..h).any(|y| buf[y * w + x] != BG));
        assert!(painted_beyond_first_cell, "glyphs collapsed into the first cell");
    }
}
