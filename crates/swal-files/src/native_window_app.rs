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

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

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
use crate::entry::format_size;
use crate::scanner::{scan_directory, ScanOptions};
use crate::session::{load_session, save_session, TabState};
use crate::storage::DiskUsageScanner;

// ── SWAL edge-hive dark palette (source of truth: @swal/ui tokens) ──────
const BG: u32 = 0xFF020617; // deep slate canvas
const ELEVATED: u32 = 0xFF0F172A; // sidebar / preview / status bar surface
const SURFACE_HEADER: u32 = 0xFF0B1222; // subtle header surface
const BORDER: u32 = 0xFF1E293B; // 1px hairline divider
const ACCENT: u32 = 0xFF06B6D4; // single primary cyan accent
const SUCCESS: u32 = 0xFF10B981; // disk meter ok
const WARNING: u32 = 0xFFF59E0B; // disk meter > 75%
const DANGER: u32 = 0xFFEF4444; // disk meter > 90%
const TEXT: u32 = 0xFFF1F5F9; // primary text
const TEXT_DIM: u32 = 0xFF94A3B8; // secondary text
const TEXT_MUTED: u32 = 0xFF64748B; // hints, section labels, placeholders
const SELECTED: u32 = 0xFF1E293B; // active selection fill
const SELECTED_INACTIVE: u32 = 0xFF111C30; // inactive dual-pane selection fill
const DIR_COLOR: u32 = 0xFF7DD3FC; // directory tint aligned with cyan accent

// ── Unified spacing & typography scale (4px base grid) ──────────────────
const SPACE_XS: usize = 4;
const SPACE_SM: usize = 8;
const SPACE_MD: usize = 12;
const SPACE_LG: usize = 16;

const BORDER_W: usize = 1;
const FOCUS_BAR_W: usize = 3;
const DUAL_DIVIDER_W: usize = 2;
const DUAL_ACTIVE_BAR_H: usize = 2;

const HEADER_H: usize = 56;
const STATUS_BAR_H: usize = 30;
const ROW_H: usize = 28;
const SIDEBAR_ROW_H: usize = 28;
const PREVIEW_LINE_H: usize = 17;
const DISK_BAR_H: usize = 6;
const DISK_ROW_H: usize = 36;
const DUAL_LABEL_H: usize = 22;

const SIDEBAR_RATIO: f32 = 0.19;
const SIDEBAR_MIN_W: f32 = 164.0;
const PREVIEW_RATIO: f32 = 0.28;
const DUAL_PANE_MIN_W: usize = 120;
const SIZE_COL_W: usize = 76;

const FONT_HEADER: f32 = 15.0;
const FONT_BODY: f32 = 13.0;
const FONT_STATUS: f32 = 12.0;
const FONT_HINT: f32 = 11.5;
const FONT_LABEL: f32 = 10.5;

/// Folder-size budget per main-loop slice (entries visited between
/// dispatches). At vsync pace (~60 slices/s) that is ~12k entries/s of
/// background work without ever blocking `draw_frame` (Wave 1, Superfile
/// folder-size-on-focus + Yazi linemode `size` patterns).
const SIZE_STEP_BUDGET: usize = 200;

/// Resolved recursive size of one directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FolderSize {
    pub bytes: u64,
    /// Recursive entries seen under the root (files + subdirectories).
    pub count: u64,
    /// Root directory mtime at enqueue time; cache entries are dropped
    /// when the root mtime changes.
    pub mtime: Option<SystemTime>,
}

struct DirSizeJob {
    root: PathBuf,
    mtime: Option<SystemTime>,
    bytes: u64,
    count: u64,
    /// Open `read_dir` iterators, innermost last. Keeping the iterators
    /// (instead of whole-directory scans) is what makes the walk truly
    /// resumable inside a large flat directory.
    stack: Vec<std::fs::ReadDir>,
}

/// Incremental, budgeted folder-size calculator with a path cache.
///
/// Jobs advance only when `step` is called from the main loop *between*
/// Wayland dispatches — never from `draw_frame` — so a large folder
/// (e.g. 110 GB spread over a few hundred files) resolves in seconds
/// across frames instead of freezing the UI in one recursive scan.
#[derive(Default)]
pub(crate) struct FolderSizeWorker {
    cache: HashMap<PathBuf, FolderSize>,
    pending: HashSet<PathBuf>,
    queue: VecDeque<DirSizeJob>,
}

impl FolderSizeWorker {
    fn new() -> Self {
        Self::default()
    }

    /// Cache lookup only (no I/O) — safe to call from draw paths.
    pub(crate) fn get(&self, path: &Path) -> Option<&FolderSize> {
        self.cache.get(path)
    }

    pub(crate) fn has_pending(&self) -> bool {
        !self.queue.is_empty()
    }

    /// Queue `root` at the back. Returns the cached size when a fresh
    /// entry exists (root mtime unchanged), else `None` (row shows `--`
    /// until the job completes).
    pub(crate) fn enqueue(&mut self, root: &Path) -> Option<FolderSize> {
        self.enqueue_inner(root, false)
    }

    /// Like `enqueue`, but the job jumps the queue (Superfile
    /// folder-size-on-focus: the focused folder's preview header should
    /// not wait behind every other row's size job).
    pub(crate) fn enqueue_priority(&mut self, root: &Path) -> Option<FolderSize> {
        self.enqueue_inner(root, true)
    }

    fn enqueue_inner(&mut self, root: &Path, front: bool) -> Option<FolderSize> {
        // One stat at enqueue time (reload/selection path, never per
        // frame beyond the focus-change edge in `pump_folder_sizes`).
        let md = std::fs::symlink_metadata(root).ok()?;
        if !md.is_dir() {
            return None;
        }
        let mtime = md.modified().ok();
        if let Some(cached) = self.cache.get(root) {
            if cached.mtime == mtime {
                return Some(cached.clone());
            }
            self.cache.remove(root);
        }
        if self.pending.contains(root) {
            if front {
                if let Some(pos) = self.queue.iter().position(|j| j.root == root) {
                    if let Some(job) = self.queue.remove(pos) {
                        self.queue.push_front(job);
                    }
                }
            }
            return None;
        }
        self.pending.insert(root.to_path_buf());
        match std::fs::read_dir(root) {
            Ok(rd) => {
                let job = DirSizeJob {
                    root: root.to_path_buf(),
                    mtime,
                    bytes: 0,
                    count: 0,
                    stack: vec![rd],
                };
                if front {
                    self.queue.push_front(job);
                } else {
                    self.queue.push_back(job);
                }
                None
            }
            Err(_) => {
                // Unreadable root: cache as empty instead of re-queueing
                // it on every focus edge.
                let size = FolderSize { bytes: 0, count: 0, mtime };
                self.pending.remove(root);
                self.cache.insert(root.to_path_buf(), size.clone());
                Some(size)
            }
        }
    }

    /// Advance the queue by at most `budget` entries. Returns the roots
    /// completed during this slice, in completion order.
    pub(crate) fn step(&mut self, budget: usize) -> Vec<PathBuf> {
        let mut completed: Vec<PathBuf> = Vec::new();
        let mut remaining = budget;
        while remaining > 0 {
            enum Act {
                Advance,
                Complete(PathBuf, FolderSize),
                Idle,
            }
            let act = {
                let Some(job) = self.queue.front_mut() else {
                    break;
                };
                match job.stack.last_mut().map(|it| it.next()) {
                    None => Act::Idle,
                    Some(None) => {
                        job.stack.pop();
                        if job.stack.is_empty() {
                            Act::Complete(
                                job.root.clone(),
                                FolderSize { bytes: job.bytes, count: job.count, mtime: job.mtime },
                            )
                        } else {
                            Act::Advance
                        }
                    }
                    Some(Some(Err(_))) => {
                        remaining -= 1;
                        Act::Advance
                    }
                    Some(Some(Ok(entry))) => {
                        remaining -= 1;
                        job.count += 1;
                        if let Ok(ft) = entry.file_type() {
                            if ft.is_dir() {
                                if let Ok(rd) = std::fs::read_dir(entry.path()) {
                                    job.stack.push(rd);
                                }
                            } else if let Ok(md) = entry.metadata() {
                                job.bytes += md.len();
                            }
                        }
                        Act::Advance
                    }
                }
            };
            match act {
                Act::Advance => {}
                Act::Idle => break,
                Act::Complete(root, size) => {
                    self.queue.pop_front();
                    self.pending.remove(&root);
                    self.cache.insert(root.clone(), size);
                    completed.push(root);
                }
            }
        }
        completed
    }
}

/// Pure helper: rewrite the size suffix of one `[D] name  size` line.
/// Falls out of `apply_folder_size` so it is unit-testable without a window.
fn replace_line_dir_size(lines: &mut [String], base: &Path, root: &Path, formatted: &str) {
    for line in lines.iter_mut() {
        let Some(bare) = line.strip_prefix("[D] ") else {
            continue;
        };
        let name = bare.rsplit_once("  ").map(|(n, _)| n).unwrap_or(bare).trim();
        if base.join(name) == root {
            *line = format!("[D] {}  {}", name, formatted);
        }
    }
}

/// Preview header for a focused folder once its size resolved (Superfile
/// folder-size-on-focus pattern): total + recursive item count.
fn preview_dir_meta(size: &FolderSize) -> String {
    format!("{} · {} ítems", format_size(size.bytes, false), size.count)
}

pub fn run_native_window() {
    // `--chooser-file <path>` (Superfile pattern, Wave 1): when the user
    // confirms opening a file (Enter/l/click), the selected path is
    // written there and the process exits 0. Quitting without confirming
    // writes nothing. Parsed here (not in main.rs, outside this wave's
    // island) from the process argv: `swal-files --gui-force --chooser-file <path>`.
    let argv: Vec<String> = std::env::args().collect();
    let chooser_file = crate::cli::chooser_file_from_args(&argv);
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
        folder_sizes: FolderSizeWorker::new(),
        preview_size_path: None,
        chooser_file,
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
        // Folder sizes live here — between dispatches, paced by the
        // frame callback: one budgeted slice per loop turn, then either
        // a draw (which requests the next frame callback) or a blocking
        // dispatch that returns on that callback. While jobs remain we
        // keep `redraw` set so the callback chain never stalls; draw
        // itself stays I/O-free (cache lookups only).
        if app.pump_folder_sizes() {
            app.redraw = true;
        }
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
    /// Budgeted folder-size jobs + resolved cache (Wave 1). Advanced
    /// only by `pump_folder_sizes` between dispatches.
    folder_sizes: FolderSizeWorker,
    /// Last focused path handed to the size worker (focus edge detector
    /// for the on-focus job; avoids a stat per frame).
    preview_size_path: Option<PathBuf>,
    /// `--chooser-file` target (Superfile pattern); `None` = plain mode.
    chooser_file: Option<PathBuf>,
    _dummy: (),
}

impl SwalFilesApp {
    /// Scan one directory into `[D]/[F] name  size` lines. Folder rows
    /// seed a size job (or reuse a fresh cached size) at scan time; the
    /// row shows `--` until `pump_folder_sizes` completes the job.
    fn scan_items(&mut self, dir: &Path) -> Vec<String> {
        scan_directory(dir, &ScanOptions::default())
            .unwrap_or_default()
            .into_iter()
            .map(|e| {
                let icon = if e.is_dir { "[D]" } else { "[F]" };
                let size = if e.is_dir {
                    match self.folder_sizes.enqueue(&e.path) {
                        Some(resolved) => format_size(resolved.bytes, false),
                        None => "--".to_string(),
                    }
                } else {
                    e.formatted_size
                };
                format!("{} {}  {}", icon, e.name, size)
            })
            .collect()
    }

    /// Between-dispatches folder-size work (Wave 1): enqueue the focused
    /// folder on selection change (Superfile on-focus), then advance the
    /// queue by one budgeted slice and stamp any completed sizes into the
    /// visible lines. Returns true while work remains or just finished,
    /// so the caller keeps the frame-callback chain pacing the slices.
    fn pump_folder_sizes(&mut self) -> bool {
        let focus = self.desired_preview_path();
        if self.preview_size_path != focus {
            self.preview_size_path = focus.clone();
            if let Some(f) = &focus {
                self.folder_sizes.enqueue_priority(f);
            }
        }
        let completed = self.folder_sizes.step(SIZE_STEP_BUDGET);
        for root in &completed {
            if let Some(size) = self.folder_sizes.get(root).cloned() {
                let formatted = format_size(size.bytes, false);
                let left_base = self.current_path.clone();
                replace_line_dir_size(&mut self.items, &left_base, root, &formatted);
                if self.dual_enabled {
                    let right_base = self.right_path.clone();
                    replace_line_dir_size(&mut self.right_items, &right_base, root, &formatted);
                }
            }
        }
        !completed.is_empty() || self.folder_sizes.has_pending()
    }

    fn reload_dir(&mut self) {
        let left = self.current_path.clone();
        self.items = self.scan_items(&left);
        self.selected_index = 0;
        self.scroll_offset = 0;
        if self.dual_enabled {
            let right = self.right_path.clone();
            self.right_items = self.scan_items(&right);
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
            } else if let Some(chooser) = self.chooser_file.clone() {
                // Chooser mode (Superfile `--chooser-file`): confirming a
                // file writes its path and exits 0 (main simply returns).
                // Folders navigate above; q/esc/close exit without writing.
                if target.exists() {
                    match crate::cli::write_chooser_selection(&chooser, &target) {
                        Ok(()) => {
                            self.save_current_path();
                            self.exit = true;
                        }
                        Err(e) => eprintln!(
                            "swal-files: no se pudo escribir --chooser-file {}: {}",
                            chooser.display(),
                            e
                        ),
                    }
                }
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
        let (sidebar_w, preview_w, content_x, content_w) = layout_metrics(w);
        let body_h = h.saturating_sub(STATUS_BAR_H);
        let preview_x = content_x + content_w;

        // ── Sidebar ──────────────────────────────────────────────────────
        fill_rect(&mut buf, w, h, 0, 0, sidebar_w, body_h, ELEVATED);
        fill_rect(&mut buf, w, h, 0, 0, sidebar_w, HEADER_H, SURFACE_HEADER);
        fill_rect(&mut buf, w, h, 0, HEADER_H.saturating_sub(BORDER_W), sidebar_w, BORDER_W, BORDER);
        fill_rect(&mut buf, w, h, sidebar_w.saturating_sub(BORDER_W), 0, BORDER_W, body_h, BORDER);

        draw_text_trunc(
            &mut buf,
            w,
            h,
            &self.font,
            FONT_HEADER,
            SPACE_MD,
            text_baseline(SPACE_SM, HEADER_H.saturating_sub(SPACE_LG), FONT_HEADER),
            "SWAL Files",
            ACCENT,
            true,
            sidebar_w.saturating_sub(SPACE_MD * 2),
        );

        let mut y = HEADER_H + SPACE_MD;
        draw_text_trunc(
            &mut buf,
            w,
            h,
            &self.font,
            FONT_LABEL,
            SPACE_MD,
            text_baseline(y, SPACE_LG, FONT_LABEL),
            "LUGARES",
            TEXT_MUTED,
            true,
            sidebar_w.saturating_sub(SPACE_MD * 2),
        );
        y += SPACE_LG + SPACE_XS;

        // Pinned locations from the scan-time cache (config loaded on
        // reload, not per frame — audit D7). Strip heterogeneous emoji prefixes
        // at draw time so every pin shares one crisp DejaVuSans glyph style.
        let active_dir = if self.dual_enabled && self.active_is_right {
            &self.right_path
        } else {
            &self.current_path
        };
        for (label, target) in self.pins.iter().take(6) {
            if y + SIDEBAR_ROW_H > body_h {
                break;
            }
            let is_current = active_dir == target;
            if is_current {
                fill_rect(&mut buf, w, h, 0, y, sidebar_w.saturating_sub(BORDER_W), SIDEBAR_ROW_H, SELECTED);
                fill_rect(&mut buf, w, h, 0, y, FOCUS_BAR_W, SIDEBAR_ROW_H, ACCENT);
            }
            let glyph = if is_current { "▸" } else { "▪" };
            let glyph_color = if is_current { ACCENT } else { TEXT_MUTED };
            let label_color = if is_current { TEXT } else { TEXT_DIM };
            let baseline = text_baseline(y, SIDEBAR_ROW_H, FONT_BODY);
            draw_text(&mut buf, w, h, &self.font, FONT_BODY, SPACE_MD, baseline, glyph, glyph_color, is_current);
            let clean_label = strip_leading_icon(label);
            draw_text_trunc(
                &mut buf,
                w,
                h,
                &self.font,
                FONT_BODY,
                SPACE_MD + SPACE_LG,
                baseline,
                clean_label,
                label_color,
                is_current,
                sidebar_w.saturating_sub(SPACE_MD * 2 + SPACE_LG),
            );
            y += SIDEBAR_ROW_H;
        }

        // Disk meters (hasta 2 unidades) from the scan-time cache.
        if !self.drives.is_empty() && y + SPACE_LG + DISK_ROW_H <= body_h {
            y += SPACE_SM;
            fill_rect(&mut buf, w, h, SPACE_MD, y, sidebar_w.saturating_sub(SPACE_MD * 2), BORDER_W, BORDER);
            y += SPACE_MD;
            draw_text_trunc(
                &mut buf,
                w,
                h,
                &self.font,
                FONT_LABEL,
                SPACE_MD,
                text_baseline(y, SPACE_LG, FONT_LABEL),
                "DISCOS",
                TEXT_MUTED,
                true,
                sidebar_w.saturating_sub(SPACE_MD * 2),
            );
            y += SPACE_LG + SPACE_XS;

            let bar_w = sidebar_w.saturating_sub(SPACE_MD * 2);
            for (mount_point, pct) in self.drives.iter().take(2) {
                if y + DISK_ROW_H > body_h {
                    break;
                }
                let pct = *pct;
                let pct_str = format!("{}%", pct);
                let pct_w = measure_text_w(&self.font, FONT_HINT, false, &pct_str);
                let label_baseline = text_baseline(y, SPACE_LG, FONT_HINT);
                let mount_max_w = bar_w.saturating_sub(pct_w + SPACE_SM);
                draw_text_trunc(
                    &mut buf,
                    w,
                    h,
                    &self.font,
                    FONT_HINT,
                    SPACE_MD,
                    label_baseline,
                    mount_point,
                    TEXT_DIM,
                    false,
                    mount_max_w,
                );
                draw_text(
                    &mut buf,
                    w,
                    h,
                    &self.font,
                    FONT_HINT,
                    SPACE_MD + bar_w.saturating_sub(pct_w),
                    label_baseline,
                    &pct_str,
                    TEXT_MUTED,
                    false,
                );
                let bar_y = y + SPACE_LG + SPACE_XS;
                fill_rect(&mut buf, w, h, SPACE_MD, bar_y, bar_w, DISK_BAR_H, SELECTED);
                let bar_color = if pct > 90 {
                    DANGER
                } else if pct > 75 {
                    WARNING
                } else {
                    SUCCESS
                };
                let fill_w = ((bar_w as f32) * (pct as f32 / 100.0)) as usize;
                fill_rect(&mut buf, w, h, SPACE_MD, bar_y, fill_w, DISK_BAR_H, bar_color);
                y += DISK_ROW_H;
            }
        }

        // ── Content Header (breadcrumb + count primary, hints secondary) ─
        fill_rect(&mut buf, w, h, content_x, 0, content_w, HEADER_H, SURFACE_HEADER);
        fill_rect(&mut buf, w, h, content_x, HEADER_H.saturating_sub(BORDER_W), content_w, BORDER_W, BORDER);

        let display_path = format_display_path(active_dir, &self.home);
        let active_count = self.active_items().len();
        let count_label = if active_count == 1 {
            "1 item".to_string()
        } else {
            format!("{} items", active_count)
        };
        let count_w = measure_text_w(&self.font, FONT_STATUS, false, &count_label);
        let primary_baseline = text_baseline(SPACE_SM, 22, FONT_HEADER);
        let path_max_w = content_w.saturating_sub(SPACE_LG * 2 + count_w + SPACE_MD);
        draw_text_trunc(
            &mut buf,
            w,
            h,
            &self.font,
            FONT_HEADER,
            content_x + SPACE_LG,
            primary_baseline,
            &display_path,
            TEXT,
            true,
            path_max_w,
        );
        if content_w > count_w + SPACE_LG * 2 {
            draw_text(
                &mut buf,
                w,
                h,
                &self.font,
                FONT_STATUS,
                content_x + content_w.saturating_sub(SPACE_LG + count_w),
                primary_baseline,
                &count_label,
                ACCENT,
                false,
            );
        }

        let header_hint = if self.dual_enabled {
            let left_name = self
                .current_path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| "/".to_string());
            let right_name = self
                .right_path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| "/".to_string());
            format!(
                "Dual  L: {}  ·  R: {}  ·  Tab cambiar  ·  s sincronizar  ·  d simple",
                left_name, right_name
            )
        } else {
            "h subir  ·  l/Enter abrir  ·  r recargar  ·  d dual-pane".to_string()
        };
        draw_text_trunc(
            &mut buf,
            w,
            h,
            &self.font,
            FONT_HINT,
            content_x + SPACE_LG,
            text_baseline(HEADER_H.saturating_sub(24), 18, FONT_HINT),
            &header_hint,
            TEXT_MUTED,
            false,
            content_w.saturating_sub(SPACE_LG * 2),
        );

        // ── File list — single-pane o dual-pane split ────────────────────
        let list_top = if self.dual_enabled {
            HEADER_H + DUAL_LABEL_H
        } else {
            HEADER_H + SPACE_XS
        };
        let visible_rows = body_h.saturating_sub(list_top).max(ROW_H) / ROW_H;

        let draw_row = |buf: &mut [u32],
                        pane_x: usize,
                        pane_w: usize,
                        yy: usize,
                        line: &str,
                        is_dir: bool,
                        is_sel: bool,
                        is_active_pane: bool| {
            let focused_sel = is_sel && is_active_pane;
            if focused_sel {
                fill_rect(buf, w, h, pane_x, yy, pane_w, ROW_H, SELECTED);
                fill_rect(buf, w, h, pane_x, yy, FOCUS_BAR_W, ROW_H, ACCENT);
            } else if is_sel {
                fill_rect(buf, w, h, pane_x, yy, pane_w, ROW_H, SELECTED_INACTIVE);
            }
            let bare = line
                .strip_prefix("[D] ")
                .or_else(|| line.strip_prefix("[F] "))
                .unwrap_or(line);
            let (name, size_str) = bare
                .rsplit_once("  ")
                .map(|(n, s)| (n.trim(), s.trim()))
                .unwrap_or((bare.trim(), ""));

            let baseline = text_baseline(yy, ROW_H, FONT_BODY);
            let glyph = if is_dir { "▸" } else { "·" };
            let glyph_color = if focused_sel {
                ACCENT
            } else if is_dir {
                DIR_COLOR
            } else {
                TEXT_MUTED
            };
            draw_text(buf, w, h, &self.font, FONT_BODY, pane_x + SPACE_MD, baseline, glyph, glyph_color, focused_sel);

            let show_size = !size_str.is_empty() && pane_w > SIZE_COL_W + 96;
            let size_reserve = if show_size { SIZE_COL_W + SPACE_SM } else { 0 };
            let name_x = pane_x + SPACE_MD + SPACE_LG;
            let name_max_w = pane_w.saturating_sub(SPACE_MD * 2 + SPACE_LG + size_reserve);
            let name_color = if focused_sel {
                TEXT
            } else if is_dir {
                DIR_COLOR
            } else {
                TEXT
            };
            draw_text_trunc(
                buf,
                w,
                h,
                &self.font,
                FONT_BODY,
                name_x,
                baseline,
                name,
                name_color,
                focused_sel,
                name_max_w,
            );

            if show_size {
                let sw = measure_text_w(&self.font, FONT_HINT, false, size_str);
                let size_x = pane_x + pane_w.saturating_sub(SPACE_MD + sw);
                let size_color = if size_str == "--" {
                    TEXT_MUTED
                } else {
                    TEXT_DIM
                };
                draw_text(buf, w, h, &self.font, FONT_HINT, size_x, baseline, size_str, size_color, false);
            }
        };

        if self.dual_enabled {
            let left_w = ((content_w as f32 * self.split_ratio) as usize).max(DUAL_PANE_MIN_W);
            let right_w = content_w.saturating_sub(left_w + DUAL_DIVIDER_W);
            let left_x = content_x;
            let right_x = content_x + left_w + DUAL_DIVIDER_W;

            // Pane label bar + divider
            fill_rect(&mut buf, w, h, content_x, HEADER_H, content_w, DUAL_LABEL_H, SURFACE_HEADER);
            fill_rect(&mut buf, w, h, content_x, list_top.saturating_sub(BORDER_W), content_w, BORDER_W, BORDER);
            fill_rect(&mut buf, w, h, left_x + left_w, HEADER_H, DUAL_DIVIDER_W, body_h.saturating_sub(HEADER_H), BORDER);

            if self.active_is_right {
                fill_rect(&mut buf, w, h, right_x, HEADER_H, right_w, DUAL_ACTIVE_BAR_H, ACCENT);
            } else {
                fill_rect(&mut buf, w, h, left_x, HEADER_H, left_w, DUAL_ACTIVE_BAR_H, ACCENT);
            }
            let lbl_baseline = text_baseline(HEADER_H, DUAL_LABEL_H, FONT_LABEL);
            draw_text(
                &mut buf,
                w,
                h,
                &self.font,
                FONT_LABEL,
                left_x + SPACE_MD,
                lbl_baseline,
                if !self.active_is_right { "● IZQUIERDA" } else { "○ IZQUIERDA" },
                if !self.active_is_right { ACCENT } else { TEXT_MUTED },
                !self.active_is_right,
            );
            draw_text(
                &mut buf,
                w,
                h,
                &self.font,
                FONT_LABEL,
                right_x + SPACE_MD,
                lbl_baseline,
                if self.active_is_right { "● DERECHA" } else { "○ DERECHA" },
                if self.active_is_right { ACCENT } else { TEXT_MUTED },
                self.active_is_right,
            );

            // Update scroll for active pane
            if !self.active_is_right {
                if self.selected_index < self.scroll_offset {
                    self.scroll_offset = self.selected_index;
                }
                if self.selected_index >= self.scroll_offset + visible_rows {
                    self.scroll_offset = self.selected_index.saturating_sub(visible_rows.saturating_sub(1));
                }
            } else {
                if self.right_selected < self.right_scroll {
                    self.right_scroll = self.right_selected;
                }
                if self.right_selected >= self.right_scroll + visible_rows {
                    self.right_scroll = self.right_selected.saturating_sub(visible_rows.saturating_sub(1));
                }
            }

            let left_items = self.items.clone();
            let right_items = self.right_items.clone();
            for (pane_x, pane_w, items, sel, scroll, is_active) in [
                (left_x, left_w, &left_items, self.selected_index, self.scroll_offset, !self.active_is_right),
                (right_x, right_w, &right_items, self.right_selected, self.right_scroll, self.active_is_right),
            ] {
                if items.is_empty() {
                    draw_text_trunc(
                        &mut buf,
                        w,
                        h,
                        &self.font,
                        FONT_BODY,
                        pane_x + SPACE_MD,
                        text_baseline(list_top + SPACE_SM, ROW_H, FONT_BODY),
                        "(carpeta vacía)",
                        TEXT_MUTED,
                        false,
                        pane_w.saturating_sub(SPACE_MD * 2),
                    );
                } else {
                    let mut yy = list_top;
                    for i in scroll..items.len().min(scroll + visible_rows) {
                        if let Some(line) = items.get(i) {
                            draw_row(&mut buf, pane_x, pane_w, yy, line, line.starts_with("[D]"), i == sel, is_active);
                        }
                        yy += ROW_H;
                    }
                }
            }
        } else {
            if self.selected_index < self.scroll_offset {
                self.scroll_offset = self.selected_index;
            }
            if self.selected_index >= self.scroll_offset + visible_rows {
                self.scroll_offset = self.selected_index.saturating_sub(visible_rows.saturating_sub(1));
            }
            if self.items.is_empty() {
                draw_text_trunc(
                    &mut buf,
                    w,
                    h,
                    &self.font,
                    FONT_BODY,
                    content_x + SPACE_LG,
                    text_baseline(list_top + SPACE_SM, ROW_H, FONT_BODY),
                    "(carpeta vacía)",
                    TEXT_MUTED,
                    false,
                    content_w.saturating_sub(SPACE_LG * 2),
                );
            } else {
                let mut yy = list_top;
                for i in self.scroll_offset..self.items.len().min(self.scroll_offset + visible_rows) {
                    if let Some(line) = self.items.get(i) {
                        let is_dir = self.is_dir_entry(i);
                        draw_row(&mut buf, content_x, content_w, yy, line, is_dir, i == self.selected_index, true);
                    }
                    yy += ROW_H;
                }
            }
        }

        // ── Preview panel (header con nombre + tipo + metadato en caché) ─
        fill_rect(&mut buf, w, h, preview_x, 0, preview_w, body_h, ELEVATED);
        fill_rect(&mut buf, w, h, preview_x, 0, preview_w, HEADER_H, SURFACE_HEADER);
        fill_rect(&mut buf, w, h, preview_x, HEADER_H.saturating_sub(BORDER_W), preview_w, BORDER_W, BORDER);
        fill_rect(&mut buf, w, h, preview_x, 0, BORDER_W, body_h, BORDER);

        let active_sel = self.active_selected();
        let preview_inner_w = preview_w.saturating_sub(SPACE_MD * 2);
        let preview_text_x = preview_x + SPACE_MD;

        if let Some(name) = self.raw_name(active_sel) {
            // Header: nombre (primario) + tipo/metadato desde caché (secundario)
            let kind_tag = if self.preview_is_dir { "CARPETA" } else { "ARCHIVO" };
            let tag_w = measure_text_w(&self.font, FONT_LABEL, true, kind_tag);
            let title_text = if self.preview_is_dir {
                format!("{}/", name)
            } else {
                name
            };
            let title_baseline = text_baseline(SPACE_SM, 22, FONT_BODY);
            draw_text_trunc(
                &mut buf,
                w,
                h,
                &self.font,
                FONT_BODY,
                preview_text_x,
                title_baseline,
                &title_text,
                if self.preview_is_dir { DIR_COLOR } else { TEXT },
                true,
                preview_inner_w.saturating_sub(tag_w + SPACE_SM),
            );
            if preview_inner_w > tag_w + SPACE_MD {
                draw_text(
                    &mut buf,
                    w,
                    h,
                    &self.font,
                    FONT_LABEL,
                    preview_x + preview_w.saturating_sub(SPACE_MD + tag_w),
                    title_baseline,
                    kind_tag,
                    if self.preview_is_dir { ACCENT } else { TEXT_MUTED },
                    true,
                );
            }

            // Metadato desde la caché existente (Wave 1 añadirá tamaño real aquí).
            let is_placeholder_msg = self.preview_lines.len() == 1
                && self.preview_lines.first().map(|l| l.starts_with('(')).unwrap_or(false);
            let meta_line = if self.preview_is_dir {
                if self.preview_lines.is_empty() {
                    "Sin acceso de lectura".to_string()
                } else if let Some(resolved) = self.preview_path.as_ref().and_then(|p| self.folder_sizes.get(p)) {
                    preview_dir_meta(resolved)
                } else if is_placeholder_msg {
                    "Carpeta vacía".to_string()
                } else {
                    "calculando tamaño…".to_string()
                }
            } else if self.preview_lines.is_empty() {
                "Sin vista previa disponible".to_string()
            } else if is_placeholder_msg {
                "Vista previa no disponible".to_string()
            } else {
                format!("{} líneas", self.preview_lines.len())
            };
            draw_text_trunc(
                &mut buf,
                w,
                h,
                &self.font,
                FONT_HINT,
                preview_text_x,
                text_baseline(HEADER_H.saturating_sub(24), 18, FONT_HINT),
                &meta_line,
                TEXT_MUTED,
                false,
                preview_inner_w,
            );

            let mut py = HEADER_H + SPACE_MD;
            if self.preview_lines.is_empty() {
                draw_text_trunc(
                    &mut buf,
                    w,
                    h,
                    &self.font,
                    FONT_STATUS,
                    preview_text_x,
                    text_baseline(py, PREVIEW_LINE_H, FONT_STATUS),
                    "(sin contenido disponible)",
                    TEXT_MUTED,
                    false,
                    preview_inner_w,
                );
            } else if is_placeholder_msg {
                draw_text_trunc(
                    &mut buf,
                    w,
                    h,
                    &self.font,
                    FONT_STATUS,
                    preview_text_x,
                    text_baseline(py, PREVIEW_LINE_H, FONT_STATUS),
                    &self.preview_lines[0],
                    TEXT_DIM,
                    false,
                    preview_inner_w,
                );
            } else {
                for (i, line) in self.preview_lines.iter().enumerate() {
                    if py + PREVIEW_LINE_H > body_h || i > 55 {
                        break;
                    }
                    let baseline = text_baseline(py, PREVIEW_LINE_H, FONT_HINT);
                    if self.preview_is_dir {
                        let is_sub_dir = line.starts_with("📁");
                        let clean = strip_leading_icon(line);
                        let glyph = if is_sub_dir { "▸" } else { "·" };
                        draw_text(
                            &mut buf,
                            w,
                            h,
                            &self.font,
                            FONT_HINT,
                            preview_text_x,
                            baseline,
                            glyph,
                            if is_sub_dir { DIR_COLOR } else { TEXT_MUTED },
                            false,
                        );
                        draw_text_trunc(
                            &mut buf,
                            w,
                            h,
                            &self.font,
                            FONT_HINT,
                            preview_text_x + SPACE_MD,
                            baseline,
                            clean,
                            if is_sub_dir { DIR_COLOR } else { TEXT_DIM },
                            false,
                            preview_inner_w.saturating_sub(SPACE_MD),
                        );
                    } else {
                        let display = format!("{:>3} │ {}", i + 1, line);
                        draw_text_trunc(
                            &mut buf,
                            w,
                            h,
                            &self.font,
                            FONT_HINT,
                            preview_text_x,
                            baseline,
                            &display,
                            TEXT_DIM,
                            false,
                            preview_inner_w,
                        );
                    }
                    py += PREVIEW_LINE_H;
                }
            }
        } else {
            draw_text_trunc(
                &mut buf,
                w,
                h,
                &self.font,
                FONT_LABEL,
                preview_text_x,
                text_baseline(SPACE_SM, 22, FONT_LABEL),
                "VISTA PREVIA",
                TEXT_MUTED,
                true,
                preview_inner_w,
            );
            draw_text_trunc(
                &mut buf,
                w,
                h,
                &self.font,
                FONT_STATUS,
                preview_text_x,
                text_baseline(HEADER_H + SPACE_MD, PREVIEW_LINE_H, FONT_STATUS),
                "(sin selección)",
                TEXT_MUTED,
                false,
                preview_inner_w,
            );
        }

        // ── Bottom status bar (estado actual separado de hints reales) ───
        let status_y = body_h;
        fill_rect(&mut buf, w, h, 0, status_y, w, STATUS_BAR_H, ELEVATED);
        fill_rect(&mut buf, w, h, 0, status_y, w, BORDER_W, BORDER);

        let status_baseline = text_baseline(status_y, STATUS_BAR_H, FONT_STATUS);
        let pos_info = if active_count == 0 {
            "0 items".to_string()
        } else {
            format!("{}/{}", active_sel + 1, active_count)
        };
        let state_text = if self.dual_enabled {
            let pane_tag = if self.active_is_right { "DER" } else { "IZQ" };
            format!("{}  ·  {}  ·  {}", pane_tag, display_path, pos_info)
        } else {
            format!("{}  ·  {}", display_path, pos_info)
        };
        let hints_text = if self.dual_enabled {
            "j/k mover · h subir · l/Enter abrir · Tab panel · s sync · r recargar · d simple · q salir"
        } else {
            "j/k mover · h subir · l/Enter abrir · r recargar · d dual · q salir"
        };
        let hints_w = measure_text_w(&self.font, FONT_STATUS, false, hints_text);
        let hints_reserve = hints_w.min(w / 2);
        let state_max_w = w.saturating_sub(SPACE_MD * 3 + hints_reserve);

        draw_text_trunc(
            &mut buf,
            w,
            h,
            &self.font,
            FONT_STATUS,
            SPACE_MD,
            status_baseline,
            &state_text,
            TEXT,
            false,
            state_max_w,
        );
        if w > hints_w + SPACE_MD * 3 {
            let hints_x = w.saturating_sub(SPACE_MD + hints_w);
            fill_rect(
                &mut buf,
                w,
                h,
                hints_x.saturating_sub(SPACE_MD),
                status_y + SPACE_SM,
                BORDER_W,
                STATUS_BAR_H.saturating_sub(SPACE_LG),
                BORDER,
            );
            draw_text_trunc(
                &mut buf,
                w,
                h,
                &self.font,
                FONT_STATUS,
                hints_x,
                status_baseline,
                hints_text,
                TEXT_DIM,
                false,
                hints_w,
            );
        }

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

fn layout_metrics(w: usize) -> (usize, usize, usize, usize) {
    let sidebar_w = ((w as f32) * SIDEBAR_RATIO).max(SIDEBAR_MIN_W) as usize;
    let preview_w = ((w as f32) * PREVIEW_RATIO) as usize;
    let content_x = sidebar_w;
    let content_w = w.saturating_sub(sidebar_w + preview_w);
    (sidebar_w, preview_w, content_x, content_w)
}

fn text_baseline(top: usize, height: usize, px: f32) -> usize {
    let cap_h = (px * 0.72) as usize;
    top + (height.saturating_add(cap_h)) / 2
}

fn strip_leading_icon(label: &str) -> &str {
    let trimmed = label.trim_start();
    if let Some((first, rest)) = trimmed.split_once(' ') {
        let is_icon = !first.is_empty()
            && !first
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
        if is_icon {
            return rest.trim_start();
        }
    }
    trimmed
}

fn format_display_path(path: &std::path::Path, home: &std::path::Path) -> String {
    let path_str = path.to_string_lossy().to_string();
    let home_str = home.to_string_lossy().to_string();
    let compact = if !home_str.is_empty() && path_str.starts_with(&home_str) {
        path_str.replacen(&home_str, "~", 1)
    } else {
        path_str
    };
    if compact == "~" || compact == "/" {
        compact
    } else {
        compact.replace('/', " / ")
    }
}

fn measure_text_w(font: &FontArc, px: f32, bold: bool, text: &str) -> usize {
    let scale = PxScale::from(px * if bold { 1.05 } else { 1.0 });
    let scaled = font.as_scaled(scale);
    let mut cx = 0usize;
    for ch in text.chars() {
        let gid = font.glyph_id(ch);
        if gid.0 == 0 {
            cx += (px * 0.55) as usize;
        } else {
            cx += scaled.h_advance(gid) as usize;
        }
    }
    cx
}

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
        let (sidebar_w, _preview_w, content_x, content_w) = layout_metrics(self.width as usize);
        let list_top = if self.dual_enabled {
            HEADER_H + DUAL_LABEL_H
        } else {
            HEADER_H + SPACE_XS
        };
        let body_h = (self.height as usize).saturating_sub(STATUS_BAR_H);
        if sx < sidebar_w || sx >= content_x + content_w || sy < list_top || sy >= body_h {
            return;
        }
        let row = (sy - list_top) / ROW_H;
        if self.dual_enabled {
            let left_w = ((content_w as f32 * self.split_ratio) as usize).max(DUAL_PANE_MIN_W);
            let right_x = content_x + left_w + DUAL_DIVIDER_W;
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

    // ── Wave 1: budgeted folder sizes + chooser helpers ──────────────────

    fn tmp_tree(tag: &str) -> PathBuf {
        let root = std::env::temp_dir()
            .join(format!("swal-files-sizes-test-{}-{}", std::process::id(), tag));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("sub/deep")).unwrap();
        std::fs::create_dir_all(root.join("empty")).unwrap();
        std::fs::write(root.join("a.txt"), vec![b'a'; 100]).unwrap();
        std::fs::write(root.join("sub/b.txt"), vec![b'b'; 23]).unwrap();
        std::fs::write(root.join("sub/deep/c.txt"), vec![b'c'; 7]).unwrap();
        root
    }

    #[test]
    fn folder_size_walk_is_chunked_and_caches_result() {
        let root = tmp_tree("chunked");
        let mut worker = FolderSizeWorker::new();

        // First enqueue: job queued, no cached value yet (row shows `--`).
        assert_eq!(worker.enqueue(&root), None);
        assert!(worker.has_pending());
        assert!(worker.get(&root).is_none());

        // One tiny slice must not complete the walk, but must progress it.
        let done = worker.step(1);
        assert!(done.is_empty(), "1-entry slice completed a multi-entry tree");
        assert!(worker.get(&root).is_none());
        assert!(worker.has_pending());

        // Drain in small slices (the pump does this between dispatches).
        let mut completed: Vec<PathBuf> = Vec::new();
        while worker.has_pending() {
            completed.extend(worker.step(2));
        }
        assert_eq!(completed, vec![root.clone()]);

        // a.txt(100) + b.txt(23) + c.txt(7) = 130 bytes;
        // entries: a.txt, sub, b.txt, deep, c.txt, empty = 6.
        let size = worker.get(&root).expect("resolved size cached").clone();
        assert_eq!(size.bytes, 130);
        assert_eq!(size.count, 6);
        assert!(size.mtime.is_some());

        // Fresh cache: re-enqueue returns the value without re-queueing.
        assert_eq!(worker.enqueue(&root), Some(size));
        assert!(!worker.has_pending());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn folder_size_step_respects_budget_on_flat_directory() {
        let root = std::env::temp_dir()
            .join(format!("swal-files-sizes-test-{}-flat", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        for i in 0..250 {
            std::fs::write(root.join(format!("f{:03}.txt", i)), b"x").unwrap();
        }

        let mut worker = FolderSizeWorker::new();
        assert_eq!(worker.enqueue(&root), None);
        // 200-entry slice over 250 files: progress, no completion.
        assert!(worker.step(200).is_empty());
        assert!(worker.get(&root).is_none());
        assert!(worker.has_pending());
        // Remainder completes it.
        assert_eq!(worker.step(SIZE_STEP_BUDGET), vec![root.clone()]);
        let size = worker.get(&root).unwrap();
        assert_eq!(size.bytes, 250);
        assert_eq!(size.count, 250);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn folder_size_enqueue_ignores_files_and_handles_empty_dir() {
        let root = tmp_tree("edge");
        let mut worker = FolderSizeWorker::new();

        // A file is never queued as a folder-size job.
        assert_eq!(worker.enqueue(&root.join("a.txt")), None);
        assert!(!worker.has_pending());

        // Empty dir resolves immediately-ish (one drain loop) to 0/0.
        let empty = root.join("empty");
        assert_eq!(worker.enqueue(&empty), None);
        while worker.has_pending() {
            worker.step(10);
        }
        let size = worker.get(&empty).expect("empty dir resolved");
        assert_eq!((size.bytes, size.count), (0, 0));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn folder_size_priority_moves_pending_job_to_front() {
        let root = tmp_tree("priority");
        let other = tmp_tree("priority-other");
        let mut worker = FolderSizeWorker::new();
        assert_eq!(worker.enqueue(&root), None);
        assert_eq!(worker.enqueue(&other), None);
        assert_eq!(worker.enqueue_priority(&other), None);
        // Draining one-entry slices must finish `other` (now front) first.
        let mut completed: Vec<PathBuf> = Vec::new();
        while worker.has_pending() {
            completed.extend(worker.step(1));
        }
        assert_eq!(completed.first(), Some(&other), "prioritized job finishes first: {:?}", completed);

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&other);
    }

    #[test]
    fn replace_line_dir_size_and_preview_title_format() {
        let base = std::env::temp_dir().join("swal-files-test-home");
        let mut lines = vec![
            "[D] Fotos  --".to_string(),
            "[F] notas.txt  12 B".to_string(),
            "[D] Videos  --".to_string(),
        ];
        replace_line_dir_size(&mut lines, &base, &base.join("Fotos"), "1.5 GB");
        replace_line_dir_size(&mut lines, &base, &base.join("Videos"), "110.0 GB");
        assert_eq!(lines[0], "[D] Fotos  1.5 GB");
        assert_eq!(lines[1], "[F] notas.txt  12 B", "file rows untouched");
        assert_eq!(lines[2], "[D] Videos  110.0 GB");

        let size = FolderSize { bytes: 130, count: 6, mtime: None };
        assert_eq!(preview_dir_meta(&size), "130 B · 6 ítems");
    }
}
