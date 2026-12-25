//! The Dock: 100% GPU-accelerated Direct3D 11 + DirectComposition Liquid Glass plate and mipmapped
//! icons driven by an analytical damped-harmonic spring physics engine (`crate::anim`).
//!
//! Zero per-frame CPU software rendering or `UpdateLayeredWindow` blits: every frame updates closed-form
//! springs (refresh-rate invariant at 60–360 Hz) and submits 2 GPU passes (< 0.15 ms total).

mod frame;
mod groups;
mod input;
mod item;
mod render;
mod tiles;
#[cfg(test)]
mod tests;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tiny_skia::{
    Color, FillRule, FilterQuality, GradientStop, LinearGradient, Paint, Pixmap, PixmapPaint, Point, Rect, SpreadMode,
    Transform,
};
use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{CombineRgn, CreateRectRgn, DeleteObject, SetWindowRgn, HRGN, RGN_OR};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    ReleaseCapture, SetCapture, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT,
};
use windows::Win32::UI::Shell::{
    SHAppBarMessage, ABE_BOTTOM, ABE_LEFT, ABE_RIGHT, ABM_NEW, ABM_QUERYPOS, ABM_REMOVE, ABM_SETPOS, APPBARDATA,
};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::anim::{self, Spring};
use crate::badges;
use crate::config::{Config, DockEdge, APPS_ITEM};
use crate::display::Display;
use crate::dock_gpu::{DockGpu, PlateUniforms};
use crate::dock_wings::{WingBtn, WingCache, WingLayout};
use crate::gfx::{self, Font};
use crate::menu::{self, Anchor, Entry};
use crate::shell::{self, eq_ic, AppWindow, Shell};
use crate::{push, taskbar, tile, Ev};

// Bottom plate geometry at 38 DIP reference size.
const PAD: f64 = 9.0;
const RADIUS: f64 = 26.0;
const PAD_X: f64 = 12.0;

fn slot_gap(edge: DockEdge) -> f64 {
    if edge.vertical() { 0.175 } else { 0.24 }
}
fn icon_pad(edge: DockEdge) -> f64 {
    if edge.vertical() { PAD } else { 13.0 }
}
fn plate_radius(edge: DockEdge) -> f64 {
    if edge.vertical() { RADIUS } else { 20.0 }
}
fn thickness(edge: DockEdge, size: f64) -> f64 {
    size + if edge.vertical() { PAD * 2.0 } else { 23.0 }
}

const CB_APPBAR: u32 = WM_APP + 1;
const WM_WING_MEDIA: u32 = WM_APP + 12;
const TIMER_REFRESH: usize = 1;
const TIMER_DISPLAY: usize = 2;
const TIMER_EDGE: usize = 3;
const TIMER_TOASTS: usize = 4;
const TIMER_BACKDROP: usize = 5;
const TIMER_BACKDROP_RECHECK: usize = 6;
const TIMER_WALLPAPER: usize = 7;
const TIMER_WALLPAPER_SETTLE: usize = 8;
const TIMER_WING_MEDIA: usize = 9;

const BACKDROP_FPS: f64 = 20.0;
const ABN_POSCHANGED: usize = 1;
const ABN_FULLSCREENAPP: usize = 2;
const HSHELL_WINDOWCREATED: usize = 1;
const HSHELL_WINDOWDESTROYED: usize = 2;
const HSHELL_WINDOWACTIVATED: usize = 4;
const HSHELL_REDRAW: usize = 6;
const HSHELL_WINDOWREPLACED: usize = 13;
const HSHELL_RUDEAPPACTIVATED: usize = 0x8004;
const HSHELL_FLASH: usize = 0x8006;
const SPI_SETDESKWALLPAPER: usize = 0x14;
const TRASH: &str = "shell:RecycleBinFolder";
const WM_MOUSELEAVE: u32 = 0x02A3;
const ATTENTION_HOP: f64 = 0.50;
const ATTENTION_CYCLE: f64 = 1.10;
const LAUNCH_PERIOD: f64 = 0.60;
const PICKER_DWELL: f64 = 0.36;
const SPRING_DWELL: f64 = 0.80;
const EDGE_MS: u32 = 50;
const FS_DWELL: f64 = 0.25;
const MAX_DOTS: usize = 3;
const DOT_STEP: f64 = 6.5;

// ------------------------------------------------------------------ window messages → events

pub enum DockEv {
    Wake,
    Down,
    Up,
    RightUp,
    MiddleUp,
    Refresh,
    DisplayChanged,
    DisplaySettled,
    Edge,
    Toasts,
    Wallpaper,
    WallpaperCheck,
    WallpaperSettle,
    Flash(isize),
    WingMedia,
    WingMediaReady,
    AppBar(usize, isize),
    Backdrop(bool),
    BackdropFirst,
    BackdropTick,
    BackdropReady,
    BackdropRecheck,
    DragFiles(bool),
    DropFiles(Vec<String>, i32, i32),
    PickerPick(isize),
}

pub enum Act {
    Fullscreen,
    DockClick { front: HWND, wins: Vec<HWND>, active: bool },
    Minimize { fg: HWND, wins: Vec<HWND> },
    Restore { front: HWND, minimized: Vec<HWND> },
    OpenSettings,
    OpenApps,
    OpenClipboard,
    OpenSysMon,
    RecallWeChat(crate::wechat::Session),
}

thread_local! {
    static TRACKING: std::cell::Cell<isize> = const { std::cell::Cell::new(0) };
    static PRIMARY_HWND: std::cell::Cell<isize> = const { std::cell::Cell::new(0) };
    static SHELLHOOK: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    static SHELLHOOK_OK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn ev(h: HWND, e: DockEv) {
    push(Ev::Dock(h, e));
}

fn request_close(targets: &[(isize, u32)]) {
    let mut rejected = false;
    for &(h_raw, pid) in targets {
        let hwnd = HWND(h_raw as *mut _);
        if pid == 0 || shell::window_pid(hwnd) != pid {
            continue;
        }
        if unsafe { PostMessageW(hwnd, WM_SYSCOMMAND, WPARAM(SC_CLOSE as usize), LPARAM(0)) }.is_err() {
            rejected = true;
        }
    }
    if rejected {
        crate::alert::warn(
            crate::i18n::t("Dock"),
            crate::i18n::t("Windows could not deliver the close request. Quit from the app instead."),
        );
    }
}

fn tab_app(exe: &str) -> bool {
    matches!(
        exe.rsplit(['/', '\\']).next().unwrap_or("").to_ascii_lowercase().as_str(),
        "chrome.exe"
            | "msedge.exe"
            | "firefox.exe"
            | "brave.exe"
            | "vivaldi.exe"
            | "opera.exe"
            | "code.exe"
            | "code - insiders.exe"
            | "cursor.exe"
            | "trae.exe"
            | "trae cn.exe"
            | "windsurf.exe"
            | "notepad++.exe"
            | "sublime_text.exe"
            | "zed.exe"
    )
}

fn close_tab(h: HWND, pid: u32) {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, VIRTUAL_KEY,
        VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT,
    };
    if pid == 0 || shell::window_pid(h) != pid || unsafe { IsHungAppWindow(h) }.as_bool() {
        return;
    }
    shell::activate(h);
    unsafe {
        if [VK_SHIFT, VK_MENU, VK_CONTROL, VK_LWIN, VK_RWIN].iter().any(|k| GetAsyncKeyState(k.0 as i32) < 0) {
            return;
        }
        if GetForegroundWindow() == h && shell::window_pid(h) == pid && !IsIconic(h).as_bool() {
            let stroke = |vk, up| INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VIRTUAL_KEY(vk),
                        dwFlags: if up { KEYEVENTF_KEYUP } else { Default::default() },
                        ..Default::default()
                    },
                },
            };
            let key = b'W' as u16;
            let seq = [stroke(VK_CONTROL.0, false), stroke(key, false), stroke(key, true), stroke(VK_CONTROL.0, true)];
            SendInput(&seq, std::mem::size_of::<INPUT>() as i32);
        }
    }
}

fn pointer_free() -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON, VK_MBUTTON, VK_RBUTTON};
    unsafe {
        if [VK_LBUTTON, VK_RBUTTON, VK_MBUTTON].iter().any(|k| GetAsyncKeyState(k.0 as i32) < 0) {
            return false;
        }
        let mut ci = CURSORINFO { cbSize: std::mem::size_of::<CURSORINFO>() as u32, ..Default::default() };
        if GetCursorInfo(&mut ci).is_ok() && (ci.flags.0 & CURSOR_SHOWING.0 == 0 || ci.hCursor.is_invalid()) {
            return false;
        }
        let mut clip = RECT::default();
        if GetClipCursor(&mut clip).is_ok() {
            let (x, y) = (GetSystemMetrics(SM_XVIRTUALSCREEN), GetSystemMetrics(SM_YVIRTUALSCREEN));
            let (w, h) = (GetSystemMetrics(SM_CXVIRTUALSCREEN), GetSystemMetrics(SM_CYVIRTUALSCREEN));
            if clip.left > x || clip.top > y || clip.right < x + w || clip.bottom < y + h {
                return false;
            }
        }
        true
    }
}

fn shift_down() -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_SHIFT};
    unsafe { GetAsyncKeyState(VK_SHIFT.0 as i32) < 0 }
}

unsafe extern "system" fn wndproc(h: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_NCHITTEST => return LRESULT(HTCLIENT as isize),
        WM_MOUSEMOVE => {
            if TRACKING.get() != h.0 as isize {
                let mut t = TRACKMOUSEEVENT {
                    cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: h,
                    dwHoverTime: 0,
                };
                let _ = TrackMouseEvent(&mut t);
                TRACKING.set(h.0 as isize);
            }
            ev(h, DockEv::Wake);
        }
        WM_MOUSELEAVE => {
            if TRACKING.get() == h.0 as isize {
                TRACKING.set(0);
            }
            ev(h, DockEv::Wake);
        }
        WM_LBUTTONDOWN => ev(h, DockEv::Down),
        WM_LBUTTONUP => ev(h, DockEv::Up),
        WM_RBUTTONUP => ev(h, DockEv::RightUp),
        WM_MBUTTONUP => ev(h, DockEv::MiddleUp),
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        WM_TIMER => match w.0 {
            TIMER_REFRESH => ev(h, DockEv::Refresh),
            TIMER_DISPLAY => ev(h, DockEv::DisplaySettled),
            TIMER_EDGE => ev(h, DockEv::Edge),
            TIMER_TOASTS => ev(h, DockEv::Toasts),
            TIMER_WALLPAPER => ev(h, DockEv::WallpaperCheck),
            TIMER_WALLPAPER_SETTLE => ev(h, DockEv::WallpaperSettle),
            TIMER_BACKDROP_RECHECK => {
                let _ = KillTimer(h, TIMER_BACKDROP_RECHECK);
                ev(h, DockEv::BackdropRecheck);
            }
            TIMER_BACKDROP => {
                let _ = KillTimer(h, TIMER_BACKDROP);
                ev(h, DockEv::BackdropTick);
            }
            TIMER_WING_MEDIA => ev(h, DockEv::WingMedia),
            _ => {}
        },
        WM_WING_MEDIA => ev(h, DockEv::WingMediaReady),
        WM_DISPLAYCHANGE => ev(h, DockEv::DisplayChanged),
        WM_POWERBROADCAST if matches!(w.0, 7 | 18) => {
            ev(h, DockEv::DisplayChanged);
            return LRESULT(1);
        }
        WM_DPICHANGED => {
            ev(h, DockEv::DisplayChanged);
            return LRESULT(0);
        }
        WM_SETTINGCHANGE if w.0 == SPI_SETDESKWALLPAPER => ev(h, DockEv::Wallpaper),
        CB_APPBAR => ev(h, DockEv::AppBar(w.0, l.0)),
        crate::backdrop::WM_BACKDROP if w.0 == 3 => ev(h, DockEv::BackdropFirst),
        crate::backdrop::WM_BACKDROP if w.0 == 2 => ev(h, DockEv::BackdropReady),
        crate::backdrop::WM_BACKDROP => ev(h, DockEv::Backdrop(w.0 == 1)),
        crate::picker::WM_PICKER_PICK => ev(h, DockEv::PickerPick(w.0 as isize)),
        crate::picker::WM_DOCK_REFRESH => ev(h, DockEv::Refresh),
        crate::win_takeover::WM_TAKEOVER_ACT => {
            crate::handle_takeover_act(w.0);
            return LRESULT(0);
        }
        crate::alert::WM_ALERT_WAKE => {
            crate::push(crate::Ev::AlertWake);
            return LRESULT(0);
        }
        WM_HOTKEY => {
            crate::handle_hotkey(w.0);
            return LRESULT(0);
        }
        WM_ENDSESSION if w.0 != 0 => {
            crate::tray::restore_on_panic();
            taskbar::restore(false);
            crate::genie::restore_system_animation();
            crate::win_takeover::restore_policies();
        }
        WM_DESTROY => {
            if PRIMARY_HWND.get() == h.0 as isize {
                PostQuitMessage(0);
            }
        }
        m if m != 0 && m == SHELLHOOK.get() => {
            if w.0 == HSHELL_FLASH {
                ev(h, DockEv::Flash(l.0));
            } else if matches!(
                w.0,
                HSHELL_WINDOWCREATED
                    | HSHELL_WINDOWDESTROYED
                    | HSHELL_WINDOWACTIVATED
                    | HSHELL_RUDEAPPACTIVATED
                    | HSHELL_WINDOWREPLACED
                    | HSHELL_REDRAW
            ) {
                ev(h, DockEv::Refresh);
            }
        }
        _ => {}
    }
    DefWindowProcW(h, msg, w, l)
}

pub fn create_window() -> HWND {
    unsafe {
        let hinst = GetModuleHandleW(None).unwrap();
        let class = w!("MacDockGpuWnd");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: hinst.into(),
            lpszClassName: class,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            ..Default::default()
        };
        RegisterClassW(&wc);
        // Zero redirection bitmap: DWM composes our D3D11 DirectComposition swap chain straight from VRAM.
        CreateWindowExW(
            WS_EX_NOREDIRECTIONBITMAP | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE,
            class,
            w!("Dock"),
            WS_POPUP,
            0,
            0,
            1,
            1,
            HWND::default(),
            HMENU::default(),
            hinst,
            None,
        )
        .unwrap()
    }
}


use item::*;
use tiles::*;
pub(crate) use item::release_unused_icons;
pub use item::primary_screen;
pub(crate) use tiles::shell_tiles_stale;

// ------------------------------------------------------------------ the dock

pub struct Dock {
    pub hwnd: HWND,
    pub cfg: Config,
    pub display: Display,
    pub config_dirty: bool,
    shell: Shell,
    pub dpi: f64,
    screen_w: f64,
    screen_h: f64,
    fit_b: f64,
    win_w: f64,
    win_h: f64,
    placed_rect: (i32, i32, i32, i32),
    placed_hit_rect: (i32, i32, i32, i32),
    placed_hit_rects: Vec<RECT>,

    items: Vec<Item>,
    icons: HashMap<String, (String, Option<Rc<Pixmap>>)>,
    gpu: Option<DockGpu>,
    drawn_hash: u64,

    // Bottom Dock Clear Liquid Glass wing capsules (Left: Music, Right: Desktop / Snip / Lock)
    wing_layout: WingLayout,
    wing_expand: Spring,
    wing_hover: Option<WingBtn>,
    wing_capsule_hover: Option<usize>,
    wing_pressed: Option<WingBtn>,
    wing_cache: WingCache,
    wing_media: Option<crate::music::Media>,
    wing_dark_ink: [bool; 2],

    // Wallpaper & optional live window backdrop (blurred on change, uploaded once to GPU)
    glass: Option<Pixmap>,
    glass_map: (f32, f32, f32, f32),
    system_dark: bool,
    wall_settle: u8,
    wall_sig: (u64, u8),
    backdrop: Option<crate::backdrop::Backdrop>,
    backdrop_gen: u64,
    bd_due: (bool, bool),
    bd_last: f64,
    bd_timer: bool,
    wall_strip: Option<(RECT, usize, Pixmap)>,
    behind: Option<(RECT, u64, usize, Pixmap)>,

    missing_pins: HashSet<String>,
    label: Option<(String, crate::dwrite::GlyphMask)>,
    label_ver: u64,
    label_uploaded_ver: u64,
    wing_tex_sig: [usize; 2],
    label_alpha: Spring,
    label_x: Spring,
    label_y: Spring,
    label_w: Spring,
    label_h: f64,
    menu_up: bool,
    drag_files: bool,
    hovered: Option<usize>,

    plate_left: f64,
    plate_w: f64,
    focus_shift: Spring,
    lens_x: Spring,
    lens_power: Spring,
    lens_active: bool,
    seps: Vec<f64>,

    groups: groups::Groups,
    running_now: HashMap<String, serde_json::Value>,
    clock: Instant,
    last_t: f64,
    pub awake: bool,
    hidden: bool,
    fullscreen: bool,
    fs_edge_since: Option<Instant>,
    sig_hash: u64,
    refreshes: u32,
    appbar: bool,
    reserved: Option<RECT>,

    // Auto-hide spring
    hide: Spring,
    peek_until: Instant,
    last_near: Instant,
    last_cross: Option<f64>,

    // Press & Drag with pendulum tilt
    pressed: Option<String>,
    press_pt: (f64, f64),
    dragging: bool,
    drag_out: bool,
    drag_x: f64,
    drag_last_x: f64,
    drag_tilt: Spring,
    pub last_app: HWND,

    // Badges & picker
    seen: Option<badges::Seen>,
    look_pending: bool,
    toasts: Arc<Vec<(u32, String, i64)>>,
    picker_hover: Option<(String, Instant, bool)>,
    spring: Option<(String, Instant, bool)>,

    // Shell tiles (Trash + Downloads)
    tiles_seen: u64,
    dl_dir: Option<String>,
    dl_icon: Option<Rc<Pixmap>>,
    trash_icon: Option<Rc<Pixmap>>,
}

impl Dock {
    fn main_dock(&self) -> bool {
        self.display.primary
    }

    fn persist(&mut self) {
        self.config_dirty = true;
        self.cfg.save();
    }

    fn edge(&self) -> DockEdge {
        if self.main_dock() {
            DockEdge::parse(&self.cfg.dock_position)
        } else {
            DockEdge::Bottom
        }
    }

    fn b(&self) -> f64 {
        self.cfg.icon_size.min(self.fit_b)
    }

    fn gap(&self) -> f64 {
        (self.b() * slot_gap(self.edge())).floor()
    }

    fn along_pad(&self) -> f64 {
        if self.edge().vertical() { PAD } else { PAD_X }
    }

    fn bottom_gap(&self) -> f64 {
        self.cfg.dock_gap
    }

    fn plate_h(&self) -> f64 {
        thickness(self.edge(), self.b())
    }

    fn icon_px(&self) -> u32 {
        (self.cfg.icon_size * self.cfg.magnify * self.dpi).ceil().clamp(64.0, 256.0) as u32
    }

    pub fn pour(&self) -> crate::genie::Pour {
        match self.edge() {
            DockEdge::Bottom => crate::genie::Pour::Down,
            DockEdge::Left => crate::genie::Pour::Left,
            DockEdge::Right => crate::genie::Pour::Right,
        }
    }

    fn along(&self, mx: f64, my: f64) -> f64 {
        if self.edge().vertical() { my } else { mx }
    }

    fn along_limit(&self) -> f64 {
        if self.edge().vertical() {
            self.screen_h
        } else {
            self.screen_w
        }
    }

    fn win_x(&self) -> f64 {
        let left = self.display.rect.left as f64 / self.dpi;
        match self.edge() {
            DockEdge::Bottom => left + (self.screen_w - self.win_w) / 2.0,
            DockEdge::Left => left,
            DockEdge::Right => left + self.screen_w - self.win_w,
        }
    }

    fn win_y(&self) -> f64 {
        let top = self.display.rect.top as f64 / self.dpi;
        match self.edge() {
            DockEdge::Bottom => top + self.screen_h - self.win_h,
            DockEdge::Left | DockEdge::Right => top + (self.screen_h - self.win_h) / 2.0,
        }
    }

    fn slide(&self) -> f64 {
        self.hide.value * (self.plate_h() + self.bottom_gap() + 18.0)
    }

    fn slide_offset(&self) -> (f64, f64) {
        let s = self.slide();
        match self.edge() {
            DockEdge::Bottom => (0.0, s),
            DockEdge::Left => (-s, 0.0),
            DockEdge::Right => (s, 0.0),
        }
    }

    fn plate_box(&self) -> (f64, f64, f64, f64) {
        let ph = self.plate_h();
        let g = self.bottom_gap();
        match self.edge() {
            DockEdge::Bottom => (self.plate_left, self.win_h - g - ph, self.plate_w, ph),
            DockEdge::Left => (g, self.plate_left, ph, self.plate_w),
            DockEdge::Right => (self.win_w - g - ph, self.plate_left, ph, self.plate_w),
        }
    }

    fn icon_xy(&self, along: f64, size: f64, bounce: f64) -> (f64, f64) {
        let (px, py, pw, ph) = self.plate_box();
        let edge = self.edge();
        let outer = match edge {
            DockEdge::Bottom => py + ph,
            DockEdge::Left => px,
            DockEdge::Right => px + pw,
        };
        let cross = crate::config::icon_cross(edge, outer, icon_pad(edge), size, bounce);
        match edge {
            DockEdge::Bottom => (along, cross),
            DockEdge::Left | DockEdge::Right => (cross, along),
        }
    }

    fn icon_screen(&self, along: f64, size: f64) -> (f64, f64, f64, f64) {
        let (ix, iy) = self.icon_xy(along, size, 0.0);
        (self.win_x() + ix, self.win_y() + iy, size, size)
    }

    fn menu_anchor(&self, i: usize) -> Anchor {
        let it = &self.items[i];
        let (sx, sy, w, h) = self.icon_screen(it.pos_x.value, it.size);
        let d = self.dpi;
        match self.edge() {
            DockEdge::Bottom => Anchor::Above(((sx + w / 2.0) * d).round() as i32, (sy * d).round() as i32 - 8),
            DockEdge::Left => Anchor::Beside {
                x: ((sx + w) * d).round() as i32 + 8,
                y: ((sy + h / 2.0) * d).round() as i32,
                rightward: true,
            },
            DockEdge::Right => Anchor::Beside {
                x: (sx * d).round() as i32 - 8,
                y: ((sy + h / 2.0) * d).round() as i32,
                rightward: false,
            },
        }
    }

    fn at_bottom_edge(&self) -> bool {
        let mut p = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut p);
        }
        let r = self.display.rect;
        if p.x < r.left || p.x >= r.right || p.y < r.top || p.y >= r.bottom {
            return false;
        }
        match self.edge() {
            DockEdge::Bottom => p.y >= r.bottom - 2,
            DockEdge::Left => p.x <= r.left + 2,
            DockEdge::Right => p.x >= r.right - 2,
        }
    }

    pub fn new(hwnd: HWND, cfg: Config, display: Display) -> Dock {
        let (screen_w, screen_h, dpi) = display.dimensions();
        let now = Instant::now();
        let seen = cfg.badges.then(badges::Seen::load);
        let gpu = DockGpu::new().ok();
        Dock {
            hwnd,
            cfg,
            display,
            config_dirty: false,
            shell: Shell::default(),
            dpi,
            screen_w,
            screen_h,
            fit_b: f64::MAX,
            win_w: 1.0,
            win_h: 1.0,
            placed_rect: (0, 0, 0, 0),
            placed_hit_rect: (0, 0, 0, 0),
            placed_hit_rects: Vec::new(),
            items: Vec::new(),
            icons: HashMap::new(),
            gpu,
            drawn_hash: 0,
            wing_layout: WingLayout::default(),
            wing_expand: Spring::new(0.0),
            wing_hover: None,
            wing_capsule_hover: None,
            wing_pressed: None,
            wing_cache: WingCache::default(),
            wing_media: None,
            wing_dark_ink: [false; 2],
            glass: None,
            glass_map: (1.0, 1.0, 0.0, 0.0),
            system_dark: crate::sysctl::system_dark(),
            wall_settle: 0,
            wall_sig: (0, 0),
            backdrop: None,
            backdrop_gen: 0,
            bd_due: (false, false),
            bd_last: -1.0,
            bd_timer: false,
            wall_strip: None,
            behind: None,
            missing_pins: HashSet::new(),
            label: None,
            label_ver: 0,
            label_uploaded_ver: 0,
            wing_tex_sig: [0, 0],
            label_alpha: Spring::new(0.0),
            label_x: Spring::new(0.0),
            label_y: Spring::new(0.0),
            label_w: Spring::new(0.0),
            label_h: 0.0,
            menu_up: false,
            drag_files: false,
            hovered: None,
            plate_left: 0.0,
            plate_w: 0.0,
            focus_shift: Spring::new(0.0),
            lens_x: Spring::new(0.0),
            lens_power: Spring::new(0.0),
            lens_active: false,
            seps: Vec::new(),
            groups: groups::Groups::default(),
            running_now: HashMap::new(),
            clock: now,
            last_t: 0.0,
            awake: true,
            hidden: false,
            fullscreen: false,
            fs_edge_since: None,
            sig_hash: 0,
            refreshes: 0,
            appbar: false,
            reserved: None,
            hide: Spring::new(0.0),
            peek_until: now,
            last_near: now,
            last_cross: None,
            pressed: None,
            press_pt: (0.0, 0.0),
            dragging: false,
            drag_out: false,
            drag_x: 0.0,
            drag_last_x: 0.0,
            drag_tilt: Spring::new(0.0),
            last_app: HWND::default(),
            seen,
            look_pending: false,
            toasts: Arc::new(Vec::new()),
            picker_hover: None,
            spring: None,
            tiles_seen: 0,
            dl_dir: None,
            dl_icon: None,
            trash_icon: None,
        }
    }

    pub fn start(&mut self) {
        if self.main_dock() {
            PRIMARY_HWND.set(self.hwnd.0 as isize);
        }
        unsafe {
            if SHELLHOOK.get() == 0 {
                SHELLHOOK.set(RegisterWindowMessageW(w!("SHELLHOOK")));
            }
            if RegisterShellHookWindow(self.hwnd).as_bool() {
                SHELLHOOK_OK.set(true);
            }
        }
        self.load_frost();
        if !self.cfg.dock_transparent && self.cfg.live_glass {
            self.backdrop = crate::backdrop::Backdrop::new(self.hwnd, self.main_dock());
        }
        self.refresh(true);
        self.fit_icons();
        self.fit_window();
        if !self.cfg.auto_hide {
            self.reserve();
        }
        self.frame();
        if let Some(g) = &self.gpu {
            g.show();
        }
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
            let base_ms = if SHELLHOOK_OK.get() { 3000 } else { 700 };
            SetTimer(self.hwnd, TIMER_REFRESH, base_ms, None);
            if self.cfg.badges {
                SetTimer(self.hwnd, TIMER_TOASTS, 3000, None);
            }
            if self.main_dock() {
                SetTimer(self.hwnd, TIMER_WALLPAPER, 4000, None);
            }
        }
        self.poll_wing_media();
        self.sync_edge_timer();
    }

    pub fn shutdown(&mut self) {
        self.unreserve();
        self.backdrop = None;
        self.gpu = None;
        unsafe {
            let _ = DeregisterShellHookWindow(self.hwnd);
        }
    }

    pub fn wake(&mut self) {
        if !self.awake {
            self.last_t = self.clock.elapsed().as_secs_f64();
            self.awake = true;
        }
    }

    fn sync_edge_timer(&self) {
        unsafe {
            if self.cfg.auto_hide || (self.fullscreen && self.cfg.fullscreen_reveal) {
                SetTimer(self.hwnd, TIMER_EDGE, EDGE_MS, None);
            } else {
                let _ = KillTimer(self.hwnd, TIMER_EDGE);
            }
        }
    }

    fn reserve(&mut self) {
        if self.cfg.auto_hide || self.fullscreen {
            return;
        }
        let edge = self.edge();
        let thickness_px = ((self.plate_h() + self.bottom_gap() + 4.0) * self.dpi).round() as i32;
        let r = self.display.rect;
        let mut rc = match edge {
            DockEdge::Bottom => RECT { left: r.left, top: r.bottom - thickness_px, right: r.right, bottom: r.bottom },
            DockEdge::Left => RECT { left: r.left, top: r.top, right: r.left + thickness_px, bottom: r.bottom },
            DockEdge::Right => RECT { left: r.right - thickness_px, top: r.top, right: r.right, bottom: r.bottom },
        };
        let uedge = match edge {
            DockEdge::Bottom => ABE_BOTTOM,
            DockEdge::Left => ABE_LEFT,
            DockEdge::Right => ABE_RIGHT,
        };
        let mut abd = APPBARDATA {
            cbSize: std::mem::size_of::<APPBARDATA>() as u32,
            hWnd: self.hwnd,
            uCallbackMessage: CB_APPBAR,
            uEdge: uedge,
            rc,
            ..Default::default()
        };
        unsafe {
            if !self.appbar {
                if SHAppBarMessage(ABM_NEW, &mut abd) == 0 {
                    return;
                }
                self.appbar = true;
            }
            SHAppBarMessage(ABM_QUERYPOS, &mut abd);
            match edge {
                DockEdge::Bottom => abd.rc.top = abd.rc.bottom - thickness_px,
                DockEdge::Left => abd.rc.right = abd.rc.left + thickness_px,
                DockEdge::Right => abd.rc.left = abd.rc.right - thickness_px,
            }
            rc = abd.rc;
            SHAppBarMessage(ABM_SETPOS, &mut abd);
        }
        self.reserved = Some(rc);
    }

    fn unreserve(&mut self) {
        if !self.appbar {
            return;
        }
        let mut abd = APPBARDATA {
            cbSize: std::mem::size_of::<APPBARDATA>() as u32,
            hWnd: self.hwnd,
            ..Default::default()
        };
        unsafe {
            SHAppBarMessage(ABM_REMOVE, &mut abd);
        }
        self.appbar = false;
        self.reserved = None;
    }

    pub fn shell_restarted(&mut self) {
        self.appbar = false;
        self.reserved = None;
        if !self.cfg.auto_hide && !self.fullscreen {
            self.reserve();
        }
        self.load_frost();
        self.wake();
    }

    pub fn ensure_reservation(&mut self) {
        if !self.cfg.auto_hide && !self.fullscreen && !self.appbar {
            self.reserve();
        }
    }

    pub fn auto_hide(&self) -> bool {
        self.cfg.auto_hide
    }

    pub fn update_config(&mut self, f: impl FnOnce(&mut Config)) -> &Config {
        f(&mut self.cfg);
        self.persist();
        &self.cfg
    }

    pub fn mirror_config(&mut self, cfg: &Config, relayout: bool) {
        let old = self.cfg.clone();
        self.cfg = cfg.clone();
        self.settings_changed(&old, relayout);
    }

    pub fn config(&self) -> &Config {
        &self.cfg
    }

    pub fn settings_changed(&mut self, old: &Config, relayout: bool) {
        if old.auto_hide != self.cfg.auto_hide {
            if self.cfg.auto_hide {
                self.unreserve();
                self.last_near = Instant::now();
            } else {
                self.reserve();
            }
            self.sync_edge_timer();
        }
        if old.dock_position != self.cfg.dock_position {
            self.unreserve();
            self.fit_b = f64::MAX;
            self.load_frost();
            self.fit_icons();
            self.fit_window();
            if !self.cfg.auto_hide {
                self.reserve();
            }
            self.sync_edge_timer();
        }
        if old.live_glass != self.cfg.live_glass || old.dock_transparent != self.cfg.dock_transparent {
            let need_backdrop = !self.cfg.dock_transparent && self.cfg.live_glass;
            self.backdrop = need_backdrop.then(|| crate::backdrop::Backdrop::new(self.hwnd, self.main_dock())).flatten();
            if self.cfg.dock_transparent {
                self.glass = None;
                self.wall_strip = None;
                self.behind = None;
            } else if old.dock_transparent {
                self.load_frost();
            }
            self.behind = None;
            self.backdrop_gen += 1;
            self.drawn_hash = 0;
        }
        if old.badges != self.cfg.badges {
            unsafe {
                if self.cfg.badges {
                    self.seen = Some(badges::Seen::load());
                    SetTimer(self.hwnd, TIMER_TOASTS, 3000, None);
                } else {
                    let _ = KillTimer(self.hwnd, TIMER_TOASTS);
                    self.seen = None;
                    for it in &mut self.items {
                        it.badge = 0;
                    }
                }
            }
        }
        if old.icon_size != self.cfg.icon_size || old.magnify != self.cfg.magnify || old.icon_tiles != self.cfg.icon_tiles {
            self.look_pending = true;
            self.fit_icons();
            self.fit_window();
            if old.icon_size != self.cfg.icon_size {
                self.load_frost();
            }
            if !self.cfg.auto_hide {
                self.reserve();
            }
        }
        if relayout && self.look_pending {
            self.look_pending = false;
            self.icons.clear();
            for i in 0..self.items.len() {
                if !self.items[i].trash && !self.items[i].stack {
                    let key = self.items[i].key.clone();
                    let spec = self.items[i].launch.clone().or_else(|| self.items[i].exe.clone()).unwrap_or_default();
                    let exe = self.items[i].exe.clone();
                    let icon = self.app_icon(&key, &spec, exe.as_deref());
                    self.items[i].icon = icon;
                    self.items[i].reflection = None;
                }
            }
            shell_tiles_stale();
        }
        if old.dock_gap != self.cfg.dock_gap {
            self.fit_window();
            self.load_frost();
            if !self.cfg.auto_hide {
                self.reserve();
            }
        }
        if old.show_recents != self.cfg.show_recents || old.downloads_stack != self.cfg.downloads_stack {
            self.refresh(false);
        }
        if old.fullscreen_reveal != self.cfg.fullscreen_reveal {
            self.sync_edge_timer();
        }
        self.drawn_hash = 0;
        self.wake();
    }

    pub fn set_auto_hide(&mut self, on: bool) {
        if self.cfg.auto_hide == on {
            return;
        }
        let old = self.cfg.clone();
        self.cfg.auto_hide = on;
        self.persist();
        self.settings_changed(&old, true);
    }

    pub fn peek(&mut self, seconds: f64) {
        self.peek_until = Instant::now() + Duration::from_secs_f64(seconds);
        if self.hidden && !self.fullscreen {
            self.reveal();
        }
        self.wake();
    }

    pub fn place_on(&mut self, display: Display) {
        if self.display == display {
            return;
        }
        self.unreserve();
        self.display = display;
        self.apply_display();
    }

    pub fn apply_display(&mut self) {
        let (sw, sh, dpi) = self.display.dimensions();
        self.screen_w = sw;
        self.screen_h = sh;
        self.dpi = dpi;
        self.fit_b = f64::MAX;
        self.placed_rect = (0, 0, 0, 0);
        self.placed_hit_rect = (0, 0, 0, 0);
        self.placed_hit_rects.clear();
        self.wing_cache.clear();
        self.icons.clear();
        self.load_frost();
        self.refresh(true);
        self.fit_icons();
        self.fit_window();
        if !self.cfg.auto_hide && !self.fullscreen {
            self.reserve();
        }
        self.drawn_hash = 0;
        self.wake();
    }

    fn load_frost(&mut self) {
        if self.cfg.dock_transparent {
            self.glass = None;
            self.wall_strip = None;
            self.behind = None;
            self.backdrop_gen += 1;
            self.drawn_hash = 0;
            return;
        }
        let sig = gfx::wallpaper_sig();
        self.wall_sig = (sig, 0);
        let band_px = ((self.plate_h() + self.bottom_gap() + 64.0) * self.dpi).ceil().max(180.0) as u32;
        if let Some((pm, map)) = gfx::wallpaper_band(self.display.rect, self.edge(), band_px) {
            self.glass = Some(pm);
            self.glass_map = map;
        }
        self.wall_strip = None;
        self.behind = None;
        self.backdrop_gen += 1;
        self.drawn_hash = 0;
    }

    pub fn check_wallpaper(&mut self, sig: u64) {
        if self.cfg.dock_transparent {
            return;
        }
        if sig != self.wall_sig.0 {
            self.load_frost();
            self.wake();
        }
    }

    pub fn set_fullscreen(&mut self, on: bool) {
        if self.fullscreen == on {
            return;
        }
        self.fullscreen = on;
        if on {
            self.unreserve();
            if self.hide.value >= 0.99 || self.cfg.reduce_motion {
                self.conceal();
            } else {
                self.last_near = Instant::now() - Duration::from_secs(10);
                self.wake();
            }
        } else {
            self.fs_edge_since = None;
            if self.hidden {
                self.reveal();
            }
            if !self.cfg.auto_hide {
                self.reserve();
            }
            self.wake();
        }
        self.sync_edge_timer();
    }

    fn conceal(&mut self) {
        crate::picker::hide();
        if self.pressed.take().is_some() {
            unsafe {
                let _ = ReleaseCapture();
            }
        }
        self.dragging = false;
        self.hovered = None;
        self.picker_hover = None;
        self.label_alpha.snap(0.0);
        self.hidden = true;
        self.hide.snap(1.0);
        self.drawn_hash = 0;
        if let Some(g) = &self.gpu {
            g.hide();
        }
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_HIDE);
            SetTimer(self.hwnd, TIMER_REFRESH, 3000, None);
        }
        self.awake = false;
    }

    fn reveal(&mut self) {
        self.hidden = false;
        self.drawn_hash = 0;
        unsafe {
            let base_ms = if SHELLHOOK_OK.get() { 3000 } else { 700 };
            SetTimer(self.hwnd, TIMER_REFRESH, base_ms, None);
        }
        self.refresh(false);
        self.wake();
        self.frame();
        if self.hidden {
            return;
        }
        if let Some(g) = &self.gpu {
            g.show();
        }
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
            let _ = SetWindowPos(self.hwnd, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        }
        crate::ensure_no_activate(self.hwnd);
    }

    fn fs_edge_poll(&mut self) {
        if !(self.fullscreen && self.cfg.fullscreen_reveal) {
            return;
        }
        if !(self.at_bottom_edge() && pointer_free()) {
            self.fs_edge_since = None;
            return;
        }
        let since = *self.fs_edge_since.get_or_insert_with(Instant::now);
        if since.elapsed().as_secs_f64() < FS_DWELL {
            return;
        }
        self.fs_edge_since = None;
        if shell::exclusive_fullscreen() {
            return;
        }
        self.last_near = Instant::now();
        self.reveal();
    }

    // -------------------------------------------------------------- events

    pub fn on_foreground(&mut self, h: HWND) {
        if !h.0.is_null() {
            self.last_app = h;
            if self.items.iter().any(|it| it.launching) && shell::window_pid(h) != std::process::id() {
                self.refresh(false);
            }
            self.update_badges();
        }
    }

    pub fn handle(&mut self, e: DockEv) -> Option<Act> {
        match e {
            DockEv::Wake => self.wake(),
            DockEv::Down => self.on_down(),
            DockEv::Up => return self.on_up(),
            DockEv::RightUp => return self.context_menu(),
            DockEv::MiddleUp => {
                if let Some(i) = self.app_under_pointer() {
                    self.open_new_window(i);
                }
            }
            DockEv::Refresh => {
                if !self.hidden {
                    use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
                    let mut info = LASTINPUTINFO {
                        cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32,
                        ..Default::default()
                    };
                    unsafe {
                        let idle = GetLastInputInfo(&mut info).as_bool()
                            && windows::Win32::System::SystemInformation::GetTickCount().wrapping_sub(info.dwTime) > 12_000;
                        let deep = idle
                            && windows::Win32::System::SystemInformation::GetTickCount().wrapping_sub(info.dwTime) > 60_000;
                        let ms = if SHELLHOOK_OK.get() {
                            match (idle, deep, self.main_dock()) {
                                (_, true, true) => 5000,
                                (_, true, false) => 5500,
                                (true, _, true) => 4000,
                                (true, _, false) => 4500,
                                _ => 3000,
                            }
                        } else {
                            match (idle, deep, self.main_dock()) {
                                (_, true, true) => 4600,
                                (_, true, false) => 5300,
                                (true, _, true) => 3300,
                                (true, _, false) => 3850,
                                _ => 900,
                            }
                        };
                        SetTimer(self.hwnd, TIMER_REFRESH, ms, None);
                    }
                }
                let dark = crate::sysctl::system_dark();
                if self.system_dark != dark {
                    self.system_dark = dark;
                    self.drawn_hash = 0;
                    self.wake();
                }
                if self.main_dock() && self.cfg.hide_taskbar {
                    taskbar::keep_hidden();
                }
                if !self.hidden {
                    crate::ensure_no_activate(self.hwnd);
                    self.refresh(false);
                    ev(self.hwnd, DockEv::BackdropRecheck);
                }
            }
            DockEv::Toasts => self.poll_toasts(),
            DockEv::DragFiles(on) => {
                if on && !self.drag_files {
                    crate::picker::hide();
                }
                self.drag_files = on;
                self.spring = None;
                if !on {
                    crate::dropfiles::set_zones(self.hwnd, Vec::new());
                }
                self.wake();
            }
            DockEv::DropFiles(files, x, y) => self.drop_files(&files, x, y),
            DockEv::PickerPick(v) => {
                let h = HWND(v as *mut _);
                if !unsafe { IsWindow(h) }.as_bool() {
                    return None;
                }
                if unsafe { IsIconic(h) }.as_bool() {
                    return Some(Act::Restore { front: h, minimized: vec![h] });
                }
                shell::activate(h);
            }
            DockEv::Edge => {
                if !self.cfg.auto_hide && !(self.fullscreen && self.cfg.fullscreen_reveal) {
                    return None;
                }
                if self.hidden {
                    self.fs_edge_poll();
                } else if (self.hide.value > 0.0 && self.at_bottom_edge()) || (self.hide.value < 1.0 && !self.awake) {
                    self.wake();
                }
            }
            DockEv::Wallpaper => {
                gfx::forget_desktop();
                self.load_frost();
                self.wall_settle = 4;
                unsafe { SetTimer(self.hwnd, TIMER_WALLPAPER_SETTLE, 700, None) };
            }
            DockEv::WallpaperSettle => {
                gfx::forget_desktop();
                self.check_wallpaper(gfx::wallpaper_sig());
                self.wall_settle = self.wall_settle.saturating_sub(1);
                if self.wall_settle == 0 {
                    unsafe {
                        let _ = KillTimer(self.hwnd, TIMER_WALLPAPER_SETTLE);
                    }
                }
            }
            DockEv::WallpaperCheck => {}
            DockEv::BackdropFirst => {
                if self.bd_timer {
                    unsafe {
                        let _ = KillTimer(self.hwnd, TIMER_BACKDROP);
                    }
                    self.bd_timer = false;
                }
                self.bd_due.0 = true;
                self.backdrop_tick();
            }
            DockEv::Backdrop(layout) => {
                if layout {
                    self.bd_due.1 = true;
                } else {
                    self.bd_due.0 = true;
                }
                let fps = if self.bd_due.1 { 60.0 } else { BACKDROP_FPS };
                if layout && self.bd_timer {
                    unsafe {
                        let _ = KillTimer(self.hwnd, TIMER_BACKDROP);
                    }
                    self.bd_timer = false;
                }
                let wait = self.bd_last + 1.0 / fps - self.clock.elapsed().as_secs_f64();
                if wait <= 0.0 {
                    self.backdrop_tick();
                } else if !self.bd_timer {
                    self.bd_timer = true;
                    unsafe { SetTimer(self.hwnd, TIMER_BACKDROP, (wait * 1000.0).ceil() as u32, None) };
                }
            }
            DockEv::BackdropRecheck => {
                if let Some(b) = self.backdrop.as_mut().filter(|_| !self.cfg.dock_transparent && self.cfg.live_glass) {
                    if !self.hidden && b.update(b.region()) {
                        self.backdrop_gen += 1;
                        self.wake();
                    }
                }
            }
            DockEv::BackdropTick => {
                if self.bd_timer {
                    self.bd_timer = false;
                    self.backdrop_tick();
                }
            }
            DockEv::BackdropReady => {
                if let Some(b) = self.backdrop.as_mut().filter(|_| !self.cfg.dock_transparent && self.cfg.live_glass) {
                    if b.take() && !self.hidden {
                        self.backdrop_gen += 1;
                        self.wake();
                    }
                }
            }
            DockEv::Flash(h) => self.wants_attention(HWND(h as *mut _)),
            DockEv::DisplayChanged => unsafe {
                SetTimer(self.hwnd, TIMER_DISPLAY, 400, None);
            },
            DockEv::DisplaySettled => {
                unsafe {
                    let _ = KillTimer(self.hwnd, TIMER_DISPLAY);
                }
                crate::gfx::try_upgrade_warp();
            },
            DockEv::WingMedia => {
                unsafe {
                    let _ = KillTimer(self.hwnd, TIMER_WING_MEDIA);
                }
                crate::music::wake_media();
            }
            DockEv::WingMediaReady => self.take_wing_media(),
            DockEv::AppBar(ABN_POSCHANGED, _) => {
                if !self.cfg.auto_hide {
                    self.reserve();
                }
            }
            DockEv::AppBar(ABN_FULLSCREENAPP, _) => return Some(Act::Fullscreen),
            DockEv::AppBar(..) => {}
        }
        None
    }
}

