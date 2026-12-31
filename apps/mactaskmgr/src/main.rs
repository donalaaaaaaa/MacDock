#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! MacTaskMgr — Standalone on-demand Crystal Liquid Glass Windows 11 Task Manager.
//! Zero resident overhead when closed; shares `macdock-glass`, `macdock-ipc`, and `macdock-telemetry`.

use std::cell::RefCell;
use std::time::{Duration, Instant};

use macdock_glass::display::Display;
use macdock_glass::gpu::{GlassSurface, PlateParams, SharedBackdrop};
use macdock_glass::text::DirectWriteCache;
use macdock_glass::virtual_list::VirtualViewport;
use macdock_glass::wallpaper;
use macdock_ipc::pipe::{pipe_path, try_send, IpcCommand, PipeServer};
use macdock_telemetry::control::{
    is_elevated, launch_stock_taskmgr, open_process_location, query_process_path, relaunch_elevated,
    set_efficiency_mode, terminate_process, ActionResult,
};
use macdock_telemetry::gpu::{GpuSampler, GpuTelemetry};
use macdock_telemetry::process::{ProcessEntry, SystemSampler, SystemSummary};
use macdock_telemetry::services::{list_services, start_service, stop_service, ServiceEntry, ServiceState};
use macdock_telemetry::startup::{list_startup_items, set_startup_enabled, StartupItem, StartupScope};
use macdock_telemetry::HistoryRing;

use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND};
use windows::Win32::Graphics::Gdi::ScreenToClient;
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, ReleaseCapture, SetCapture, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT, VK_CONTROL,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetClientRect, GetMessageW, GetWindowRect,
    IsZoomed, LoadCursorW, PostMessageW, PostQuitMessage, RegisterClassW, SetForegroundWindow, SetTimer, ShowWindow,
    TranslateMessage, HMENU, HTBOTTOM, HTBOTTOMLEFT, HTBOTTOMRIGHT, HTCAPTION, HTCLIENT, HTLEFT, HTRIGHT, HTTOP,
    HTTOPLEFT, HTTOPRIGHT, IDC_ARROW, MSG, SW_MAXIMIZE, SW_MINIMIZE, SW_RESTORE, SW_SHOW, WM_APP, WM_CHAR, WM_CLOSE,
    WM_DESTROY, WM_DPICHANGED, WM_EXITSIZEMOVE, WM_GETMINMAXINFO, WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOVE,
    WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NCHITTEST, WM_SIZE, WM_TIMER, WNDCLASSW, WS_CLIPCHILDREN,
    WS_EX_NOREDIRECTIONBITMAP, WS_MAXIMIZEBOX, WS_MINIMIZEBOX, WS_POPUP, WS_SYSMENU, WS_THICKFRAME,
};

const TIMER_TELEMETRY: usize = 1;
const WM_IPC_ACTIVATE: u32 = WM_APP + 1;
const WM_MOUSELEAVE: u32 = 0x02A3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Tab {
    Processes,
    Performance,
    Startup,
    Services,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SortCol {
    Name,
    Pid,
    Cpu,
    Memory,
    Io,
    Threads,
}

#[derive(Clone, Copy, Default)]
struct RectF {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

impl RectF {
    fn contains(self, px: f32, py: f32) -> bool {
        px >= self.x && px <= self.x + self.w && py >= self.y && py <= self.y + self.h
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HitId {
    Tab(Tab),
    WinMin,
    WinMax,
    WinClose,
    Sort(SortCol),
    Kpi(usize),
    SearchBox,
    ClearSearch,
    ActKill,
    ActEco,
    ActLocate,
    ActToggleStartup,
    ActStartSvc,
    ActStopSvc,
    ActElevate,
    ActStockTaskMgr,
}

struct TaskMgrApp {
    hwnd: HWND,
    surface: GlassSurface,
    backdrop: Option<SharedBackdrop>,
    backdrop_monitor: isize,
    dark_mode: bool,
    dpi: f32,
    width: u32,
    height: u32,

    text: DirectWriteCache,
    elevated: bool,
    tab: Tab,
    sort_col: SortCol,
    sort_desc: bool,
    search: String,
    search_focused: bool,

    sampler: SystemSampler,
    gpu_sampler: GpuSampler,
    summary: SystemSummary,
    gpu_info: GpuTelemetry,
    processes: Vec<ProcessEntry>,
    filtered_procs: Vec<usize>,
    startup_items: Vec<StartupItem>,
    filtered_startup: Vec<usize>,
    services: Vec<ServiceEntry>,
    filtered_services: Vec<usize>,

    cpu_hist: HistoryRing,
    ram_hist: HistoryRing,
    gpu_hist: HistoryRing,
    io_hist: HistoryRing,

    viewport: VirtualViewport,
    selected_pid: Option<u32>,
    selected_pid_path: Option<(u32, Option<String>)>,
    selected_startup: Option<String>,
    selected_service: Option<String>,
    hover_row: Option<usize>,
    hover_hit: Option<HitId>,
    tracking_mouse: bool,

    // Interactive scrollbar drag state
    scrollbar_track: RectF,
    scrollbar_thumb: RectF,
    scrollbar_dragging: bool,
    scrollbar_drag_offset: f32,

    table_rect: RectF,
    hit_spots: Vec<(HitId, RectF)>,
    status_msg: Option<(String, bool, Instant)>, // (text, is_error, at)
    _ipc_server: Option<PipeServer>,
}

thread_local! {
    static APP: RefCell<Option<TaskMgrApp>> = const { RefCell::new(None) };
}

fn format_bytes_mb(b: u64) -> String {
    let mb = b as f64 / (1024.0 * 1024.0);
    if mb >= 1024.0 {
        format!("{:.2} GB", mb / 1024.0)
    } else if mb >= 100.0 {
        format!("{:.0} MB", mb)
    } else if mb >= 10.0 {
        format!("{:.1} MB", mb)
    } else {
        format!("{:.2} MB", mb)
    }
}

fn format_bytes_gb(b: u64) -> String {
    format!("{:.1} GB", b as f64 / (1024.0 * 1024.0 * 1024.0))
}

fn format_rate(bps: u64) -> String {
    if bps == 0 {
        "0 KB/s".to_string()
    } else if bps >= 1024 * 1024 {
        format!("{:.1} MB/s", bps as f64 / (1024.0 * 1024.0))
    } else {
        format!("{:.0} KB/s", (bps as f64 / 1024.0).max(1.0))
    }
}

fn format_uptime(secs: u64) -> String {
    let d = secs / 86400;
    let h = (secs % 86400) / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    if d > 0 {
        format!("{d}天 {h:02}:{m:02}:{s:02}")
    } else {
        format!("{h:02}:{m:02}:{s:02}")
    }
}

fn truncate_str(s: &str, max_chars: usize) -> String {
    let mut chars = s.chars();
    let collected: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{collected}…")
    } else {
        collected
    }
}

impl TaskMgrApp {
    fn new(hwnd: HWND, smoke_only: bool) -> windows::core::Result<Self> {
        let disp = Display::from_hwnd(hwnd);
        let dpi = disp.scale;
        let mut rc = RECT::default();
        unsafe {
            let _ = GetClientRect(hwnd, &mut rc);
        }
        let w = (rc.right - rc.left).max(1) as u32;
        let h = (rc.bottom - rc.top).max(1) as u32;

        let mut surface = GlassSurface::attach_hwnd(hwnd)?;
        surface.resize(w, h)?;

        let ipc_server = if smoke_only {
            None
        } else {
            let raw_hwnd = hwnd.0 as isize;
            Some(PipeServer::start(pipe_path("MacTaskMgr"), move |cmd| match cmd {
                IpcCommand::Activate | IpcCommand::Ping => unsafe {
                    let _ = PostMessageW(HWND(raw_hwnd as *mut _), WM_IPC_ACTIVATE, WPARAM(0), LPARAM(0));
                },
                IpcCommand::Shutdown => unsafe {
                    let _ = PostMessageW(HWND(raw_hwnd as *mut _), WM_CLOSE, WPARAM(0), LPARAM(0));
                },
                _ => {}
            }))
        };

        let mut app = Self {
            hwnd,
            surface,
            backdrop: None,
            backdrop_monitor: 0,
            dark_mode: true,
            dpi,
            width: w,
            height: h,
            text: DirectWriteCache::with_capacity(512),
            elevated: is_elevated(),
            tab: Tab::Processes,
            sort_col: SortCol::Cpu,
            sort_desc: true,
            search: String::new(),
            search_focused: false,
            sampler: SystemSampler::new(),
            gpu_sampler: GpuSampler::new(),
            summary: SystemSummary::default(),
            gpu_info: GpuTelemetry::default(),
            processes: Vec::new(),
            filtered_procs: Vec::new(),
            startup_items: Vec::new(),
            filtered_startup: Vec::new(),
            services: Vec::new(),
            filtered_services: Vec::new(),
            cpu_hist: HistoryRing::new(60),
            ram_hist: HistoryRing::new(60),
            gpu_hist: HistoryRing::new(60),
            io_hist: HistoryRing::new(60),
            viewport: VirtualViewport::new(0, 32.0 * dpi, 400.0),
            selected_pid: None,
            selected_pid_path: None,
            selected_startup: None,
            selected_service: None,
            hover_row: None,
            hover_hit: None,
            tracking_mouse: false,
            scrollbar_track: RectF::default(),
            scrollbar_thumb: RectF::default(),
            scrollbar_dragging: false,
            scrollbar_drag_offset: 0.0,
            table_rect: RectF::default(),
            hit_spots: Vec::new(),
            status_msg: None,
            _ipc_server: ipc_server,
        };
        app.refresh_wallpaper_backdrop(true);
        app.sample_telemetry();
        // Seed initial RAM/GPU sparkline history to current steady value so first frame has no artificial cliff
        let ram_init = app.summary.ram_pct;
        let gpu_init = app.gpu_info.vram_pct;
        for _ in 0..59 {
            app.ram_hist.push(ram_init);
            app.gpu_hist.push(gpu_init);
        }
        app.startup_items = list_startup_items();
        app.services = list_services();
        app.rebuild_filters();
        Ok(app)
    }

    /// Capture clean blurred desktop wallpaper ONCE per monitor (never self-captures MacTaskMgr!),
    /// enabling silky 60fps real-time Liquid Glass optical refraction as the user drags the window.
    fn refresh_wallpaper_backdrop(&mut self, force: bool) {
        let mut wr = RECT::default();
        if unsafe { GetWindowRect(self.hwnd, &mut wr) }.is_ok() {
            self.surface.set_origin(wr.left, wr.top);
        }
        let disp = Display::from_hwnd(self.hwnd);
        self.dpi = disp.scale;
        let mon_id = disp.id.0 as isize;
        if !force && self.backdrop.is_some() && self.backdrop_monitor == mon_id {
            return;
        }
        self.backdrop_monitor = mon_id;
        let mut strip = wallpaper::capture_bottom_band(disp.rect, disp.height_px() as u32);
        let blur_r = (11.0 * self.dpi).round().max(8.0) as usize;
        wallpaper::blur_pixmap_separable(&mut strip.pixmap, blur_r);
        self.dark_mode = strip.is_dark();
        self.backdrop = SharedBackdrop::upload(&strip).ok();
    }

    fn sync_window_origin(&mut self) {
        let mut wr = RECT::default();
        if unsafe { GetWindowRect(self.hwnd, &mut wr) }.is_ok() {
            self.surface.set_origin(wr.left, wr.top);
        }
    }

    fn sample_telemetry(&mut self) {
        let (sum, procs) = self.sampler.sample();
        self.summary = sum;
        self.processes = procs;
        self.gpu_info = self.gpu_sampler.sample();

        self.cpu_hist.push(self.summary.cpu_pct);
        self.ram_hist.push(self.summary.ram_pct);
        self.gpu_hist.push(self.gpu_info.vram_pct);
        self.io_hist
            .push(self.summary.total_io_bytes_per_sec as f32 / (1024.0 * 1024.0));

        self.rebuild_filters();
    }

    fn rebuild_filters(&mut self) {
        let q = self.search.trim().to_ascii_lowercase();

        self.filtered_procs.clear();
        for (i, p) in self.processes.iter().enumerate() {
            if q.is_empty()
                || p.name.to_ascii_lowercase().contains(&q)
                || p.pid.to_string().contains(&q)
            {
                self.filtered_procs.push(i);
            }
        }
        let col = self.sort_col;
        let desc = self.sort_desc;
        let procs = &self.processes;
        self.filtered_procs.sort_by(|&a, &b| {
            let pa = &procs[a];
            let pb = &procs[b];
            let ord = match col {
                SortCol::Name => pa.name.to_ascii_lowercase().cmp(&pb.name.to_ascii_lowercase()),
                SortCol::Pid => pa.pid.cmp(&pb.pid),
                SortCol::Cpu => pa
                    .cpu_pct
                    .partial_cmp(&pb.cpu_pct)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| pa.working_set_bytes.cmp(&pb.working_set_bytes)),
                SortCol::Memory => pa.working_set_bytes.cmp(&pb.working_set_bytes),
                SortCol::Io => pa.io_bytes_per_sec.cmp(&pb.io_bytes_per_sec),
                SortCol::Threads => pa.threads.cmp(&pb.threads),
            };
            let ord = if desc { ord.reverse() } else { ord };
            ord.then_with(|| pa.pid.cmp(&pb.pid))
        });

        self.filtered_startup.clear();
        for (i, s) in self.startup_items.iter().enumerate() {
            if q.is_empty()
                || s.name.to_ascii_lowercase().contains(&q)
                || s.command.to_ascii_lowercase().contains(&q)
            {
                self.filtered_startup.push(i);
            }
        }

        self.filtered_services.clear();
        for (i, s) in self.services.iter().enumerate() {
            if q.is_empty()
                || s.name.to_ascii_lowercase().contains(&q)
                || s.display_name.to_ascii_lowercase().contains(&q)
            {
                self.filtered_services.push(i);
            }
        }

        let count = match self.tab {
            Tab::Processes => self.filtered_procs.len(),
            Tab::Startup => self.filtered_startup.len(),
            Tab::Services => self.filtered_services.len(),
            Tab::Performance => 0,
        };
        self.viewport.total_rows = count;
        self.viewport.set_scroll(self.viewport.scroll_y);
    }

    fn select_pid(&mut self, pid: u32) {
        self.selected_pid = Some(pid);
        let need_query = self.selected_pid_path.as_ref().map(|(p, _)| *p != pid).unwrap_or(true);
        if need_query {
            self.selected_pid_path = Some((pid, query_process_path(pid)));
        }
    }

    fn set_status(&mut self, msg: impl Into<String>, is_error: bool) {
        self.status_msg = Some((msg.into(), is_error, Instant::now()));
    }

    fn ink(&self) -> [u8; 3] {
        if self.dark_mode { [248, 250, 255] } else { [16, 20, 28] }
    }

    fn muted(&self) -> [u8; 3] {
        if self.dark_mode { [176, 186, 208] } else { [74, 84, 102] }
    }

    fn subtle_fill(&self, alpha: f32) -> [f32; 4] {
        if self.dark_mode {
            [1.0, 1.0, 1.0, alpha]
        } else {
            [0.05, 0.08, 0.14, alpha]
        }
    }

    fn card_fill(&self, alpha: f32) -> [f32; 4] {
        if self.dark_mode {
            [0.08, 0.10, 0.15, alpha]
        } else {
            [1.0, 1.0, 1.0, alpha]
        }
    }

    fn draw_text(&mut self, s: &str, px: u32, weight: i32, x: f32, y: f32, rgb: [u8; 3], alpha: f32) -> f32 {
        if let Some(m) = self.text.get_or_rasterize(s, px, weight) {
            self.surface.push_text_ct(&m, x, y, rgb, alpha);
            m.w as f32
        } else {
            0.0
        }
    }

    fn draw_text_right(&mut self, s: &str, px: u32, weight: i32, right_x: f32, y: f32, rgb: [u8; 3], alpha: f32) {
        if let Some(m) = self.text.get_or_rasterize(s, px, weight) {
            self.surface.push_text_ct(&m, right_x - m.w as f32, y, rgb, alpha);
        }
    }

    fn draw_icon(&mut self, glyph: &str, px: u32, x: f32, y: f32, rgb: [u8; 3], alpha: f32) -> f32 {
        if let Some(m) = self.text.get_fluent_icon(glyph, px) {
            self.surface.push_text_ct(&m, x, y, rgb, alpha);
            m.w as f32
        } else {
            0.0
        }
    }

    fn draw_icon_centered(&mut self, glyph: &str, px: u32, r: RectF, rgb: [u8; 3], alpha: f32) {
        if let Some(m) = self.text.get_fluent_icon(glyph, px) {
            self.surface.push_text_ct(
                &m,
                r.x + (r.w - m.w as f32) * 0.5,
                r.y + (r.h - m.h as f32) * 0.5,
                rgb,
                alpha,
            );
        }
    }

    fn render(&mut self) {
        let dpi = self.dpi;
        let w = self.width as f32;
        let h = self.height as f32;
        if w < 16.0 || h < 16.0 {
            return;
        }

        if self
            .status_msg
            .as_ref()
            .is_some_and(|(_, _, at)| at.elapsed() >= Duration::from_secs(4))
        {
            self.status_msg = None;
        }

        self.hit_spots.clear();
        self.surface.begin_frame();

        let (wx, wy) = self.surface.origin();
        let (bd_xform, has_bd) = match self.backdrop.as_ref() {
            Some(b) => (b.xform_for_window(wx, wy), 1.0),
            None => ([0.0, 0.0, 1.0, 1.0], 0.0),
        };
        let plate = PlateParams {
            win_size: [w, h],
            plate_pos: [0.0, 0.0],
            plate_size: [w, h],
            plate_radius: 12.0 * dpi,
            dpi,
            tint_rgba: if self.dark_mode {
                [0.05, 0.07, 0.12, 0.58]
            } else {
                [0.97, 0.98, 1.0, 0.60]
            },
            lens_pos: [w * 0.5, 0.0],
            lens_power: 0.0,
            plate_alpha: 1.0,
            bd_xform,
            has_backdrop: has_bd,
            dark_mode: if self.dark_mode { 1.0 } else { 0.0 },
            frost_strength: 0.36,
            bevel_scale: 0.85,
            shadow_scale: 0.0,
            shadow_alpha: 0.0,
            _plate_pad: [0.0, 0.0],
        };

        let ink = self.ink();
        let muted = self.muted();
        let pad = (16.0 * dpi).round();
        let title_h = (52.0 * dpi).round();
        let kpi_h = (68.0 * dpi).round();
        let inspector_h = if self.tab == Tab::Processes { (28.0 * dpi).round() } else { 0.0 };
        let footer_h = (48.0 * dpi).round();

        let font_xs = (10.5 * dpi).round() as u32;
        let font_sm = (11.5 * dpi).round() as u32;
        let font_md = (12.5 * dpi).round() as u32;
        let font_lg = (14.5 * dpi).round() as u32;
        let font_kpi = (18.5 * dpi).round() as u32;
        let ico_sm = (12.5 * dpi).round() as u32;
        let ico_md = (14.0 * dpi).round() as u32;

        // Subtle inner top header glass band
        self.surface.push_rrect(
            1.0,
            1.0,
            w - 2.0,
            title_h - 1.0,
            11.0 * dpi,
            self.card_fill(if self.dark_mode { 0.34 } else { 0.42 }),
            0.0,
            0.0,
        );
        self.surface
            .push_rrect(pad, title_h, w - pad * 2.0, 1.0, 0.0, self.subtle_fill(0.11), 0.0, 0.0);

        // ---- 1. Titlebar: App Icon Badge + Title + Role Pill + Segmented Tabs + Search + Window Controls
        let badge_sz = (28.0 * dpi).round();
        let badge_r = RectF {
            x: pad,
            y: ((title_h - badge_sz) * 0.5).round(),
            w: badge_sz,
            h: badge_sz,
        };
        self.surface.push_rrect(
            badge_r.x,
            badge_r.y,
            badge_r.w,
            badge_r.h,
            8.0 * dpi,
            [0.16, 0.56, 0.98, 0.90],
            1.0,
            0.35,
        );
        self.draw_icon_centered("\u{E9D9}", ico_md, badge_r, [255, 255, 255], 1.0);

        let title_x = badge_r.x + badge_r.w + (9.0 * dpi).round();
        let tw = self.draw_text("MacTaskMgr", font_lg, 600, title_x, ((title_h - 18.0 * dpi) * 0.5).round(), ink, 1.0);

        // Elevation badge pill
        let mut cursor_x = title_x + tw + (8.0 * dpi).round();
        if self.elevated {
            let pw = (50.0 * dpi).round();
            let ph = (19.0 * dpi).round();
            let pr = RectF { x: cursor_x, y: ((title_h - ph) * 0.5).round(), w: pw, h: ph };
            self.surface.push_rrect(pr.x, pr.y, pr.w, pr.h, ph * 0.5, [0.14, 0.72, 0.46, 0.28], 1.0, 0.28);
            if let Some(m) = self.text.get_or_rasterize("管理员", font_xs, 600) {
                self.surface.push_text_ct(
                    &m,
                    pr.x + (pr.w - m.w as f32) * 0.5,
                    pr.y + (pr.h - m.h as f32) * 0.5,
                    [96, 232, 162],
                    1.0,
                );
            }
            cursor_x += pw + (12.0 * dpi).round();
        } else {
            cursor_x += (12.0 * dpi).round();
        }

        // Segmented Liquid Glass Tab Pill Container
        let tabs = [
            (Tab::Processes, "\u{E71D}", "进程"),
            (Tab::Performance, "\u{E9D9}", "性能"),
            (Tab::Startup, "\u{E7E8}", "启动"),
            (Tab::Services, "\u{E713}", "服务"),
        ];
        let seg_pad = (3.0 * dpi).round();
        let tab_w = (72.0 * dpi).round();
        let tab_h = (28.0 * dpi).round();
        let seg_w = tab_w * tabs.len() as f32 + seg_pad * 2.0 + (3.0 * dpi).round() * (tabs.len() as f32 - 1.0);
        let seg_h = tab_h + seg_pad * 2.0;
        let seg_y = ((title_h - seg_h) * 0.5).round();
        self.surface.push_rrect(
            cursor_x,
            seg_y,
            seg_w,
            seg_h,
            10.0 * dpi,
            self.subtle_fill(if self.dark_mode { 0.08 } else { 0.07 }),
            1.0,
            0.14,
        );

        let mut tx = cursor_x + seg_pad;
        for (t, icon, label) in tabs {
            let r = RectF {
                x: tx,
                y: seg_y + seg_pad,
                w: tab_w,
                h: tab_h,
            };
            let active = self.tab == t;
            let hovered = self.hover_hit == Some(HitId::Tab(t));
            if active {
                self.surface.push_rrect(
                    r.x,
                    r.y,
                    r.w,
                    r.h,
                    8.0 * dpi,
                    [0.18, 0.56, 0.98, 0.92],
                    1.0,
                    0.32,
                );
            } else if hovered {
                self.surface
                    .push_rrect(r.x, r.y, r.w, r.h, 8.0 * dpi, self.subtle_fill(0.12), 0.0, 0.0);
            }
            let col = if active { [255, 255, 255] } else { ink };
            let ix = r.x + (12.0 * dpi).round();
            let iy = r.y + ((r.h - ico_sm as f32) * 0.5).round();
            let iw = self.draw_icon(icon, ico_sm, ix, iy, col, if active { 1.0 } else { 0.85 });
            if let Some(m) = self.text.get_or_rasterize(label, font_md, if active { 600 } else { 500 }) {
                self.surface.push_text_ct(
                    &m,
                    ix + iw + (6.0 * dpi).round(),
                    r.y + (r.h - m.h as f32) * 0.5,
                    col,
                    1.0,
                );
            }
            self.hit_spots.push((HitId::Tab(t), r));
            tx += tab_w + (3.0 * dpi).round();
        }
        let tabs_end_x = cursor_x + seg_w;

        // Window Controls (Segoe Fluent Icons)
        let btn_w = (34.0 * dpi).round();
        let btn_h = (28.0 * dpi).round();
        let btn_y = ((title_h - btn_h) * 0.5).round();
        let is_max = unsafe { IsZoomed(self.hwnd).as_bool() };
        let mut bx = w - pad - btn_w;
        for (id, glyph, danger) in [
            (HitId::WinClose, "\u{E8BB}", true),
            (HitId::WinMax, if is_max { "\u{E923}" } else { "\u{E922}" }, false),
            (HitId::WinMin, "\u{E921}", false),
        ] {
            let r = RectF { x: bx, y: btn_y, w: btn_w, h: btn_h };
            let hov = self.hover_hit == Some(id);
            let bg = if hov && danger {
                [0.88, 0.22, 0.28, 0.92]
            } else if hov {
                self.subtle_fill(0.16)
            } else {
                [0.0, 0.0, 0.0, 0.0]
            };
            self.surface.push_rrect(r.x, r.y, r.w, r.h, 8.0 * dpi, bg, 0.0, 0.0);
            let col = if hov && danger { [255, 255, 255] } else { ink };
            self.draw_icon_centered(glyph, (11.5 * dpi).round() as u32, r, col, 0.95);
            self.hit_spots.push((id, r));
            bx -= btn_w + (4.0 * dpi).round();
        }

        // Interactive Glass Search Pill (between tabs and window buttons)
        let avail_search = bx + btn_w - tabs_end_x - (24.0 * dpi).round();
        let search_w = (230.0 * dpi).min(avail_search).round();
        if search_w >= 110.0 * dpi {
            let sr = RectF {
                x: bx + btn_w - search_w - (10.0 * dpi).round(),
                y: ((title_h - (30.0 * dpi).round()) * 0.5).round(),
                w: search_w,
                h: (30.0 * dpi).round(),
            };
            let focused = self.search_focused || !self.search.is_empty();
            let sbg = self.card_fill(if self.dark_mode { 0.48 } else { 0.65 });
            self.surface.push_rrect(
                sr.x,
                sr.y,
                sr.w,
                sr.h,
                15.0 * dpi,
                sbg,
                if focused { 1.4 } else { 1.0 },
                if focused { 0.45 } else { 0.16 },
            );
            let ico_x = sr.x + (11.0 * dpi).round();
            let ico_y = sr.y + ((sr.h - ico_sm as f32) * 0.5).round();
            let iw = self.draw_icon("\u{E721}", ico_sm, ico_x, ico_y, muted, 0.9);
            let (s_txt, s_col) = if self.search.is_empty() {
                ("搜索名称或 PID (Ctrl+F)".to_string(), muted)
            } else {
                (truncate_str(&self.search, 18), ink)
            };
            if let Some(m) = self.text.get_or_rasterize(&s_txt, font_sm, 400) {
                self.surface.push_text_ct(
                    &m,
                    ico_x + iw + (7.0 * dpi).round(),
                    sr.y + (sr.h - m.h as f32) * 0.5,
                    s_col,
                    1.0,
                );
            }
            self.hit_spots.push((HitId::SearchBox, sr));
            if !self.search.is_empty() {
                let clr = RectF {
                    x: sr.x + sr.w - (26.0 * dpi).round(),
                    y: sr.y,
                    w: (24.0 * dpi).round(),
                    h: sr.h,
                };
                self.draw_icon_centered("\u{E711}", (10.0 * dpi).round() as u32, clr, muted, 0.95);
                self.hit_spots.push((HitId::ClearSearch, clr));
            }
        }

        // ---- 2. Elevated 4-KPI Summary Cards (with Fluent Icons, Live Values, Sparklines & Progress Bars)
        let kpi_y = title_h + (10.0 * dpi).round();
        let kpi_gap = (10.0 * dpi).round();
        let kpi_w = ((w - pad * 2.0 - kpi_gap * 3.0) / 4.0).floor();
        let io_max = self.io_hist.max_val(10.0);
        let kpi_cards = [
            (
                "\u{E950}",
                "CPU 负载",
                format!("{:.1}%", self.summary.cpu_pct),
                format!("{} 核 · {} 进程", self.summary.logical_cores, self.summary.process_count),
                (self.summary.cpu_pct / 100.0).clamp(0.0, 1.0),
                [0.24, 0.72, 1.0, 1.0],
                [0.24, 0.72, 1.0, 0.22],
                [88, 198, 255],
                self.cpu_hist.as_slice().to_vec(),
                100.0f32,
            ),
            (
                "\u{E964}",
                "物理内存",
                format!("{:.0}%", self.summary.ram_pct),
                format!(
                    "{} / {}",
                    format_bytes_gb(self.summary.ram_used_bytes),
                    format_bytes_gb(self.summary.ram_total_bytes)
                ),
                (self.summary.ram_pct / 100.0).clamp(0.0, 1.0),
                [0.68, 0.48, 1.0, 1.0],
                [0.68, 0.48, 1.0, 0.22],
                [186, 146, 255],
                self.ram_hist.as_slice().to_vec(),
                100.0f32,
            ),
            (
                "\u{E7F4}",
                "GPU 显存",
                format!("{:.0}%", self.gpu_info.vram_pct),
                format!(
                    "{} / {}",
                    format_bytes_gb(self.gpu_info.dedicated_used_bytes),
                    format_bytes_gb(self.gpu_info.dedicated_total_bytes)
                ),
                (self.gpu_info.vram_pct / 100.0).clamp(0.0, 1.0),
                [0.18, 0.84, 0.56, 1.0],
                [0.18, 0.84, 0.56, 0.22],
                [76, 226, 160],
                self.gpu_hist.as_slice().to_vec(),
                100.0f32,
            ),
            (
                "\u{EDA2}",
                "磁盘 I/O",
                format_rate(self.summary.total_io_bytes_per_sec),
                format!("{} 线程 · {}", self.summary.thread_count, format_uptime(self.summary.uptime_secs)),
                ((self.summary.total_io_bytes_per_sec as f32 / (1024.0 * 1024.0)) / io_max).clamp(0.0, 1.0),
                [1.0, 0.70, 0.24, 1.0],
                [1.0, 0.70, 0.24, 0.22],
                [255, 192, 88],
                self.io_hist.as_slice().to_vec(),
                io_max,
            ),
        ];

        for (idx, (icon, lbl, big, sub, frac, stroke, fill, accent_rgb, hist, max_v)) in kpi_cards.into_iter().enumerate() {
            let rx = pad + idx as f32 * (kpi_w + kpi_gap);
            let r = RectF { x: rx, y: kpi_y, w: kpi_w, h: kpi_h };
            let hov = self.hover_hit == Some(HitId::Kpi(idx));
            let card_bg = self.card_fill(if self.dark_mode {
                if hov { 0.58 } else { 0.44 }
            } else {
                if hov { 0.76 } else { 0.60 }
            });
            self.surface.push_rrect(
                r.x,
                r.y,
                r.w,
                r.h,
                12.0 * dpi,
                card_bg,
                1.0,
                if hov { 0.30 } else { 0.16 },
            );

            // Top row: icon + label
            let lx = r.x + (12.0 * dpi).round();
            let ly = r.y + (9.0 * dpi).round();
            let iw = self.draw_icon(icon, (11.5 * dpi).round() as u32, lx, ly + 1.0, accent_rgb, 1.0);
            self.draw_text(lbl, font_sm, 600, lx + iw + (6.0 * dpi).round(), ly, muted, 1.0);

            // Large bold KPI readout + micro subtitle
            self.draw_text(&big, font_kpi, 700, lx, r.y + (24.0 * dpi).round(), ink, 1.0);
            self.draw_text(&sub, font_xs, 400, lx, r.y + (47.0 * dpi).round(), muted, 0.92);

            // Right-side 60s sparkline + live glowing endpoint dot
            let sp_w = (r.w * 0.40).min(96.0 * dpi);
            if sp_w > 34.0 * dpi {
                let sp_x = r.x + r.w - sp_w - (10.0 * dpi).round();
                let sp_y = r.y + (12.0 * dpi).round();
                let sp_h = r.h - (28.0 * dpi).round();
                self.surface
                    .push_sparkline(sp_x, sp_y, sp_w, sp_h, &hist, max_v, 1.8 * dpi, stroke, Some(fill));
                if let Some(&last_v) = hist.last() {
                    let ny = sp_y + sp_h * (1.0 - (last_v / max_v.max(1e-5)).clamp(0.0, 1.0));
                    let dot = (5.0 * dpi).round();
                    self.surface.push_rrect(sp_x + sp_w - dot * 0.5, ny - dot * 0.5, dot, dot, dot * 0.5, stroke, 0.0, 0.0);
                }
            }

            // Bottom subtle progress track
            let bar_y = r.y + r.h - (5.0 * dpi).round();
            let bar_w = r.w - (24.0 * dpi).round();
            let bar_h = (2.5 * dpi).round().max(2.0);
            self.surface
                .push_rrect(lx, bar_y, bar_w, bar_h, bar_h * 0.5, self.subtle_fill(0.10), 0.0, 0.0);
            let fill_w = (bar_w * frac).max(if frac > 0.005 { bar_h } else { 0.0 });
            if fill_w > 0.5 {
                self.surface
                    .push_rrect(lx, bar_y, fill_w, bar_h, bar_h * 0.5, stroke, 0.0, 0.0);
            }

            self.hit_spots.push((HitId::Kpi(idx), r));
        }

        // ---- 3. Main Glass Content Panel
        let body_y = kpi_y + kpi_h + (10.0 * dpi).round();
        let body_h = (h - body_y - inspector_h - footer_h - (10.0 * dpi).round()).max(80.0);
        let body_r = RectF { x: pad, y: body_y, w: w - pad * 2.0, h: body_h };
        self.surface.push_rrect(
            body_r.x,
            body_r.y,
            body_r.w,
            body_r.h,
            12.0 * dpi,
            self.card_fill(if self.dark_mode { 0.42 } else { 0.56 }),
            1.0,
            0.16,
        );

        match self.tab {
            Tab::Processes => self.render_processes_tab(body_r),
            Tab::Performance => self.render_performance_tab(body_r),
            Tab::Startup => self.render_startup_tab(body_r),
            Tab::Services => self.render_services_tab(body_r),
        }

        // ---- 3b. Selected Process Inspector Strip (Processes tab)
        if self.tab == Tab::Processes {
            let iy = body_r.y + body_r.h + (6.0 * dpi).round();
            let ir = RectF { x: pad, y: iy, w: w - pad * 2.0, h: inspector_h - (4.0 * dpi).round() };
            self.surface.push_rrect(
                ir.x,
                ir.y,
                ir.w,
                ir.h,
                7.0 * dpi,
                self.card_fill(if self.dark_mode { 0.32 } else { 0.44 }),
                1.0,
                0.10,
            );
            let info_text = if let Some(pid) = self.selected_pid {
                if let Some(p) = self.processes.iter().find(|p| p.pid == pid) {
                    let path_s = self
                        .selected_pid_path
                        .as_ref()
                        .and_then(|(id, pth)| (*id == pid).then(|| pth.as_deref()).flatten())
                        .unwrap_or("系统保护进程 / 路径受限");
                    format!(
                        "已选: {} (PID {} · 父进程 {} · {} 句柄 · 私有提交 {})  ·  {}",
                        p.name,
                        p.pid,
                        p.parent_pid,
                        p.handles,
                        format_bytes_mb(p.private_bytes),
                        truncate_str(path_s, 68),
                    )
                } else {
                    format!("PID {pid} 已退出")
                }
            } else if self.search.is_empty() {
                format!(
                    "共 {} 个进程 · 点击列头排序 · 方向键切换选中 · Ctrl+F 搜索 · Delete 结束任务",
                    self.processes.len()
                )
            } else {
                format!(
                    "共 {} 个进程（匹配 {} 个） · Esc 清空筛选 · 方向键切换选中",
                    self.processes.len(),
                    self.filtered_procs.len()
                )
            };
            self.draw_text(
                &info_text,
                font_xs,
                400,
                ir.x + (10.0 * dpi).round(),
                ir.y + ((ir.h - 13.0 * dpi) * 0.5).round(),
                muted,
                0.96,
            );
        }

        // ---- 4. Bottom Frosted Action Bar
        let fy = h - footer_h + (8.0 * dpi).round();
        let bh = (30.0 * dpi).round();
        let mut ax = pad;
        let mut push_btn = |this: &mut Self, id: HitId, icon: &str, label: &str, bw_dip: f32, tone: u8| {
            let bw = (bw_dip * dpi).round();
            let r = RectF { x: ax, y: fy, w: bw, h: bh };
            let hov = this.hover_hit == Some(id);
            let bg = match tone {
                1 => {
                    if hov { [0.90, 0.24, 0.30, 0.94] } else { [0.82, 0.22, 0.28, 0.72] }
                }
                2 => {
                    if hov { [0.16, 0.72, 0.46, 0.85] } else { [0.14, 0.64, 0.42, 0.56] }
                }
                _ => {
                    if hov {
                        this.subtle_fill(0.18)
                    } else {
                        this.card_fill(if this.dark_mode { 0.48 } else { 0.64 })
                    }
                }
            };
            this.surface
                .push_rrect(r.x, r.y, r.w, r.h, 9.0 * dpi, bg, 1.0, if tone > 0 { 0.28 } else { 0.16 });
            let col = if tone > 0 { [255, 255, 255] } else { ink };
            let ix = r.x + (11.0 * dpi).round();
            let iw = this.draw_icon(icon, (12.0 * dpi).round() as u32, ix, r.y + ((r.h - 12.0 * dpi) * 0.5).round(), col, 1.0);
            if let Some(m) = this.text.get_or_rasterize(label, font_sm, 500) {
                this.surface.push_text_ct(
                    &m,
                    ix + iw + (6.0 * dpi).round(),
                    r.y + (r.h - m.h as f32) * 0.5,
                    col,
                    1.0,
                );
            }
            this.hit_spots.push((id, r));
            ax += bw + (8.0 * dpi).round();
        };

        match self.tab {
            Tab::Processes => {
                push_btn(self, HitId::ActKill, "\u{E711}", "结束任务", 92.0, 1);
                push_btn(self, HitId::ActEco, "\u{E945}", "效能模式", 92.0, 0);
                push_btn(self, HitId::ActLocate, "\u{E8DA}", "打开位置", 92.0, 0);
            }
            Tab::Startup => {
                push_btn(self, HitId::ActToggleStartup, "\u{E7E8}", "启用 / 禁用", 108.0, 0);
            }
            Tab::Services => {
                push_btn(self, HitId::ActStartSvc, "\u{E768}", "启动服务", 92.0, 2);
                push_btn(self, HitId::ActStopSvc, "\u{E71A}", "停止服务", 92.0, 1);
            }
            Tab::Performance => {}
        }

        if let Some((ref msg, is_err, _)) = self.status_msg {
            let msg_copy = msg.clone();
            let scol = if is_err { [255, 148, 138] } else { [112, 232, 168] };
            self.draw_text(
                &msg_copy,
                font_sm,
                500,
                ax + (6.0 * dpi).round(),
                fy + (7.0 * dpi).round(),
                scol,
                1.0,
            );
        }

        // Right-aligned buttons: Native TaskMgr + On-demand UAC Elevate
        let stock_w = (124.0 * dpi).round();
        let stock_r = RectF { x: w - pad - stock_w, y: fy, w: stock_w, h: bh };
        let stock_hov = self.hover_hit == Some(HitId::ActStockTaskMgr);
        self.surface.push_rrect(
            stock_r.x,
            stock_r.y,
            stock_r.w,
            stock_r.h,
            9.0 * dpi,
            if stock_hov {
                self.subtle_fill(0.18)
            } else {
                self.card_fill(if self.dark_mode { 0.44 } else { 0.60 })
            },
            1.0,
            0.16,
        );
        let sx = stock_r.x + (11.0 * dpi).round();
        let siw = self.draw_icon("\u{E9D9}", (12.0 * dpi).round() as u32, sx, stock_r.y + ((stock_r.h - 12.0 * dpi) * 0.5).round(), muted, 1.0);
        if let Some(m) = self.text.get_or_rasterize("原生任务管理器", font_sm, 500) {
            self.surface.push_text_ct(
                &m,
                sx + siw + (6.0 * dpi).round(),
                stock_r.y + (stock_r.h - m.h as f32) * 0.5,
                muted,
                1.0,
            );
        }
        self.hit_spots.push((HitId::ActStockTaskMgr, stock_r));

        if !self.elevated {
            let ew = (114.0 * dpi).round();
            let er = RectF { x: stock_r.x - ew - (8.0 * dpi).round(), y: fy, w: ew, h: bh };
            let ehov = self.hover_hit == Some(HitId::ActElevate);
            self.surface.push_rrect(
                er.x,
                er.y,
                er.w,
                er.h,
                9.0 * dpi,
                if ehov { [0.96, 0.64, 0.16, 0.92] } else { [0.92, 0.60, 0.14, 0.70] },
                1.0,
                0.28,
            );
            let ex = er.x + (11.0 * dpi).round();
            let eiw = self.draw_icon("\u{E7EF}", (12.0 * dpi).round() as u32, ex, er.y + ((er.h - 12.0 * dpi) * 0.5).round(), [255, 255, 255], 1.0);
            if let Some(m) = self.text.get_or_rasterize("以管理员运行", font_sm, 600) {
                self.surface.push_text_ct(
                    &m,
                    ex + eiw + (6.0 * dpi).round(),
                    er.y + (er.h - m.h as f32) * 0.5,
                    [255, 255, 255],
                    1.0,
                );
            }
            self.hit_spots.push((HitId::ActElevate, er));
        }

        let _ = self.surface.present(&[plate], self.backdrop.as_ref());
    }

    fn render_processes_tab(&mut self, body: RectF) {
        let dpi = self.dpi;
        let hdr_h = (34.0 * dpi).round();
        let row_h = (30.0 * dpi).round();
        let sb_w = (12.0 * dpi).round();
        let inner_w = body.w - sb_w - (8.0 * dpi).round();

        let cols = [
            (SortCol::Name, "进程名称", 0.34, false),
            (SortCol::Pid, "PID", 0.09, true),
            (SortCol::Cpu, "CPU", 0.14, true),
            (SortCol::Memory, "独占内存", 0.17, true),
            (SortCol::Io, "磁盘 I/O", 0.15, true),
            (SortCol::Threads, "线程", 0.11, true),
        ];

        let font_hdr = (11.5 * dpi).round() as u32;
        let font_row = (12.0 * dpi).round() as u32;
        let ink = self.ink();
        let muted = self.muted();

        // Frosted column header strip + subtle divider
        self.surface.push_rrect(
            body.x + 1.0,
            body.y + 1.0,
            body.w - 2.0,
            hdr_h - 1.0,
            11.0 * dpi,
            self.subtle_fill(0.06),
            0.0,
            0.0,
        );
        self.surface
            .push_rrect(body.x + 1.0, body.y + hdr_h, body.w - 2.0, 1.0, 0.0, self.subtle_fill(0.12), 0.0, 0.0);

        let mut cx = body.x + (10.0 * dpi).round();
        for (col, label, frac, align_r) in cols {
            let cw = (inner_w * frac).floor();
            let hr = RectF { x: cx, y: body.y, w: cw, h: hdr_h };
            let hov = self.hover_hit == Some(HitId::Sort(col));
            if hov {
                self.surface
                    .push_rrect(hr.x + 2.0, hr.y + 4.0, hr.w - 4.0, hr.h - 8.0, 6.0 * dpi, self.subtle_fill(0.10), 0.0, 0.0);
            }
            let txt = if self.sort_col == col {
                format!("{label} {}", if self.sort_desc { "▼" } else { "▲" })
            } else {
                label.to_string()
            };
            let hcol = if self.sort_col == col { ink } else { muted };
            let hy = hr.y + ((hr.h - 14.0 * dpi) * 0.5).round();
            if align_r {
                self.draw_text_right(&txt, font_hdr, 600, hr.x + hr.w - (10.0 * dpi).round(), hy, hcol, 1.0);
            } else {
                self.draw_text(&txt, font_hdr, 600, hr.x + (8.0 * dpi).round(), hy, hcol, 1.0);
            }
            self.hit_spots.push((HitId::Sort(col), hr));
            cx += cw;
        }

        // Virtualized rows area with hardware D3D11 scissor clip
        let list_r = RectF {
            x: body.x,
            y: body.y + hdr_h + 1.0,
            w: body.w,
            h: (body.h - hdr_h - (8.0 * dpi).round()).max(1.0),
        };
        self.table_rect = list_r;
        self.viewport.row_height = row_h;
        self.viewport.viewport_height = list_r.h;
        self.viewport.total_rows = self.filtered_procs.len();
        self.viewport.set_scroll(self.viewport.scroll_y);

        // Scale memory heat bar cleanly relative to system RAM (capped to 2 GB so normal apps visibly register)
        let mem_heat_cap = (self.summary.ram_total_bytes / 8).clamp(512 * 1024 * 1024, 2 * 1024 * 1024 * 1024) as f32;

        let vis = self.viewport.visible_rows();
        self.surface.push_scissor(list_r.x, list_r.y, list_r.w, list_r.h);
        for row_idx in vis.first..vis.end {
            let Some(&pidx) = self.filtered_procs.get(row_idx) else { continue };
            let p = self.processes[pidx].clone();
            let ry = list_r.y + self.viewport.row_y(row_idx);
            let selected = self.selected_pid == Some(p.pid);
            let hovered = self.hover_row == Some(row_idx);

            let row_bg = if selected {
                [0.18, 0.56, 0.98, 0.42]
            } else if hovered {
                self.subtle_fill(0.11)
            } else if row_idx % 2 == 1 {
                self.subtle_fill(0.025)
            } else {
                [0.0, 0.0, 0.0, 0.0]
            };
            if row_bg[3] > 0.001 {
                self.surface.push_rrect(
                    list_r.x + (6.0 * dpi).round(),
                    ry + 1.5,
                    inner_w,
                    row_h - 3.0,
                    7.0 * dpi,
                    row_bg,
                    if selected { 1.0 } else { 0.0 },
                    if selected { 0.34 } else { 0.0 },
                );
            }

            let mut rx = body.x + (10.0 * dpi).round();
            let ty = ry + ((row_h - (15.0 * dpi)) * 0.5).round();

            // Name + Activity status dot
            let w0 = (inner_w * cols[0].2).floor();
            let dot_sz = (6.0 * dpi).round();
            let dot_col = if p.cpu_pct >= 20.0 {
                [1.0, 0.42, 0.38, 0.95]
            } else if p.cpu_pct >= 2.0 {
                [0.24, 0.76, 1.0, 0.95]
            } else if p.io_bytes_per_sec >= 512 * 1024 {
                [1.0, 0.72, 0.24, 0.92]
            } else {
                self.subtle_fill(0.24)
            };
            self.surface.push_rrect(
                rx + (6.0 * dpi).round(),
                ry + (row_h - dot_sz) * 0.5,
                dot_sz,
                dot_sz,
                dot_sz * 0.5,
                dot_col,
                0.0,
                0.0,
            );
            let name_txt = truncate_str(&p.name, 32);
            self.draw_text(
                &name_txt,
                font_row,
                if selected { 600 } else { 400 },
                rx + (18.0 * dpi).round(),
                ty,
                if selected { [255, 255, 255] } else { ink },
                1.0,
            );
            rx += w0;

            // PID
            let w1 = (inner_w * cols[1].2).floor();
            self.draw_text_right(&p.pid.to_string(), font_row, 400, rx + w1 - (10.0 * dpi).round(), ty, muted, 1.0);
            rx += w1;

            // CPU % with clean fixed-width bottom micro-bar (zero overlap behind digits)
            let w2 = (inner_w * cols[2].2).floor();
            let bar_w2 = (w2 - 20.0 * dpi).max(24.0 * dpi);
            let bar_x2 = rx + w2 - (10.0 * dpi).round() - bar_w2;
            let bar_y = ry + row_h - (5.0 * dpi).round();
            let bar_h = (2.5 * dpi).round().max(2.0);
            if p.cpu_pct >= 0.3 {
                let frac = (p.cpu_pct / 60.0).clamp(0.05, 1.0);
                let fill_w = (bar_w2 * frac).max(bar_h);
                let hcol = if p.cpu_pct >= 30.0 {
                    [0.98, 0.36, 0.36, 0.85]
                } else if p.cpu_pct >= 10.0 {
                    [0.98, 0.72, 0.24, 0.82]
                } else {
                    [0.24, 0.72, 1.0, 0.72]
                };
                self.surface
                    .push_rrect(bar_x2, bar_y, bar_w2, bar_h, bar_h * 0.5, self.subtle_fill(0.09), 0.0, 0.0);
                self.surface
                    .push_rrect(bar_x2 + bar_w2 - fill_w, bar_y, fill_w, bar_h, bar_h * 0.5, hcol, 0.0, 0.0);
            }
            let cpu_col = if p.cpu_pct >= 25.0 {
                [255, 128, 118]
            } else if p.cpu_pct >= 8.0 {
                [255, 204, 102]
            } else {
                ink
            };
            self.draw_text_right(
                &format!("{:.1}%", p.cpu_pct),
                font_row,
                if p.cpu_pct >= 5.0 { 600 } else { 400 },
                rx + w2 - (10.0 * dpi).round(),
                ty - 1.0,
                cpu_col,
                1.0,
            );
            rx += w2;

            // Memory with clean fixed-width bottom violet micro-bar (zero overlap behind "MB")
            let w3 = (inner_w * cols[3].2).floor();
            let m_frac = (p.working_set_bytes as f32 / mem_heat_cap).clamp(0.0, 1.0);
            if m_frac >= 0.03 {
                let bar_w3 = (w3 - 20.0 * dpi).max(28.0 * dpi);
                let bar_x3 = rx + w3 - (10.0 * dpi).round() - bar_w3;
                let fill_w = (bar_w3 * m_frac).max(bar_h);
                self.surface
                    .push_rrect(bar_x3, bar_y, bar_w3, bar_h, bar_h * 0.5, self.subtle_fill(0.09), 0.0, 0.0);
                self.surface.push_rrect(
                    bar_x3 + bar_w3 - fill_w,
                    bar_y,
                    fill_w,
                    bar_h,
                    bar_h * 0.5,
                    [0.68, 0.48, 1.0, 0.78],
                    0.0,
                    0.0,
                );
            }
            let mem_txt = format_bytes_mb(p.working_set_bytes);
            self.draw_text_right(&mem_txt, font_row, 400, rx + w3 - (10.0 * dpi).round(), ty - 1.0, ink, 1.0);
            rx += w3;

            // Disk I/O
            let w4 = (inner_w * cols[4].2).floor();
            let io_txt = format_rate(p.io_bytes_per_sec);
            let io_col = if p.io_bytes_per_sec >= 1024 * 1024 { [255, 198, 98] } else { muted };
            self.draw_text_right(&io_txt, font_row, 400, rx + w4 - (10.0 * dpi).round(), ty, io_col, 1.0);
            rx += w4;

            // Threads
            let w5 = (inner_w * cols[5].2).floor();
            self.draw_text_right(&p.threads.to_string(), font_row, 400, rx + w5 - (10.0 * dpi).round(), ty, muted, 1.0);
        }
        self.surface.pop_scissor();
        self.render_scrollbar(list_r);
    }

    fn render_performance_tab(&mut self, body: RectF) {
        let dpi = self.dpi;
        let pad = (12.0 * dpi).round();
        let gap = (12.0 * dpi).round();
        let cw = ((body.w - pad * 2.0 - gap) * 0.5).floor();
        let ch = ((body.h - pad * 2.0 - gap) * 0.5).floor();
        let ink = self.ink();
        let muted = self.muted();
        let font_t = (13.5 * dpi).round() as u32;
        let font_s = (11.0 * dpi).round() as u32;
        let font_axis = (10.0 * dpi).round() as u32;
        let io_max = self.io_hist.max_val(10.0);

        let cards = [
            (
                "\u{E950}",
                "CPU 实时利用率",
                format!("{:.1}%", self.summary.cpu_pct),
                format!(
                    "{} 逻辑核心 · {} 进程 · {} 线程 · {} 句柄",
                    self.summary.logical_cores,
                    self.summary.process_count,
                    self.summary.thread_count,
                    self.summary.handle_count
                ),
                "100%",
                "50%",
                "0%",
                [0.24, 0.72, 1.0, 1.0],
                [0.24, 0.72, 1.0, 0.22],
                [88, 198, 255],
                self.cpu_hist.as_slice().to_vec(),
                100.0f32,
            ),
            (
                "\u{E964}",
                "物理内存 & 提交量",
                format!(
                    "{} / {} ({:.1}%)",
                    format_bytes_gb(self.summary.ram_used_bytes),
                    format_bytes_gb(self.summary.ram_total_bytes),
                    self.summary.ram_pct
                ),
                format!(
                    "可用 {} · 系统已提交 {} / {}",
                    format_bytes_gb(self.summary.ram_total_bytes.saturating_sub(self.summary.ram_used_bytes)),
                    format_bytes_gb(self.summary.commit_used_bytes),
                    format_bytes_gb(self.summary.commit_limit_bytes)
                ),
                "100%",
                "50%",
                "0%",
                [0.68, 0.48, 1.0, 1.0],
                [0.68, 0.48, 1.0, 0.22],
                [186, 146, 255],
                self.ram_hist.as_slice().to_vec(),
                100.0f32,
            ),
            (
                "\u{E7F4}",
                "GPU 硬件显存",
                format!(
                    "{} / {} ({:.1}%)",
                    format_bytes_gb(self.gpu_info.dedicated_used_bytes),
                    format_bytes_gb(self.gpu_info.dedicated_total_bytes),
                    self.gpu_info.vram_pct
                ),
                format!(
                    "{} · 共享显存已用 {}",
                    truncate_str(&self.gpu_info.adapter_name, 34),
                    format_bytes_mb(self.gpu_info.shared_used_bytes)
                ),
                "100%",
                "50%",
                "0%",
                [0.18, 0.84, 0.56, 1.0],
                [0.18, 0.84, 0.56, 0.22],
                [76, 226, 160],
                self.gpu_hist.as_slice().to_vec(),
                100.0f32,
            ),
            (
                "\u{EDA2}",
                "进程综合磁盘 / I/O 吞吐",
                format_rate(self.summary.total_io_bytes_per_sec),
                format!(
                    "60s 峰值 {:.1} MB/s · 系统已运行 {}",
                    self.io_hist.max_val(0.0),
                    format_uptime(self.summary.uptime_secs)
                ),
                "峰值",
                "50%",
                "0",
                [1.0, 0.70, 0.24, 1.0],
                [1.0, 0.70, 0.24, 0.22],
                [255, 192, 88],
                self.io_hist.as_slice().to_vec(),
                io_max,
            ),
        ];

        for (i, (icon, title, val, sub, y_top, y_mid, y_bot, stroke, fill, accent_rgb, hist, max_v)) in
            cards.into_iter().enumerate()
        {
            let col = (i % 2) as f32;
            let row = (i / 2) as f32;
            let x = body.x + pad + col * (cw + gap);
            let y = body.y + pad + row * (ch + gap);
            self.surface.push_rrect(
                x,
                y,
                cw,
                ch,
                12.0 * dpi,
                self.card_fill(if self.dark_mode { 0.44 } else { 0.62 }),
                1.0,
                0.16,
            );
            let lx = x + (14.0 * dpi).round();
            let iw = self.draw_icon(icon, (13.0 * dpi).round() as u32, lx, y + (12.0 * dpi).round(), accent_rgb, 1.0);
            self.draw_text(title, font_t, 600, lx + iw + (7.0 * dpi).round(), y + (10.0 * dpi).round(), ink, 1.0);
            self.draw_text_right(&val, font_t, 700, x + cw - (14.0 * dpi).round(), y + (10.0 * dpi).round(), ink, 1.0);
            self.draw_text(&sub, font_s, 400, lx, y + (32.0 * dpi).round(), muted, 0.94);

            let axis_w = (32.0 * dpi).round();
            let gx = lx + axis_w;
            let gy = y + (54.0 * dpi).round();
            let gw = (cw - (28.0 * dpi).round() - axis_w).max(20.0);
            let gh = (ch - (68.0 * dpi).round()).max(24.0);

            self.draw_text_right(y_top, font_axis, 400, gx - (6.0 * dpi).round(), gy - 2.0, muted, 0.78);
            self.draw_text_right(y_mid, font_axis, 400, gx - (6.0 * dpi).round(), gy + gh * 0.5 - (6.0 * dpi).round(), muted, 0.78);
            self.draw_text_right(y_bot, font_axis, 400, gx - (6.0 * dpi).round(), gy + gh - (11.0 * dpi).round(), muted, 0.78);

            self.surface
                .push_rrect(gx, gy, gw, gh, 9.0 * dpi, self.subtle_fill(0.05), 1.0, 0.12);
            for frac in [0.25f32, 0.5, 0.75] {
                let ly = (gy + gh * frac).round();
                self.surface
                    .push_rrect(gx + 1.0, ly, gw - 2.0, 1.0, 0.0, self.subtle_fill(0.09), 0.0, 0.0);
            }
            self.surface.push_sparkline(
                gx + 2.0,
                gy + 2.0,
                gw - 4.0,
                gh - 4.0,
                &hist,
                max_v,
                2.2 * dpi,
                stroke,
                Some(fill),
            );
            if let Some(&last_v) = hist.last() {
                let ny = (gy + 2.0) + (gh - 4.0) * (1.0 - (last_v / max_v.max(1e-5)).clamp(0.0, 1.0));
                let glow = (12.0 * dpi).round();
                let dot = (6.0 * dpi).round();
                let ex = gx + gw - 3.0;
                self.surface
                    .push_glow(ex - glow * 0.5, ny - glow * 0.5, glow, glow, stroke);
                self.surface
                    .push_rrect(ex - dot * 0.5, ny - dot * 0.5, dot, dot, dot * 0.5, [1.0, 1.0, 1.0, 1.0], 0.0, 0.0);
            }
        }
    }

    fn render_startup_tab(&mut self, body: RectF) {
        let dpi = self.dpi;
        let hdr_h = (34.0 * dpi).round();
        let row_h = (34.0 * dpi).round();
        let sb_w = (12.0 * dpi).round();
        let inner_w = body.w - sb_w - (8.0 * dpi).round();
        let ink = self.ink();
        let muted = self.muted();
        let font_hdr = (11.5 * dpi).round() as u32;
        let font_row = (12.0 * dpi).round() as u32;

        self.surface
            .push_rrect(body.x + 1.0, body.y + 1.0, body.w - 2.0, hdr_h - 1.0, 11.0 * dpi, self.subtle_fill(0.06), 0.0, 0.0);
        self.surface
            .push_rrect(body.x + 1.0, body.y + hdr_h, body.w - 2.0, 1.0, 0.0, self.subtle_fill(0.12), 0.0, 0.0);
        let hy = body.y + ((hdr_h - 14.0 * dpi) * 0.5).round();
        self.draw_text("启动项名称", font_hdr, 600, body.x + (16.0 * dpi).round(), hy, muted, 1.0);
        self.draw_text("作用域", font_hdr, 600, body.x + (inner_w * 0.27).round(), hy, muted, 1.0);
        self.draw_text("状态", font_hdr, 600, body.x + (inner_w * 0.37).round(), hy, muted, 1.0);
        self.draw_text("启动命令", font_hdr, 600, body.x + (inner_w * 0.49).round(), hy, muted, 1.0);

        let list_r = RectF { x: body.x, y: body.y + hdr_h + 1.0, w: body.w, h: (body.h - hdr_h - 2.0).max(1.0) };
        self.table_rect = list_r;
        self.viewport.row_height = row_h;
        self.viewport.viewport_height = list_r.h;
        self.viewport.total_rows = self.filtered_startup.len();
        self.viewport.set_scroll(self.viewport.scroll_y);

        let vis = self.viewport.visible_rows();
        self.surface.push_scissor(list_r.x, list_r.y, list_r.w, list_r.h);
        for row_idx in vis.first..vis.end {
            let Some(&idx) = self.filtered_startup.get(row_idx) else { continue };
            let item = self.startup_items[idx].clone();
            let ry = list_r.y + self.viewport.row_y(row_idx);
            let selected = self.selected_startup.as_deref() == Some(item.name.as_str());
            let hovered = self.hover_row == Some(row_idx);
            let bg = if selected {
                [0.18, 0.56, 0.98, 0.42]
            } else if hovered {
                self.subtle_fill(0.11)
            } else if row_idx % 2 == 1 {
                self.subtle_fill(0.025)
            } else {
                [0.0, 0.0, 0.0, 0.0]
            };
            if bg[3] > 0.001 {
                self.surface
                    .push_rrect(list_r.x + (6.0 * dpi).round(), ry + 1.5, inner_w, row_h - 3.0, 7.0 * dpi, bg, 0.0, 0.0);
            }
            let ty = ry + ((row_h - 15.0 * dpi) * 0.5).round();
            self.draw_text(&truncate_str(&item.name, 24), font_row, 500, body.x + (16.0 * dpi).round(), ty, ink, 1.0);
            let scope_s = match item.scope {
                StartupScope::CurrentUser => "当前用户",
                StartupScope::LocalMachine => "本机系统",
            };
            self.draw_text(scope_s, font_row, 400, body.x + (inner_w * 0.27).round(), ty, muted, 1.0);
            // Status badge pill
            let px = body.x + (inner_w * 0.37).round();
            let pw = (54.0 * dpi).round();
            let ph = (20.0 * dpi).round();
            let py = ry + (row_h - ph) * 0.5;
            let (pbg, st_s, st_col) = if item.enabled {
                ([0.16, 0.76, 0.48, 0.22], "已启用", [96, 232, 162])
            } else {
                ([0.86, 0.30, 0.34, 0.22], "已禁用", [244, 142, 146])
            };
            self.surface.push_rrect(px, py, pw, ph, ph * 0.5, pbg, 0.0, 0.0);
            if let Some(m) = self.text.get_or_rasterize(st_s, (10.5 * dpi).round() as u32, 600) {
                self.surface
                    .push_text_ct(&m, px + (pw - m.w as f32) * 0.5, py + (ph - m.h as f32) * 0.5, st_col, 1.0);
            }
            self.draw_text(&truncate_str(&item.command, 56), (11.0 * dpi).round() as u32, 400, body.x + (inner_w * 0.49).round(), ty + 1.0, muted, 0.9);
        }
        self.surface.pop_scissor();
        self.render_scrollbar(list_r);
    }

    fn render_services_tab(&mut self, body: RectF) {
        let dpi = self.dpi;
        let hdr_h = (34.0 * dpi).round();
        let row_h = (30.0 * dpi).round();
        let sb_w = (12.0 * dpi).round();
        let inner_w = body.w - sb_w - (8.0 * dpi).round();
        let ink = self.ink();
        let muted = self.muted();
        let font_hdr = (11.5 * dpi).round() as u32;
        let font_row = (12.0 * dpi).round() as u32;

        self.surface
            .push_rrect(body.x + 1.0, body.y + 1.0, body.w - 2.0, hdr_h - 1.0, 11.0 * dpi, self.subtle_fill(0.06), 0.0, 0.0);
        self.surface
            .push_rrect(body.x + 1.0, body.y + hdr_h, body.w - 2.0, 1.0, 0.0, self.subtle_fill(0.12), 0.0, 0.0);
        let hy = body.y + ((hdr_h - 14.0 * dpi) * 0.5).round();
        self.draw_text("服务名称", font_hdr, 600, body.x + (16.0 * dpi).round(), hy, muted, 1.0);
        self.draw_text("PID", font_hdr, 600, body.x + (inner_w * 0.27).round(), hy, muted, 1.0);
        self.draw_text("状态", font_hdr, 600, body.x + (inner_w * 0.36).round(), hy, muted, 1.0);
        self.draw_text("显示描述", font_hdr, 600, body.x + (inner_w * 0.49).round(), hy, muted, 1.0);

        let list_r = RectF { x: body.x, y: body.y + hdr_h + 1.0, w: body.w, h: (body.h - hdr_h - 2.0).max(1.0) };
        self.table_rect = list_r;
        self.viewport.row_height = row_h;
        self.viewport.viewport_height = list_r.h;
        self.viewport.total_rows = self.filtered_services.len();
        self.viewport.set_scroll(self.viewport.scroll_y);

        let vis = self.viewport.visible_rows();
        self.surface.push_scissor(list_r.x, list_r.y, list_r.w, list_r.h);
        for row_idx in vis.first..vis.end {
            let Some(&idx) = self.filtered_services.get(row_idx) else { continue };
            let svc = self.services[idx].clone();
            let ry = list_r.y + self.viewport.row_y(row_idx);
            let selected = self.selected_service.as_deref() == Some(svc.name.as_str());
            let hovered = self.hover_row == Some(row_idx);
            let bg = if selected {
                [0.18, 0.56, 0.98, 0.42]
            } else if hovered {
                self.subtle_fill(0.11)
            } else if row_idx % 2 == 1 {
                self.subtle_fill(0.025)
            } else {
                [0.0, 0.0, 0.0, 0.0]
            };
            if bg[3] > 0.001 {
                self.surface
                    .push_rrect(list_r.x + (6.0 * dpi).round(), ry + 1.5, inner_w, row_h - 3.0, 7.0 * dpi, bg, 0.0, 0.0);
            }
            let ty = ry + ((row_h - 15.0 * dpi) * 0.5).round();
            self.draw_text(&truncate_str(&svc.name, 25), font_row, 500, body.x + (16.0 * dpi).round(), ty, ink, 1.0);
            let pid_s = if svc.pid > 0 { svc.pid.to_string() } else { "—".to_string() };
            self.draw_text(&pid_s, font_row, 400, body.x + (inner_w * 0.27).round(), ty, muted, 1.0);
            let px = body.x + (inner_w * 0.36).round();
            let pw = (62.0 * dpi).round();
            let ph = (20.0 * dpi).round();
            let py = ry + (row_h - ph) * 0.5;
            let (pbg, st_col) = match svc.state {
                ServiceState::Running => ([0.16, 0.76, 0.48, 0.22], [96, 232, 162]),
                ServiceState::Stopped => (self.subtle_fill(0.08), muted),
                ServiceState::Paused | ServiceState::Pending => ([0.96, 0.68, 0.20, 0.22], [255, 204, 102]),
            };
            self.surface.push_rrect(px, py, pw, ph, ph * 0.5, pbg, 0.0, 0.0);
            if let Some(m) = self.text.get_or_rasterize(svc.state.label(), (10.5 * dpi).round() as u32, 600) {
                self.surface
                    .push_text_ct(&m, px + (pw - m.w as f32) * 0.5, py + (ph - m.h as f32) * 0.5, st_col, 1.0);
            }
            self.draw_text(&truncate_str(&svc.display_name, 46), (11.5 * dpi).round() as u32, 400, body.x + (inner_w * 0.49).round(), ty, muted, 0.92);
        }
        self.surface.pop_scissor();
        self.render_scrollbar(list_r);
    }

    fn render_scrollbar(&mut self, list_r: RectF) {
        let dpi = self.dpi;
        let track_y = list_r.y + (5.0 * dpi).round();
        let track_h = (list_r.h - (10.0 * dpi).round()).max(10.0);
        let sw = (6.0 * dpi).round();
        let sx = list_r.x + list_r.w - sw - (5.0 * dpi).round();
        self.scrollbar_track = RectF {
            x: sx - (4.0 * dpi).round(),
            y: track_y,
            w: sw + (8.0 * dpi).round(),
            h: track_h,
        };
        if let Some((ty, th)) = self.viewport.scrollbar_thumb(track_h, 28.0 * dpi) {
            self.scrollbar_thumb = RectF {
                x: sx - (4.0 * dpi).round(),
                y: track_y + ty,
                w: sw + (8.0 * dpi).round(),
                h: th,
            };
            let alpha = if self.scrollbar_dragging { 0.58 } else { 0.32 };
            self.surface
                .push_rrect(sx, track_y + ty, sw, th, sw * 0.5, self.subtle_fill(alpha), 0.0, 0.0);
        } else {
            self.scrollbar_thumb = RectF::default();
        }
    }

    fn trigger_kill_selected(&mut self) {
        if let Some(pid) = self.selected_pid {
            match terminate_process(pid) {
                ActionResult::Ok => {
                    self.set_status(format!("已结束进程 PID {pid}"), false);
                    self.sample_telemetry();
                }
                ActionResult::AccessDenied => self.set_status("权限不足：请点击右下角「以管理员运行」后重试", true),
                _ => self.set_status("结束进程失败", true),
            }
        } else {
            self.set_status("请先选中一个进程", true);
        }
    }

    fn step_selection(&mut self, delta: isize) {
        if self.tab != Tab::Processes || self.filtered_procs.is_empty() {
            return;
        }
        let cur_idx = self
            .selected_pid
            .and_then(|pid| self.filtered_procs.iter().position(|&i| self.processes[i].pid == pid))
            .unwrap_or(0);
        let next = (cur_idx as isize + delta).clamp(0, self.filtered_procs.len() as isize - 1) as usize;
        let pid = self.processes[self.filtered_procs[next]].pid;
        self.select_pid(pid);
        self.viewport.ensure_row_visible(next);
        self.render();
    }

    fn on_left_down(&mut self, x: f32, y: f32) {
        // Scrollbar thumb or track interaction
        if self.tab != Tab::Performance && self.scrollbar_track.w > 0.0 && self.scrollbar_track.contains(x, y) {
            if self.scrollbar_thumb.h > 0.0 && self.scrollbar_thumb.contains(x, y) {
                self.scrollbar_dragging = true;
                self.scrollbar_drag_offset = y - self.scrollbar_thumb.y;
                unsafe {
                    let _ = SetCapture(self.hwnd);
                }
                self.render();
                return;
            } else if self.scrollbar_thumb.h > 0.0 {
                let usable = (self.scrollbar_track.h - self.scrollbar_thumb.h).max(1.0);
                let frac = ((y - self.scrollbar_track.y - self.scrollbar_thumb.h * 0.5) / usable).clamp(0.0, 1.0);
                self.viewport.set_scroll(frac * self.viewport.max_scroll());
                self.render();
                return;
            }
        }

        let hit = self
            .hit_spots
            .iter()
            .rev()
            .find(|(_, r)| r.contains(x, y))
            .map(|(id, _)| *id);
        self.search_focused = matches!(hit, Some(HitId::SearchBox));

        if let Some(id) = hit {
            match id {
                HitId::SearchBox => {}
                HitId::Tab(t) => {
                    self.tab = t;
                    self.viewport.set_scroll(0.0);
                    if t == Tab::Startup {
                        self.startup_items = list_startup_items();
                    } else if t == Tab::Services {
                        self.services = list_services();
                    }
                    self.rebuild_filters();
                }
                HitId::Kpi(_) => {
                    self.tab = Tab::Performance;
                    self.rebuild_filters();
                }
                HitId::WinMin => unsafe {
                    let _ = ShowWindow(self.hwnd, SW_MINIMIZE);
                },
                HitId::WinMax => unsafe {
                    let cmd = if IsZoomed(self.hwnd).as_bool() {
                        SW_RESTORE
                    } else {
                        SW_MAXIMIZE
                    };
                    let _ = ShowWindow(self.hwnd, cmd);
                    self.refresh_wallpaper_backdrop(false);
                },
                HitId::WinClose => unsafe {
                    let _ = PostMessageW(self.hwnd, WM_CLOSE, WPARAM(0), LPARAM(0));
                },
                HitId::Sort(c) => {
                    if self.sort_col == c {
                        self.sort_desc = !self.sort_desc;
                    } else {
                        self.sort_col = c;
                        self.sort_desc = c != SortCol::Name && c != SortCol::Pid;
                    }
                    self.rebuild_filters();
                }
                HitId::ClearSearch => {
                    self.search.clear();
                    self.rebuild_filters();
                }
                HitId::ActKill => self.trigger_kill_selected(),
                HitId::ActEco => {
                    if let Some(pid) = self.selected_pid {
                        match set_efficiency_mode(pid, true) {
                            ActionResult::Ok => self.set_status(format!("已为 PID {pid} 开启效能模式 (EcoQoS)"), false),
                            ActionResult::AccessDenied => self.set_status("权限不足：请以管理员运行", true),
                            _ => self.set_status("设置效能模式失败", true),
                        }
                    } else {
                        self.set_status("请先选中一个进程", true);
                    }
                }
                HitId::ActLocate => {
                    if let Some(pid) = self.selected_pid {
                        if open_process_location(pid) != ActionResult::Ok {
                            self.set_status("无法读取该系统进程路径（可能需要管理员权限）", true);
                        }
                    } else {
                        self.set_status("请先选中一个进程", true);
                    }
                }
                HitId::ActToggleStartup => {
                    if let Some(ref name) = self.selected_startup.clone() {
                        if let Some(item) = self.startup_items.iter().find(|i| &i.name == name).cloned() {
                            if set_startup_enabled(&item, !item.enabled) {
                                self.startup_items = list_startup_items();
                                self.rebuild_filters();
                                self.set_status(
                                    format!(
                                        "已{}启动项 {}",
                                        if !item.enabled { "启用" } else { "禁用" },
                                        item.name
                                    ),
                                    false,
                                );
                            } else {
                                self.set_status("修改启动项失败（系统级项需管理员权限）", true);
                            }
                        }
                    } else {
                        self.set_status("请先选中一个启动项", true);
                    }
                }
                HitId::ActStartSvc => {
                    if let Some(ref name) = self.selected_service.clone() {
                        if start_service(name) {
                            self.services = list_services();
                            self.rebuild_filters();
                            self.set_status(format!("已请求启动服务 {name}"), false);
                        } else {
                            self.set_status("启动服务失败（需管理员权限）", true);
                        }
                    }
                }
                HitId::ActStopSvc => {
                    if let Some(ref name) = self.selected_service.clone() {
                        if stop_service(name) {
                            self.services = list_services();
                            self.rebuild_filters();
                            self.set_status(format!("已请求停止服务 {name}"), false);
                        } else {
                            self.set_status("停止服务失败（需管理员权限）", true);
                        }
                    }
                }
                HitId::ActElevate => {
                    if relaunch_elevated("") {
                        unsafe {
                            let _ = PostMessageW(self.hwnd, WM_CLOSE, WPARAM(0), LPARAM(0));
                        }
                    } else {
                        self.set_status("已取消 UAC 提权", true);
                    }
                }
                HitId::ActStockTaskMgr => launch_stock_taskmgr(),
            }
            self.render();
            return;
        }

        // Table row selection
        if self.tab != Tab::Performance && self.table_rect.contains(x, y) {
            if let Some(row) = self.viewport.hit_test(y - self.table_rect.y) {
                match self.tab {
                    Tab::Processes => {
                        if let Some(&idx) = self.filtered_procs.get(row) {
                            let pid = self.processes[idx].pid;
                            self.select_pid(pid);
                        }
                    }
                    Tab::Startup => {
                        if let Some(&idx) = self.filtered_startup.get(row) {
                            self.selected_startup = Some(self.startup_items[idx].name.clone());
                        }
                    }
                    Tab::Services => {
                        if let Some(&idx) = self.filtered_services.get(row) {
                            self.selected_service = Some(self.services[idx].name.clone());
                        }
                    }
                    Tab::Performance => {}
                }
                self.render();
            }
        }
    }

    fn on_left_up(&mut self) {
        if self.scrollbar_dragging {
            self.scrollbar_dragging = false;
            unsafe {
                let _ = ReleaseCapture();
            }
            self.render();
        }
    }

    fn on_mouse_move(&mut self, x: f32, y: f32) {
        if self.scrollbar_dragging {
            let usable = (self.scrollbar_track.h - self.scrollbar_thumb.h).max(1.0);
            let frac = ((y - self.scrollbar_track.y - self.scrollbar_drag_offset) / usable).clamp(0.0, 1.0);
            self.viewport.set_scroll(frac * self.viewport.max_scroll());
            self.render();
            return;
        }

        if !self.tracking_mouse {
            let mut tme = TRACKMOUSEEVENT {
                cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: self.hwnd,
                dwHoverTime: 0,
            };
            unsafe {
                let _ = TrackMouseEvent(&mut tme);
            }
            self.tracking_mouse = true;
        }
        let next_hit = self
            .hit_spots
            .iter()
            .rev()
            .find(|(_, r)| r.contains(x, y))
            .map(|(id, _)| *id);
        let next_row = if self.tab != Tab::Performance
            && self.table_rect.contains(x, y)
            && !self.scrollbar_track.contains(x, y)
        {
            self.viewport.hit_test(y - self.table_rect.y)
        } else {
            None
        };
        if next_hit != self.hover_hit || next_row != self.hover_row {
            self.hover_hit = next_hit;
            self.hover_row = next_row;
            self.render();
        }
    }

    fn hit_test_nc(&self, screen_x: i32, screen_y: i32) -> isize {
        let mut pt = POINT { x: screen_x, y: screen_y };
        unsafe {
            let _ = ScreenToClient(self.hwnd, &mut pt);
        }
        let x = pt.x as f32;
        let y = pt.y as f32;
        let w = self.width as f32;
        let h = self.height as f32;
        let b = (7.0 * self.dpi).round();

        let left = x < b;
        let right = x >= w - b;
        let top = y < b;
        let bottom = y >= h - b;

        if top && left {
            return HTTOPLEFT as isize;
        }
        if top && right {
            return HTTOPRIGHT as isize;
        }
        if bottom && left {
            return HTBOTTOMLEFT as isize;
        }
        if bottom && right {
            return HTBOTTOMRIGHT as isize;
        }
        if left {
            return HTLEFT as isize;
        }
        if right {
            return HTRIGHT as isize;
        }
        if top {
            return HTTOP as isize;
        }
        if bottom {
            return HTBOTTOM as isize;
        }

        let title_h = (52.0 * self.dpi).round();
        if y < title_h && !self.hit_spots.iter().any(|(_, r)| r.contains(x, y)) {
            return HTCAPTION as isize;
        }
        HTCLIENT as isize
    }
}

fn lparam_xy(lp: LPARAM) -> (f32, f32) {
    let x = (lp.0 & 0xFFFF) as i16 as f32;
    let y = ((lp.0 >> 16) & 0xFFFF) as i16 as f32;
    (x, y)
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_NCHITTEST {
        let sx = (lp.0 & 0xFFFF) as i16 as i32;
        let sy = ((lp.0 >> 16) & 0xFFFF) as i16 as i32;
        let res = APP.with(|c| c.borrow().as_ref().map(|a| a.hit_test_nc(sx, sy)));
        if let Some(code) = res {
            return LRESULT(code);
        }
    }
    if msg == WM_GETMINMAXINFO {
        let mmi = lp.0 as *mut windows::Win32::UI::WindowsAndMessaging::MINMAXINFO;
        if !mmi.is_null() {
            (*mmi).ptMinTrackSize.x = 840;
            (*mmi).ptMinTrackSize.y = 520;
        }
        return LRESULT(0);
    }

    APP.with(|cell| {
        let Ok(mut guard) = cell.try_borrow_mut() else {
            return;
        };
        let Some(app) = guard.as_mut() else { return };
        match msg {
            WM_TIMER if wp.0 == TIMER_TELEMETRY => {
                app.sample_telemetry();
                app.render();
            }
            WM_MOVE => {
                app.sync_window_origin();
                app.render();
            }
            WM_SIZE => {
                let w = (lp.0 & 0xFFFF) as u32;
                let h = ((lp.0 >> 16) & 0xFFFF) as u32;
                if w > 0 && h > 0 {
                    app.width = w;
                    app.height = h;
                    app.sync_window_origin();
                    let _ = app.surface.resize(w, h);
                    app.render();
                }
            }
            WM_EXITSIZEMOVE | WM_DPICHANGED => {
                app.refresh_wallpaper_backdrop(msg == WM_DPICHANGED);
                app.render();
            }
            WM_MOUSEMOVE => {
                let (x, y) = lparam_xy(lp);
                app.on_mouse_move(x, y);
            }
            WM_MOUSELEAVE => {
                app.tracking_mouse = false;
                app.hover_hit = None;
                app.hover_row = None;
                app.render();
            }
            WM_LBUTTONDOWN => {
                let (x, y) = lparam_xy(lp);
                app.on_left_down(x, y);
            }
            WM_LBUTTONUP => {
                app.on_left_up();
            }
            WM_MOUSEWHEEL => {
                let delta = ((wp.0 >> 16) & 0xFFFF) as i16 as f32;
                app.viewport.scroll_by(-delta / 120.0 * app.viewport.row_height * 3.0);
                app.render();
            }
            WM_CHAR => {
                if let Some(ch) = char::from_u32(wp.0 as u32) {
                    if ch == '\u{8}' {
                        app.search.pop();
                        app.rebuild_filters();
                        app.render();
                    } else if ch == '\u{1b}' {
                        app.search.clear();
                        app.search_focused = false;
                        app.rebuild_filters();
                        app.render();
                    } else if !ch.is_control() && app.search.chars().count() < 48 {
                        app.search.push(ch);
                        app.rebuild_filters();
                        app.render();
                    }
                }
            }
            WM_KEYDOWN => {
                let ctrl = GetKeyState(VK_CONTROL.0 as i32) < 0;
                match wp.0 {
                    0x74 => {
                        // F5
                        app.sample_telemetry();
                        app.startup_items = list_startup_items();
                        app.services = list_services();
                        app.rebuild_filters();
                        app.render();
                    }
                    0x46 if ctrl => {
                        // Ctrl+F
                        app.search_focused = true;
                        app.render();
                    }
                    0x26 => app.step_selection(-1),  // Up
                    0x28 => app.step_selection(1),   // Down
                    0x21 => app.step_selection(-10), // PageUp
                    0x22 => app.step_selection(10),  // PageDown
                    0x2E if !app.search_focused && app.tab == Tab::Processes => {
                        // Delete
                        app.trigger_kill_selected();
                        app.render();
                    }
                    _ => {}
                }
            }
            WM_IPC_ACTIVATE => {
                let _ = ShowWindow(hwnd, SW_RESTORE);
                let _ = SetForegroundWindow(hwnd);
            }
            WM_CLOSE => {
                let _ = DestroyWindow(hwnd);
            }
            WM_DESTROY => {
                PostQuitMessage(0);
            }
            _ => {}
        }
    });

    DefWindowProcW(hwnd, msg, wp, lp)
}

fn create_main_window(visible: bool) -> windows::core::Result<HWND> {
    let disp = Display::primary();
    let w = (1040.0 * disp.scale).round() as i32;
    let h = (680.0 * disp.scale).round() as i32;
    let x = disp.rect.left + (disp.width_px() - w) / 2;
    let y = disp.rect.top + (disp.height_px() - h) / 2;

    unsafe {
        let hinst = GetModuleHandleW(None)?;
        let cls = w!("MacTaskMgrGlassWnd");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: hinst.into(),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: cls,
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);
        let hwnd = CreateWindowExW(
            WS_EX_NOREDIRECTIONBITMAP,
            cls,
            w!("MacTaskMgr"),
            WS_POPUP | WS_THICKFRAME | WS_MINIMIZEBOX | WS_MAXIMIZEBOX | WS_SYSMENU | WS_CLIPCHILDREN,
            x,
            y,
            w,
            h,
            HWND::default(),
            HMENU::default(),
            hinst,
            None,
        )?;
        let corner = DWMWCP_ROUND;
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &corner as *const _ as *const _,
            std::mem::size_of_val(&corner) as u32,
        );
        if visible {
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = SetForegroundWindow(hwnd);
        }
        Ok(hwnd)
    }
}

fn run_smoke_test() -> i32 {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }
    let res = (|| -> Result<(), String> {
        let hwnd = create_main_window(false).map_err(|e| format!("create_main_window: {e}"))?;
        let mut app = TaskMgrApp::new(hwnd, true).map_err(|e| format!("TaskMgrApp::new: {e}"))?;
        std::thread::sleep(Duration::from_millis(80));
        app.sample_telemetry();
        if let Some(&first_idx) = app.filtered_procs.first() {
            let pid = app.processes[first_idx].pid;
            app.select_pid(pid);
        }
        for tab in [Tab::Processes, Tab::Performance, Tab::Startup, Tab::Services] {
            app.tab = tab;
            app.rebuild_filters();
            app.render();
        }
        println!(
            "SMOKE_OK mactaskmgr v2 procs={} cpu={:.1}% ram_gb={:.1} gpu='{}' vram_mb={:.0} startup={} services={}",
            app.processes.len(),
            app.summary.cpu_pct,
            app.summary.ram_total_bytes as f64 / (1024.0 * 1024.0 * 1024.0),
            app.gpu_info.adapter_name,
            app.gpu_info.dedicated_used_bytes as f64 / (1024.0 * 1024.0),
            app.startup_items.len(),
            app.services.len(),
        );
        drop(app);
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        Ok(())
    })();
    unsafe {
        CoUninitialize();
    }
    match res {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("SMOKE_FAIL: {e}");
            1
        }
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--smoke-test") {
        std::process::exit(run_smoke_test());
    }

    // Single-instance check: if MacTaskMgr is already open, focus it in <5ms and exit.
    if try_send(&pipe_path("MacTaskMgr"), &IpcCommand::Activate, 120).is_ok() {
        return;
    }

    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }

    let hwnd = match create_main_window(true) {
        Ok(h) => h,
        Err(e) => {
            eprintln!("MacTaskMgr window error: {e}");
            unsafe { CoUninitialize() };
            return;
        }
    };
    let app = match TaskMgrApp::new(hwnd, false) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("MacTaskMgr init error: {e}");
            unsafe {
                let _ = DestroyWindow(hwnd);
                CoUninitialize();
            }
            return;
        }
    };

    APP.with(|c| {
        *c.borrow_mut() = Some(app);
        if let Some(a) = c.borrow_mut().as_mut() {
            a.render();
        }
    });
    unsafe {
        SetTimer(hwnd, TIMER_TELEMETRY, 1000, None);
    }

    let mut msg = MSG::default();
    unsafe {
        while GetMessageW(&mut msg, HWND::default(), 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    APP.with(|c| {
        *c.borrow_mut() = None;
    });
    unsafe {
        CoUninitialize();
    }
}
