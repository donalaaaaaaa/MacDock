//! The Dock: 100% GPU-accelerated Direct3D 11 + DirectComposition Liquid Glass plate and mipmapped
//! icons driven by an analytical damped-harmonic spring physics engine (`crate::anim`).
//!
//! Zero per-frame CPU software rendering or `UpdateLayeredWindow` blits: every frame updates closed-form
//! springs (refresh-rate invariant at 60–360 Hz) and submits 2 GPU passes (< 0.15 ms total).

#[path = "dock_groups.rs"]
mod groups;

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

const SLOT_WING_LEFT: usize = 1;
const SLOT_WING_RIGHT: usize = 2;
const SLOT_TOOLTIP: usize = 3;

#[inline]
fn dock_badge_slot(item_key: &str) -> usize {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    item_key.hash(&mut h);
    0xBADC_E000u64.hash(&mut h);
    ((h.finish() as usize) & !(0xC000_0000usize)) | 0x4000_0000usize
}

#[inline]
fn dock_icon_key(item_key: &str, pm: &Pixmap) -> usize {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    item_key.hash(&mut h);
    crate::gpu_ui::premul_pixmap_key(pm, 0xD0C4_1C0A).hash(&mut h);
    ((h.finish() as usize) & !(0xC000_0000usize)) | 0x8000_0000usize
}

// ------------------------------------------------------------------ dock items

pub(super) struct Item {
    pub key: String,
    pub name: String,
    pub launch: Option<String>,
    pub aumid: Option<String>,
    pub profile_directory: Option<String>,
    pub exe: Option<String>,
    pub trash: bool,
    pub stack: bool,
    pub folder: bool,
    pub sep_before: bool,
    pub icon: Option<Rc<Pixmap>>,
    pub icon_tex_key: Option<(usize, usize)>,
    pub reflection: Option<([f32; 3], usize)>,
    pub wins: Vec<AppWindow>,
    pub ring: Vec<isize>,

    // Analytical spring animation channels
    pub scale: Spring,
    pub presence: Spring,
    pub pos_x: Spring,
    pub press: Spring,
    pub dot: Spring,
    pub dots: Spring,
    pub displaced: bool,
    pub slot_x: f64,
    pub leaving: bool,
    pub size: f64,
    pub bounce_t: f64,
    pub launching: bool,
    pub launch_started: Instant,
    pub wins_at_launch: usize,
    pub attention: bool,
    pub attention_bounce: bool,
    pub attention_started: Instant,
    pub attention_last: Option<Instant>,
    pub dot_dark: bool,
    pub badge: u32,
    pub badge_text: Option<(u32, i32, crate::dwrite::GlyphMask)>,
    pub badge_uploaded: Option<(u32, i32)>,
}

impl Item {
    fn new(key: String, name: String, icon: Option<Rc<Pixmap>>, presence: f64) -> Item {
        Item {
            key,
            name,
            launch: None,
            aumid: None,
            profile_directory: None,
            exe: None,
            trash: false,
            stack: false,
            folder: false,
            sep_before: false,
            icon,
            icon_tex_key: None,
            reflection: None,
            wins: Vec::new(),
            ring: Vec::new(),
            scale: Spring::new(1.0),
            presence: Spring::new(presence),
            pos_x: Spring::new(0.0),
            press: Spring::new(0.0),
            dot: Spring::new(0.0),
            dots: Spring::new(1.0),
            displaced: false,
            slot_x: 0.0,
            leaving: false,
            size: 0.0,
            bounce_t: 0.0,
            launching: false,
            launch_started: Instant::now(),
            wins_at_launch: 0,
            attention: false,
            attention_bounce: false,
            attention_started: Instant::now(),
            attention_last: None,
            dot_dark: false,
            badge: 0,
            badge_text: None,
            badge_uploaded: None,
        }
    }

    fn is_app(&self) -> bool {
        !self.trash && !self.stack && self.launch.as_deref() != Some(APPS_ITEM)
    }

    fn running(&self) -> bool {
        !self.wins.is_empty()
    }

    pub(super) fn pinned(&self) -> bool {
        self.key.starts_with("pin:")
    }

    fn match_score(&self, w: &AppWindow) -> Option<u8> {
        let same_exe = self.exe.as_deref().zip(w.exe.as_deref()).is_some_and(|(a, b)| eq_ic(a, b) || launcher_of(a, b));
        if let Some(profile) = &self.profile_directory {
            if !same_exe {
                return None;
            }
            if let Some(actual) = &w.profile_directory {
                return eq_ic(profile, actual).then_some(4);
            }
            if let Some((_, suffix)) = w.window_aumid.as_deref().and_then(|s| s.rsplit_once('.')) {
                if eq_ic(&profile.replace(' ', ""), suffix) {
                    return Some(4);
                }
            }
        }
        if let Some(pin) = &self.aumid {
            if w.window_aumid.as_deref().is_some_and(|id| eq_ic(pin, id)) {
                return Some(3);
            }
            if w.window_aumid.is_none() && w.aumid.as_deref().is_some_and(|id| eq_ic(pin, id)) {
                return Some(2);
            }
        }
        if self.profile_directory.is_some() && (w.window_aumid.is_some() || w.profile_directory.is_some()) {
            return None;
        }
        if same_exe {
            return Some(1);
        }
        None
    }
}

fn apps_icon() -> Option<Pixmap> {
    let n = 256.0;
    let mut pm = Pixmap::new(256, 256)?;
    let mut bg = Paint::default();
    bg.shader = LinearGradient::new(
        Point::from_xy(0.0, 0.0),
        Point::from_xy(0.0, n),
        vec![
            GradientStop::new(0.0, Color::from_rgba8(0xFD, 0xFD, 0xFE, 255)),
            GradientStop::new(1.0, Color::from_rgba8(0xD6, 0xDA, 0xE2, 255)),
        ],
        SpreadMode::Pad,
        Transform::identity(),
    )?;
    pm.fill_rect(Rect::from_xywh(0.0, 0.0, n, n)?, &bg, Transform::identity(), None);
    const COLOURS: [(u8, u8, u8); 9] = [
        (0xFF, 0x45, 0x3A),
        (0xFF, 0x9F, 0x0A),
        (0xFF, 0xD6, 0x0A),
        (0x30, 0xD1, 0x58),
        (0x40, 0xC8, 0xE0),
        (0x0A, 0x84, 0xFF),
        (0x5E, 0x5C, 0xE6),
        (0xBF, 0x5A, 0xF2),
        (0xFF, 0x37, 0x5F),
    ];
    let (size, gap) = (50.0, 17.0);
    let start = (n - (3.0 * size + 2.0 * gap)) / 2.0;
    for (k, &(r, g, b)) in COLOURS.iter().enumerate() {
        let (x, y) = (start + (k % 3) as f32 * (size + gap), start + (k / 3) as f32 * (size + gap));
        let Some(path) = gfx::rrect(x, y, size, size, 14.0) else { continue };
        let mut p = Paint::default();
        p.anti_alias = true;
        let lift = |c: u8| c.saturating_add(((255 - c) as f32 * 0.22) as u8);
        p.shader = LinearGradient::new(
            Point::from_xy(0.0, y),
            Point::from_xy(0.0, y + size),
            vec![
                GradientStop::new(0.0, Color::from_rgba8(lift(b), lift(g), lift(r), 255)),
                GradientStop::new(1.0, Color::from_rgba8(b, g, r, 255)),
            ],
            SpreadMode::Pad,
            Transform::identity(),
        )?;
        pm.fill_path(&path, &p, FillRule::Winding, Transform::identity(), None);
    }
    Some(pm)
}

/// Frameless Launchpad / Apps icon: 3x3 colorful rounded dots floating directly with no square box.
fn apps_icon_frameless(px: u32) -> Option<Pixmap> {
    let n = 256.0f32;
    let mut pm = Pixmap::new(256, 256)?;
    const COLOURS: [(u8, u8, u8); 9] = [
        (0xFF, 0x45, 0x3A),
        (0xFF, 0x9F, 0x0A),
        (0xFF, 0xD6, 0x0A),
        (0x30, 0xD1, 0x58),
        (0x40, 0xC8, 0xE0),
        (0x0A, 0x84, 0xFF),
        (0x5E, 0x5C, 0xE6),
        (0xBF, 0x5A, 0xF2),
        (0xFF, 0x37, 0x5F),
    ];
    let (size, gap) = (60.0, 20.0);
    let start = (n - (3.0 * size + 2.0 * gap)) * 0.5;
    for (k, &(r, g, b)) in COLOURS.iter().enumerate() {
        let (x, y) = (start + (k % 3) as f32 * (size + gap), start + (k / 3) as f32 * (size + gap));
        if let Some(sh_path) = gfx::rrect(x, y + 4.0, size, size, 17.0) {
            let mut sh = Paint::default();
            sh.anti_alias = true;
            sh.set_color_rgba8(0, 0, 0, 56);
            pm.fill_path(&sh_path, &sh, FillRule::Winding, Transform::identity(), None);
        }
        let Some(path) = gfx::rrect(x, y, size, size, 17.0) else { continue };
        let mut p = Paint::default();
        p.anti_alias = true;
        let lift = |c: u8| c.saturating_add(((255 - c) as f32 * 0.24) as u8);
        p.shader = LinearGradient::new(
            Point::from_xy(0.0, y),
            Point::from_xy(0.0, y + size),
            vec![
                GradientStop::new(0.0, Color::from_rgba8(lift(b), lift(g), lift(r), 255)),
                GradientStop::new(1.0, Color::from_rgba8(b, g, r, 255)),
            ],
            SpreadMode::Pad,
            Transform::identity(),
        )?;
        pm.fill_path(&path, &p, FillRule::Winding, Transform::identity(), None);
    }
    Some(tile::native(pm, px))
}

fn fallback_icon(name: &str, px: u32, icon_tiles: bool) -> Option<Pixmap> {
    let n = 128.0f32;
    let mut pm = Pixmap::new(128, 128)?;
    let mut bg = Paint::default();
    bg.anti_alias = true;
    bg.shader = LinearGradient::new(
        Point::from_xy(0.0, 0.0),
        Point::from_xy(0.0, n),
        vec![
            GradientStop::new(0.0, Color::from_rgba8(0x9A, 0x8A, 0x7A, 255)),
            GradientStop::new(1.0, Color::from_rgba8(0x5E, 0x52, 0x48, 255)),
        ],
        SpreadMode::Pad,
        Transform::identity(),
    )?;
    if icon_tiles {
        pm.fill_rect(Rect::from_xywh(0.0, 0.0, n, n)?, &bg, Transform::identity(), None);
    } else {
        let mut pb = tiny_skia::PathBuilder::new();
        pb.push_circle(n * 0.5, n * 0.5, n * 0.44);
        if let Some(circle) = pb.finish() {
            pm.fill_path(&circle, &bg, FillRule::Winding, Transform::identity(), None);
        }
    }
    let ch: String = name.trim().chars().find(|c| c.is_alphanumeric()).unwrap_or('?').to_uppercase().collect();
    if let Some(glyph) = gfx::text_ex(&ch, Font { face: gfx::ui_face(), px: 62, weight: 600 }, (255, 255, 255)) {
        let tx = ((128 - glyph.width() as i32) / 2).max(0);
        let ty = ((128 - glyph.height() as i32) / 2).max(0);
        pm.draw_pixmap(tx, ty, glyph.as_ref(), &PixmapPaint::default(), Transform::identity(), None);
    }
    if icon_tiles {
        tile::make(&pm, px)
    } else {
        Some(tile::native(pm, px))
    }
}

fn best_pinned_match(items: &[Item], w: &AppWindow) -> Option<usize> {
    let (mut high, mut owner) = (0, None);
    for (i, it) in items.iter().enumerate().filter(|(_, it)| it.pinned()) {
        if let Some(score) = it.match_score(w) {
            if score > high {
                high = score;
                owner = Some(i);
            } else if score == high {
                owner = None;
            }
        }
    }
    owner
}

pub(crate) fn running_identity(w: &AppWindow) -> String {
    if let Some(profile) = &w.profile_directory {
        let app = w.aumid.as_deref().or(w.exe.as_deref()).unwrap_or("unknown");
        return format!("{app}#profile:{profile}").to_lowercase();
    }
    w.aumid.clone().or(w.exe.clone()).unwrap_or_else(|| w.pid.to_string()).to_lowercase()
}

fn launcher_of(pinned: &str, running: &str) -> bool {
    let p = std::path::Path::new(pinned);
    let (Some(dir), Some(file)) = (p.parent(), p.file_name()) else { return false };
    let prefix = format!("{}\\", dir.to_string_lossy());
    if running.len() <= prefix.len() || !running.is_char_boundary(prefix.len()) || !eq_ic(&running[..prefix.len()], &prefix)
    {
        return false;
    }
    let file = file.to_string_lossy();
    let run_file = std::path::Path::new(running)
        .file_name()
        .map(|f| f.to_string_lossy().into_owned())
        .unwrap_or_default();
    eq_ic(&file, "Update.exe") || eq_ic(&file, &run_file)
}

fn next_in_ring(ring: &[isize], cur: isize, alive: impl Fn(isize) -> bool) -> Option<isize> {
    let at = ring.iter().position(|&h| h == cur)?;
    (1..ring.len()).map(|k| ring[(at + k) % ring.len()]).find(|&h| alive(h))
}

fn update_ring(ring: &mut Vec<isize>, live: &[isize]) {
    ring.retain(|h| live.contains(h));
    for &h in live {
        if !ring.contains(&h) {
            ring.push(h);
        }
    }
}

fn focus_offset(distance: f64, size: f64, pitch: f64, scale: f64, presence: f64) -> f64 {
    let t = (distance / pitch.max(1.0)).clamp(-0.5, 0.5);
    let balance = t * (1.0 - 0.096 * (1.0 - 4.0 * t * t));
    (scale - 1.0) * presence * size * balance
}

// ------------------------------------------------------------------ icon LRU cache

type IconKey = (String, Option<String>, Option<String>, u32, bool);

#[derive(Default)]
struct IconCache {
    entries: HashMap<IconKey, (Rc<Pixmap>, u64)>,
    bytes: usize,
    tick: u64,
}

thread_local! { static DONE: RefCell<IconCache> = Default::default(); }

pub(crate) fn release_unused_icons() {
    DONE.with(|cache| {
        let mut cache = cache.borrow_mut();
        cache.entries.retain(|_, (icon, _)| Rc::strong_count(icon) > 1);
        cache.bytes = cache.entries.values().map(|(image, _)| image.data().len()).sum();
    });
}

impl IconCache {
    const LIMIT: usize = 12 * 1024 * 1024;
    fn fetch(&mut self, key: &IconKey) -> Option<Rc<Pixmap>> {
        let (image, at) = self.entries.get_mut(key)?;
        self.tick += 1;
        *at = self.tick;
        Some(image.clone())
    }
    fn put(&mut self, key: IconKey, image: Rc<Pixmap>) {
        let size = image.data().len();
        if size > Self::LIMIT {
            return;
        }
        if let Some((old, _)) = self.entries.remove(&key) {
            self.bytes -= old.data().len();
        }
        while self.bytes + size > Self::LIMIT || self.entries.len() >= 256 {
            let Some(k) = self.entries.iter().min_by_key(|(_, v)| v.1).map(|(k, _)| k.clone()) else { break };
            if let Some((old, _)) = self.entries.remove(&k) {
                self.bytes -= old.data().len();
            }
        }
        self.tick += 1;
        self.entries.insert(key, (image, self.tick));
        self.bytes += size;
    }
}

pub fn primary_screen() -> (f64, f64, f64) {
    Display::primary().dimensions()
}

fn now_secs(t: Instant, base: Instant) -> f64 {
    t.saturating_duration_since(base).as_secs_f64()
}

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
            let _ = RegisterShellHookWindow(self.hwnd);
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
            SetTimer(self.hwnd, TIMER_REFRESH, 700, None);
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
            SetTimer(self.hwnd, TIMER_REFRESH, 700, None);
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

    // -------------------------------------------------------------- items

    fn app_icon(&self, key: &str, spec: &str, exe: Option<&str>) -> Option<Rc<Pixmap>> {
        let over = self.cfg.icon_overrides.get(key).and_then(|v| v.as_str()).map(String::from);
        let ck = (spec.to_lowercase(), exe.map(str::to_lowercase), over, self.icon_px(), self.cfg.icon_tiles);
        if let Some(pm) = DONE.with(|d| d.borrow_mut().fetch(&ck)) {
            return Some(pm);
        }
        let pm = self.app_icon_uncached(key, spec, exe)?;
        DONE.with(|d| d.borrow_mut().put(ck, pm.clone()));
        Some(pm)
    }

    fn app_icon_uncached(&self, key: &str, spec: &str, exe: Option<&str>) -> Option<Rc<Pixmap>> {
        let px = self.icon_px();
        if spec != APPS_ITEM {
            if let Some(icon) = crate::icon_adjustments::render(spec, exe, px) {
                return Some(Rc::new(icon));
            }
        }
        if spec == APPS_ITEM && !self.cfg.icon_overrides.contains_key(key) {
            return if self.cfg.icon_tiles {
                apps_icon().and_then(|raw| tile::make(&raw, px)).map(Rc::new)
            } else {
                apps_icon_frameless(px).map(Rc::new)
            };
        }
        if let Some(path) = self.cfg.icon_overrides.get(key).and_then(|v| v.as_str()) {
            let lower = path.to_lowercase();
            let raw = if lower.ends_with(".exe") || lower.ends_with(".dll") || lower.ends_with(".lnk") {
                shell::icon(path, 256)
            } else {
                gfx::image_file(path, 256)
            };
            if let Some(t) = raw.and_then(|r| tile::fit(&r, px)) {
                return Some(Rc::new(t));
            }
        }
        if exe.is_none() && !spec.to_lowercase().starts_with("shell:") && std::path::Path::new(spec).is_dir() {
            return shell::icon(spec, px).map(Rc::new);
        }
        let ask = px.max(256);
        let raw = shell::icon(spec, ask).or_else(|| exe.and_then(|e| shell::icon(e, ask)))?;
        if self.cfg.icon_tiles {
            if let Some(t) = tile::make(&raw, px) {
                return Some(Rc::new(t));
            }
        }
        Some(Rc::new(tile::native(raw, px)))
    }

    fn pinned_item(&mut self, spec: &str) -> Item {
        let key = format!("pin:{}", spec.to_lowercase());
        let mut it = Item::new(key.clone(), String::new(), None, 1.0);
        it.launch = Some(spec.to_string());
        if spec == APPS_ITEM {
            it.name = "Apps".to_string();
            it.icon = self.app_icon(&key, spec, None);
            return it;
        }
        const APPS: &str = "shell:AppsFolder\\";
        if spec.len() > APPS.len() && spec.is_char_boundary(APPS.len()) && eq_ic(&spec[..APPS.len()], APPS) {
            let aumid = spec[APPS.len()..].to_string();
            if let Some(t) = shell::link_target(spec).filter(|t| t.to_lowercase().ends_with(".exe")) {
                it.exe = Some(t);
            }
            if eq_ic(&aumid, "Microsoft.Windows.Explorer") {
                it.exe = Some(format!("{}\\explorer.exe", std::env::var("WINDIR").unwrap_or("C:\\Windows".into())));
            }
            it.aumid = Some(aumid);
        } else if spec.to_lowercase().ends_with(".lnk") {
            it.aumid = shell::item_aumid(spec);
            it.exe = shell::link_target(spec);
            let (shortcut_aumid, profile) = shell::shortcut_identity(spec);
            it.aumid = shortcut_aumid.or(it.aumid);
            it.profile_directory = profile;
        } else if std::path::Path::new(spec).is_dir() {
            it.folder = true;
        } else {
            it.exe = Some(spec.to_string());
        }
        let (name, icon) = self.icons.get(&key).cloned().unwrap_or_else(|| {
            let mut name = shell::display_name(spec)
                .unwrap_or_else(|| shell::friendly_name(it.exe.as_deref(), it.aumid.as_deref(), spec));
            if it.exe.is_some() && name.to_lowercase().ends_with(".exe") {
                name = shell::friendly_name(it.exe.as_deref(), None, &name);
            }
            let icon = self.app_icon(&key, spec, it.exe.as_deref());
            (name, icon)
        });
        self.icons.insert(key, (name.clone(), icon.clone()));
        it.name = name;
        it.icon = icon;
        it
    }

    fn running_item(&mut self, key: String, w: &AppWindow) -> Item {
        let src = match (&w.aumid, &w.exe) {
            (Some(a), _) => format!("shell:AppsFolder\\{a}"),
            (None, Some(e)) => e.clone(),
            _ => String::new(),
        };
        let (name, icon) = self.icons.get(&key).cloned().unwrap_or_else(|| {
            let name = shell::friendly_name(w.exe.as_deref(), w.aumid.as_deref(), &w.title);
            let icon = self.app_icon(&key, &src, w.exe.as_deref());
            (name, icon)
        });
        self.icons.insert(key.clone(), (name.clone(), icon.clone()));
        let mut it = Item::new(key, name, icon, 0.0);
        it.aumid = w.aumid.clone();
        it.exe = w.exe.clone();
        it.launch = if w.aumid.is_some() { Some(src) } else { w.exe.clone() };
        it
    }

    fn recent_item(&mut self, r: &serde_json::Value) -> Item {
        let s = |k: &str| r[k].as_str().map(String::from);
        let key = s("Key").unwrap_or_default();
        let launch = s("Launch").unwrap_or_default();
        let (name, icon) = self.icons.get(&key).cloned().unwrap_or_else(|| {
            (s("Name").unwrap_or_default(), self.app_icon(&key, &launch, s("Exe").as_deref()))
        });
        self.icons.insert(key.clone(), (name.clone(), icon.clone()));
        let mut it = Item::new(key, name, icon, 0.0);
        it.aumid = s("Aumid");
        it.exe = s("Exe");
        it.launch = Some(launch);
        it
    }

    fn refresh(&mut self, initial: bool) {
        if initial {
            self.drawn_hash = 0;
        }
        let wins = self.shell.app_windows();
        let old_order: Vec<String> = self.items.iter().map(|i| i.key.clone()).collect();
        let mut old: HashMap<String, Item> = self.items.drain(..).map(|i| (i.key.clone(), i)).collect();

        if initial || self.refreshes % 90 == 0 {
            self.missing_pins.clear();
        }
        let mut next: Vec<Item> = Vec::new();
        for spec in self.cfg.pinned.clone() {
            let key = format!("pin:{}", spec.to_lowercase());
            if next.iter().any(|i| i.key == key) {
                continue;
            }
            if spec != APPS_ITEM && self.missing_pins.contains(&key) {
                continue;
            }
            let mut it = old.remove(&key).unwrap_or_else(|| self.pinned_item(&spec));
            if it.icon.is_none() && spec != APPS_ITEM {
                if !shell::item_exists(&spec) {
                    self.missing_pins.insert(key.clone());
                    self.icons.remove(&key);
                    continue;
                }
                if let Some(fb) = fallback_icon(&it.name, self.icon_px(), self.cfg.icon_tiles).map(Rc::new) {
                    it.icon = Some(fb.clone());
                    if let Some(e) = self.icons.get_mut(&key) {
                        e.1 = Some(fb);
                    }
                }
            }
            it.wins.clear();
            next.push(it);
        }
        let pinned_n = next.len();

        // Recent apps
        let mut cur: HashMap<String, serde_json::Value> = HashMap::new();
        let roots = self.groups.resolve(&wins, &next);
        let owners: Vec<_> = wins
            .iter()
            .zip(&roots)
            .map(|(w, root)| best_pinned_match(&next, w).or_else(|| root.as_ref().and_then(|r| groups::owner(&next, r))))
            .collect();
        for ((actual, root), owner) in wins.iter().zip(&roots).zip(&owners) {
            let w = root.as_ref().unwrap_or(actual);
            if owner.is_some() {
                continue;
            }
            let key = format!("run:{}", running_identity(w));
            if cur.contains_key(&key) {
                continue;
            }
            let rec = self.running_now.remove(&key).unwrap_or_else(|| {
                let launch = match (&w.aumid, &w.exe) {
                    (Some(a), _) => Some(format!("shell:AppsFolder\\{a}")),
                    (None, Some(e)) => Some(e.clone()),
                    _ => None,
                };
                serde_json::json!({
                    "Key": key, "Launch": launch, "Exe": w.exe, "Aumid": w.aumid,
                    "Name": shell::friendly_name(w.exe.as_deref(), w.aumid.as_deref(), &w.title),
                })
            });
            cur.insert(key, rec);
        }
        let quit: Vec<serde_json::Value> = self.running_now.drain().map(|(_, r)| r).filter(|r| r["Launch"].is_string()).collect();
        self.running_now = cur;
        if self.main_dock() {
            let pinned_l: Vec<String> = self.cfg.pinned.iter().map(|p| p.to_lowercase()).collect();
            let before = self.cfg.recent.clone();
            for r in quit {
                self.cfg.recent.retain(|x| x["Key"] != r["Key"]);
                self.cfg.recent.insert(0, r);
            }
            self.cfg.recent.retain(|x| {
                let Some(launch) = x["Launch"].as_str() else { return false };
                !pinned_l.contains(&launch.to_lowercase())
                    && crate::apps::recent_window(x)
                    && !groups::covered(&next, x)
            });
            self.cfg.recent.truncate(3);
            if self.cfg.recent != before {
                self.persist();
            }
        }
        if self.cfg.show_recents {
            for r in self.cfg.recent.clone() {
                let Some(key) = r["Key"].as_str().map(String::from) else { continue };
                if groups::covered(&next[..pinned_n], &r) || next.iter().any(|i| i.key == key) {
                    continue;
                }
                let mut it = old.remove(&key).unwrap_or_else(|| self.recent_item(&r));
                it.wins.clear();
                next.push(it);
            }
        }

        for ((w, owner), root) in wins.into_iter().zip(owners).zip(roots) {
            if let Some(owner) = owner {
                next[owner].wins.push(w);
                continue;
            }
            let app = root.as_ref().unwrap_or(&w);
            let key = format!("run:{}", running_identity(app));
            if let Some(existing) = next.iter_mut().find(|i| i.key == key) {
                existing.wins.push(w);
                continue;
            }
            let mut it = old.remove(&key).unwrap_or_else(|| self.running_item(key, app));
            it.wins.clear();
            it.wins.push(w);
            next.push(it);
        }
        let pos = |k: &str| old_order.iter().position(|o| o == k).unwrap_or(usize::MAX);
        next[pinned_n..].sort_by_key(|i| pos(&i.key));

        // Trash & Downloads stack from persistent background STA shell worker (non-blocking at cold start)
        let configured = if self.cfg.downloads_stack { self.cfg.extra_str("DownloadsFolder") } else { None };
        let fresh = shell_tiles(configured, self.icon_px(), Duration::from_secs(28), self.tiles_seen, self.hwnd.0 as isize);
        let tiles_new = fresh.is_some();
        if let Some(t) = fresh {
            self.tiles_seen = t.gen;
            self.dl_dir = t.downloads;
            self.dl_icon = t.downloads_icon.map(Rc::new);
            self.trash_icon = t.trash_icon.map(Rc::new);
            self.wake();
        }
        let mut trash = old.remove("trash").unwrap_or_else(|| {
            let mut t = Item::new("trash".into(), "Recycle Bin".into(), self.trash_icon.clone(), 1.0);
            t.trash = true;
            t.launch = Some(TRASH.into());
            t
        });
        if tiles_new && self.trash_icon.is_some() {
            trash.icon = self.trash_icon.clone();
            trash.reflection = None;
        }
        self.refreshes += 1;
        if self.cfg.downloads_stack {
            if let Some(dir) = self.dl_dir.clone() {
                let mut d = old.remove("downloads").unwrap_or_else(|| {
                    let mut d = Item::new("downloads".into(), "Downloads".into(), self.dl_icon.clone(), 1.0);
                    d.stack = true;
                    d
                });
                if tiles_new && self.dl_icon.is_some() {
                    d.icon = self.dl_icon.clone();
                    d.reflection = None;
                }
                d.launch = Some(dir);
                next.push(d);
            }
        }
        let tail = next.len();
        next.push(trash);
        for it in &mut next {
            it.sep_before = false;
        }
        let first_tail = next[..tail].iter().position(|i| i.stack).unwrap_or(tail);
        next[first_tail].sep_before = first_tail > 0;

        for it in &mut next {
            it.leaving = false;
            if initial {
                it.presence.snap(1.0);
            }
            let patience = if it.wins_at_launch > 0 { 2.5 } else { 10.0 };
            if it.launching && (it.wins.len() > it.wins_at_launch || it.launch_started.elapsed().as_secs_f64() > patience) {
                it.launching = false;
            }
            let now: Vec<isize> = it.wins.iter().map(|w| w.hwnd.0 as isize).collect();
            update_ring(&mut it.ring, &now);
        }
        for (i, key) in old_order.iter().enumerate() {
            if let Some(mut gone) = old.remove(key) {
                gone.leaving = true;
                gone.wins.clear();
                let at = i.min(next.len() - 1);
                next.insert(at, gone);
            }
        }
        self.items = next;
        if self.icons.len() > self.items.len() + 16 {
            self.icons.retain(|key, _| self.items.iter().any(|it| &it.key == key));
        }

        // Allocation-free FNV-1a signature check
        let mut sig_hash: u64 = 0xcbf29ce484222325;
        for i in &self.items {
            for &b in i.key.as_bytes() {
                sig_hash ^= b as u64;
                sig_hash = sig_hash.wrapping_mul(0x100000001b3);
            }
            let flags = (i.running() as u64) | ((i.leaving as u64) << 1) | ((i.launching as u64) << 2) | (0x7c << 4);
            sig_hash ^= flags;
            sig_hash = sig_hash.wrapping_mul(0x100000001b3);
        }
        if sig_hash != self.sig_hash {
            self.sig_hash = sig_hash;
            self.fit_icons();
            self.fit_window();
            self.wake();
        }
        self.update_badges();
        if self.items.iter().any(|i| i.launching) {
            self.wake();
        }
    }

    fn fit_icons(&mut self) {
        let slots = self.items.iter().filter(|i| !i.leaving).count() as f64;
        if slots == 0.0 {
            return;
        }
        let b = ((self.along_limit() - 32.0 - self.along_pad() * 2.0 - 1.0) / (slots * (1.0 + slot_gap(self.edge())))).max(1.0);
        let next = if b >= self.cfg.icon_size { f64::MAX } else { b.floor() };
        if next != self.fit_b {
            self.fit_b = next;
            if !self.cfg.auto_hide {
                self.reserve();
            }
            for it in &mut self.items {
                it.badge_text = None;
                it.badge_uploaded = None;
            }
        }
    }

    fn fit_window(&mut self) {
        let (b, gap) = (self.b(), self.gap());
        let side = self.edge().vertical();
        let n = self.items.len() as f64;
        let extra_along = if side {
            0.0
        } else if self.main_dock() {
            820.0
        } else {
            180.0
        };
        let along = self
            .along_limit()
            .min(n * (b * self.cfg.magnify + gap) + self.along_pad() * 2.0 + 2.0 * gap + extra_along);
        let across = self.bottom_gap() + self.plate_h() + b * (self.cfg.magnify - 1.0) + if side { 180.0 } else { 72.0 };
        let along = (along * self.dpi).round() / self.dpi;
        let across = (across * self.dpi).round() / self.dpi;
        if side {
            self.win_h = along;
            self.win_w = across;
        } else {
            self.win_w = along;
            self.win_h = across;
        }
    }

    // -------------------------------------------------------------- wing media background worker

    fn poll_wing_media(&mut self) {
        if !self.main_dock() || self.edge().vertical() || self.hidden {
            return;
        }
        crate::music::watch_media(self.hwnd.0 as isize, WM_WING_MEDIA);
    }

    fn take_wing_media(&mut self) {
        let Some(next) = crate::music::take_watched_media() else { return };
        let old_k = self.wing_media.as_ref().map_or(0, crate::music::Media::key_hash);
        let new_k = next.as_ref().map_or(0, crate::music::Media::key_hash);
        self.wing_media = next;
        if old_k != new_k {
            self.drawn_hash = 0;
            self.wake();
        }
    }

    // -------------------------------------------------------------- badges & attention

    pub fn reload_badges(&mut self) {
        self.seen = self.cfg.badges.then(badges::Seen::load);
        let filtered: Vec<(u32, String, i64)> = self
            .toasts
            .iter()
            .filter(|(id, _, at)| !badges::is_dismissed_toast(*id, *at))
            .cloned()
            .collect();
        self.toasts = Arc::new(filtered);
        self.update_badges();
    }

    fn poll_toasts(&mut self) {
        // Persistent single background worker for toast DB polls (zero per-3s OS thread churn).
        static TOAST_WORKER: std::sync::OnceLock<(
            std::sync::mpsc::SyncSender<()>,
            Mutex<Option<Vec<(u32, String, i64)>>>,
        )> = std::sync::OnceLock::new();
        static LAST_ASK: std::sync::LazyLock<Mutex<Option<Instant>>> = std::sync::LazyLock::new(Default::default);
        static SHARED_ROWS: std::sync::LazyLock<Mutex<Arc<Vec<(u32, String, i64)>>>> =
            std::sync::LazyLock::new(|| Mutex::new(Arc::new(Vec::new())));

        let (tx, inbox) = TOAST_WORKER.get_or_init(|| {
            let (tx, rx) = std::sync::mpsc::sync_channel::<()>(1);
            let _ = std::thread::Builder::new().name("toasts".into()).spawn(move || {
                while rx.recv().is_ok() {
                    let rows = badges::toasts_with_id();
                    if let Some((_, inbox)) = TOAST_WORKER.get() {
                        if let Ok(mut slot) = inbox.lock() {
                            *slot = Some(rows);
                        }
                    }
                }
            });
            (tx, Mutex::new(None))
        });

        if let Ok(mut slot) = inbox.lock() {
            if let Some(rows) = slot.take() {
                if let Ok(mut cur) = SHARED_ROWS.lock() {
                    if **cur != rows {
                        *cur = Arc::new(rows);
                    }
                }
            }
        }
        if !self.hidden {
            let due = LAST_ASK
                .lock()
                .ok()
                .is_some_and(|g| g.is_none_or(|t| t.elapsed() >= Duration::from_millis(2700)));
            if due && tx.try_send(()).is_ok() {
                if let Ok(mut g) = LAST_ASK.lock() {
                    *g = Some(Instant::now());
                }
            }
        }
        let rows = SHARED_ROWS.lock().map(|g| g.clone()).unwrap_or_else(|_| self.toasts.clone());
        if !Arc::ptr_eq(&self.toasts, &rows) {
            self.toasts = rows;
            self.update_badges();
        }
    }

    fn update_badges(&mut self) {
        let Some(seen) = self.seen.as_mut() else { return };
        let fg = unsafe { GetForegroundWindow() };
        let mut changed = false;
        for it in &mut self.items {
            if it.trash || it.stack {
                continue;
            }
            let mut n = it.wins.iter().map(|w| badges::from_title(&w.title)).max().unwrap_or(0);
            if let Some(a) = &it.aumid {
                let front = it.wins.iter().any(|w| w.hwnd == fg);
                let at = seen.at(a);
                let mut fresh = self
                    .toasts
                    .iter()
                    .filter(|(id, aumid, ts)| *ts > at && !badges::is_dismissed_toast(*id, *ts) && eq_ic(aumid, a))
                    .count() as u32;
                if front && fresh > 0 {
                    seen.mark(a);
                    fresh = 0;
                }
                n = n.max(fresh);
            }
            if n != it.badge {
                it.badge = n;
                changed = true;
            }
        }
        if changed {
            self.wake();
        }
    }

    fn wants_attention(&mut self, h: HWND) {
        if h.0.is_null() || h == unsafe { GetForegroundWindow() } {
            return;
        }
        let Some(it) = self.items.iter_mut().find(|i| !i.leaving && i.wins.iter().any(|w| w.hwnd == h)) else { return };
        let same = it.attention_last.is_some_and(|t| t.elapsed() < Duration::from_secs(5));
        it.attention_last = Some(Instant::now());
        if it.attention || same {
            return;
        }
        it.attention = true;
        it.attention_started = Instant::now();
        self.peek(ATTENTION_CYCLE * 5.0);
        self.wake();
    }

    // -------------------------------------------------------------- input & drag

    fn cursor(&self) -> (f64, f64) {
        let mut p = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut p);
        }
        (p.x as f64 / self.dpi - self.win_x(), p.y as f64 / self.dpi - self.win_y())
    }

    fn item_at(&self, x: f64) -> Option<usize> {
        let g = self.gap() / 2.0;
        self.items.iter().position(|i| !i.leaving && x >= i.pos_x.value - g && x < i.pos_x.value + i.size + g)
    }

    fn index_of(&self, key: &str) -> Option<usize> {
        self.items.iter().position(|i| i.key == key)
    }

    fn on_down(&mut self) {
        crate::picker::hide();
        let p = self.cursor();
        self.press_pt = p;
        if let Some(btn) = self.wing_layout.hit(p.0, p.1) {
            self.wing_pressed = Some(btn);
            self.pressed = None;
            self.dragging = false;
            self.drag_out = false;
            unsafe {
                SetCapture(self.hwnd);
            }
            self.wake();
            return;
        }
        self.wing_pressed = None;
        self.pressed = self.item_at(self.along(p.0, p.1)).map(|i| self.items[i].key.clone());
        self.dragging = false;
        self.drag_out = false;
        self.drag_last_x = self.along(p.0, p.1);
        self.drag_tilt.snap(0.0);
        if self.pressed.is_some() {
            unsafe {
                SetCapture(self.hwnd);
            }
        }
        self.wake();
    }

    fn track_drag(&mut self, dt: f64) {
        let Some(key) = self.pressed.clone() else { return };
        let Some(from) = self.index_of(&key) else {
            self.pressed = None;
            return;
        };
        let (mx, my) = self.cursor();
        if !self.dragging {
            let (dx, dy) = ((mx - self.press_pt.0).abs(), (my - self.press_pt.1).abs());
            if self.items[from].pinned() && (dx > 8.0 || dy > 8.0) {
                self.dragging = true;
            } else {
                return;
            }
        }
        let along = self.along(mx, my);
        let vel = (along - self.drag_last_x) / dt.max(0.004);
        self.drag_last_x = along;
        self.drag_x = along;
        let tilt_goal = (vel / 1600.0).clamp(-0.18, 0.18);
        self.drag_tilt.advance(tilt_goal, anim::DRAG_TILT, dt, self.cfg.reduce_motion);

        let (px, py, pw, _) = self.plate_box();
        self.drag_out = match self.edge() {
            DockEdge::Bottom => my < py - 60.0,
            DockEdge::Left => mx > px + pw + 60.0,
            DockEdge::Right => mx < px - 60.0,
        };
        if self.drag_out {
            return;
        }
        let mut dest = from;
        for oi in 0..self.items.len() {
            let other = &self.items[oi];
            if oi == from || !other.pinned() || other.leaving {
                continue;
            }
            let c = other.slot_x + other.size / 2.0;
            let dead = (other.size * 0.075).min(4.0);
            if ((oi > from && self.drag_x > c + dead) || (oi < from && self.drag_x < c - dead))
                && oi.abs_diff(from) > dest.abs_diff(from)
            {
                dest = oi;
            }
        }
        if from != dest {
            for item in &mut self.items[from.min(dest)..=from.max(dest)] {
                item.displaced = item.key != key;
            }
            let it = self.items.remove(from);
            self.items.insert(dest, it);
        }
    }

    fn on_up(&mut self) -> Option<Act> {
        unsafe {
            let _ = ReleaseCapture();
        }
        if let Some(btn) = self.wing_pressed.take() {
            self.wake();
            let (mx, my) = self.cursor();
            if self.wing_layout.hit(mx, my) == Some(btn) {
                btn.run(self.wing_media.as_ref());
                if btn.is_media() {
                    unsafe {
                        SetTimer(self.hwnd, TIMER_WING_MEDIA, 420, None);
                    }
                }
            }
            return None;
        }
        let key = self.pressed.take()?;
        self.wake();
        let idx = self.index_of(&key)?;
        if self.dragging {
            self.dragging = false;
            if self.drag_out {
                self.unpin(idx);
            } else {
                let item = &mut self.items[idx];
                item.pos_x.snap(self.drag_x - item.size * 0.5);
                item.displaced = true;
                self.cfg.pinned = self
                    .items
                    .iter()
                    .filter(|i| i.pinned() && !i.leaving)
                    .filter_map(|i| i.launch.clone())
                    .collect();
                self.persist();
            }
            return None;
        }
        let (mx, my) = self.cursor();
        let outside = match self.edge() {
            DockEdge::Bottom => my < 0.0 || my > self.win_h + 2.0,
            DockEdge::Left | DockEdge::Right => mx < 0.0 || mx > self.win_w + 2.0 || my < 0.0 || my > self.win_h + 2.0,
        };
        if outside || self.item_at(self.along(mx, my)) != Some(idx) {
            return None;
        }
        if shift_down() && self.items[idx].is_app() && self.items[idx].running() {
            self.open_new_window(idx);
            return None;
        }
        if self.items[idx].folder && shift_down() {
            self.downloads_menu(idx);
            return None;
        }
        self.click(idx)
    }

    fn hit_item(&self, i: usize, mx: f64, my: f64) -> bool {
        if self.items[i].size <= 0.5 {
            return false;
        }
        let (px, py, pw, ph) = self.plate_box();
        let (ix, iy) = self.icon_xy(self.items[i].pos_x.value, self.items[i].size, 0.0);
        let on_icon = match self.edge() {
            DockEdge::Bottom => my >= iy - 4.0,
            DockEdge::Left => mx <= ix + self.items[i].size + 4.0,
            DockEdge::Right => mx >= ix - 4.0,
        };
        let on_plate = match self.edge() {
            DockEdge::Bottom => my >= py - 4.0 && my <= py + ph + 4.0,
            DockEdge::Left | DockEdge::Right => mx >= px - 4.0 && mx <= px + pw + 4.0,
        };
        on_icon || on_plate
    }

    fn app_under_pointer(&self) -> Option<usize> {
        let (mx, my) = self.cursor();
        self.item_at(self.along(mx, my))
            .filter(|&i| self.hit_item(i, mx, my))
            .filter(|&i| self.items[i].is_app() && !self.items[i].leaving)
    }

    fn open_new_window(&mut self, i: usize) {
        crate::picker::hide();
        if !self.items[i].running() {
            self.launch_item(i);
            return;
        }
        let it = &mut self.items[i];
        let profile = it.profile_directory.clone().or_else(|| it.wins.iter().find_map(|w| w.profile_directory.clone()));
        let relaunch = it.wins.iter().find_map(|w| w.relaunch.clone());
        if shell::new_window(it.exe.as_deref(), it.launch.as_deref(), relaunch.as_deref(), profile.as_deref()) {
            it.launching = true;
            it.launch_started = Instant::now();
            it.wins_at_launch = it.wins.len();
        }
        self.wake();
    }

    fn launch_item(&mut self, i: usize) -> bool {
        let it = &mut self.items[i];
        let Some(l) = it.launch.clone() else { return false };
        shell::launch(&l);
        if it.folder {
            if self.cfg.launch_bounce {
                it.bounce_t = 0.001;
            }
        } else {
            it.launching = true;
            it.launch_started = Instant::now();
            it.wins_at_launch = 0;
        }
        self.wake();
        true
    }

    fn click(&mut self, i: usize) -> Option<Act> {
        self.wake();
        let it = &mut self.items[i];
        if it.trash {
            shell::launch(TRASH);
            return None;
        }
        if it.stack {
            self.downloads_menu(i);
            return None;
        }
        if it.launch.as_deref() == Some(APPS_ITEM) {
            return Some(Act::OpenApps);
        }
        if let Some(spec) = it.launch.as_deref() {
            if crate::wechat::is_client(spec, it.exe.as_deref())
                && !it.wins.iter().any(|w| unsafe { IsWindowVisible(w.hwnd) }.as_bool())
            {
                if let Some(session) = crate::wechat::find(spec, it.exe.as_deref()) {
                    return Some(Act::RecallWeChat(session));
                }
            }
        }
        if !self.items[i].running() {
            self.launch_item(i);
            return None;
        }
        let it = &mut self.items[i];
        if unsafe { windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState(0x12) } < 0 {
            let wins: Vec<_> = it.wins.iter().map(|w| w.hwnd).filter(|&h| !unsafe { IsIconic(h) }.as_bool()).collect();
            let fg = unsafe { GetForegroundWindow() };
            crate::genie::remember_hidden(&wins);
            if wins.contains(&fg) {
                return Some(Act::Minimize { fg, wins });
            }
            crate::genie::minimize_all(&wins);
            return None;
        }
        let mut fg = unsafe { GetForegroundWindow() };
        if shell::window_pid(fg) == std::process::id() {
            fg = self.last_app;
        }
        if !unsafe { IsIconic(fg) }.as_bool() && it.wins.iter().any(|w| w.hwnd == fg) {
            if self.cfg.click_cycles && it.wins.len() >= 2 {
                let alive = |h: isize| unsafe { IsWindow(HWND(h as *mut _)) }.as_bool();
                if let Some(next) = next_in_ring(&it.ring, fg.0 as isize, alive).map(|h| HWND(h as *mut _)) {
                    if unsafe { IsIconic(next) }.as_bool() {
                        return Some(Act::Restore { front: next, minimized: vec![next] });
                    }
                    shell::activate(next);
                    return None;
                }
            }
            return Some(Act::DockClick { front: fg, wins: it.wins.iter().map(|w| w.hwnd).collect(), active: true });
        }
        let minimized: Vec<HWND> = it.wins.iter().map(|w| w.hwnd).filter(|&h| unsafe { IsIconic(h) }.as_bool()).collect();
        let front = minimized.first().copied().unwrap_or(it.wins[0].hwnd);
        Some(Act::DockClick { front, wins: it.wins.iter().map(|w| w.hwnd).collect(), active: false })
    }

    pub fn icon_rect_for(&mut self, hwnd: HWND) -> (f64, f64, f64, f64) {
        self.peek(1.4);
        let b = self.b();
        match self.items.iter().find(|i| !i.leaving && i.wins.iter().any(|w| w.hwnd == hwnd)) {
            Some(it) => self.icon_screen(it.pos_x.value, it.size),
            None => {
                let span = if self.edge().vertical() { self.win_h } else { self.win_w };
                self.icon_screen(span / 2.0 - b / 2.0, b)
            }
        }
    }

    fn unpin(&mut self, i: usize) {
        let Some(l) = self.items[i].launch.clone() else { return };
        self.cfg.pinned.retain(|p| !eq_ic(p, &l));
        self.persist();
        self.items[i].leaving = true;
        self.refresh(false);
    }

    pub fn pin(&mut self, spec: &str) {
        if self.cfg.pinned.iter().any(|p| eq_ic(p, spec)) {
            return;
        }
        self.cfg.pinned.push(spec.to_string());
        self.persist();
        self.refresh(true);
        self.wake();
    }

    fn keep(&mut self, i: usize) {
        let Some(l) = self.items[i].launch.clone() else { return };
        self.cfg.pinned.push(l);
        self.persist();
        self.items.remove(i);
        self.refresh(true);
    }

    fn context_menu(&mut self) -> Option<Act> {
        crate::picker::hide();
        let (mx, my) = self.cursor();
        if self.wing_layout.hit_capsule(mx, my).is_some() {
            return None;
        }
        let idx = self.item_at(self.along(mx, my)).filter(|&i| self.hit_item(i, mx, my));
        let dpi = self.dpi;
        let mut p = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut p);
        }
        enum Do {
            Hide,
            QuitDock,
            Settings,
            Apps,
            OpenTrash,
            EmptyTrash,
            Activate(HWND),
            Launch,
            NewWindow,
            ShowAll,
            MinimizeAll,
            Unpin,
            Keep,
            Explorer,
            QuitApp,
            CloseCurrent(HWND, u32),
            CloseTab(HWND, u32),
            HideStack,
            FolderStack,
            ForgetRecent,
            ToggleRecents,
            ToggleStack,
            ToggleTransparent,
            OpenClipboard,
            OpenSysMon,
        }
        let mut entries: Vec<Entry> = Vec::new();
        let mut acts: Vec<Option<Do>> = Vec::new();
        let mut add = |e: Entry, d: Option<Do>| {
            entries.push(e);
            acts.push(d);
        };
        let anchor;
        match idx {
            None => {
                add(Entry::item(if self.cfg.auto_hide { "Turn Hiding Off" } else { "Turn Hiding On" }), Some(Do::Hide));
                add(Entry::item("Transparent Dock").checked(self.cfg.dock_transparent), Some(Do::ToggleTransparent));
                add(Entry::Sep, None);
                add(Entry::item("Show Recent Apps").checked(self.cfg.show_recents), Some(Do::ToggleRecents));
                add(Entry::item("Show Downloads Stack").checked(self.cfg.downloads_stack), Some(Do::ToggleStack));
                add(Entry::Sep, None);
                add(Entry::item("Apps"), Some(Do::Apps));
                add(Entry::item("Clipboard History…").gesture("Win+V"), Some(Do::OpenClipboard));
                add(Entry::item("Activity & Memory Monitor…"), Some(Do::OpenSysMon));
                add(Entry::item("Dock Settings…"), Some(Do::Settings));
                if !self.cfg.menu_bar {
                    add(Entry::Sep, None);
                    add(Entry::item("Quit Dock"), Some(Do::QuitDock));
                }
                anchor = Anchor::Point(p.x, p.y);
            }
            Some(i) => {
                let it = &self.items[i];
                if it.stack {
                    add(Entry::item("Open Downloads"), Some(Do::Launch));
                    add(Entry::item("Remove from Dock"), Some(Do::HideStack));
                } else if it.trash {
                    add(Entry::item("Open"), Some(Do::OpenTrash));
                    add(Entry::item("Empty Recycle Bin"), Some(Do::EmptyTrash));
                } else if it.launch.as_deref() == Some(APPS_ITEM) {
                    add(Entry::item("Open"), Some(Do::Launch));
                    add(Entry::Sep, None);
                    add(Entry::item("Dock Settings…"), Some(Do::Settings));
                    if it.pinned() {
                        add(Entry::item("Remove from Dock"), Some(Do::Unpin));
                    }
                } else {
                    for w in it.wins.iter().take(12) {
                        let t: String = if w.title.chars().count() > 48 {
                            w.title.chars().take(47).chain(Some('…')).collect()
                        } else {
                            w.title.clone()
                        };
                        add(Entry::named(t), Some(Do::Activate(w.hwnd)));
                    }
                    if it.running() {
                        add(Entry::Sep, None);
                        add(Entry::item("New Window").gesture("Shift+Click"), Some(Do::NewWindow));
                        let target = it
                            .wins
                            .iter()
                            .find(|w| w.hwnd == self.last_app)
                            .or_else(|| it.wins.iter().find(|w| !unsafe { IsIconic(w.hwnd) }.as_bool()))
                            .or_else(|| it.wins.first());
                        if let Some(w) = target {
                            add(Entry::item("Close Current Window…"), Some(Do::CloseCurrent(w.hwnd, w.pid)));
                        }
                        if let Some(w) = target.filter(|w| w.exe.as_deref().or(it.exe.as_deref()).is_some_and(tab_app)) {
                            add(
                                Entry::item("Close Current Tab").gesture("Ctrl+W"),
                                Some(Do::CloseTab(w.hwnd, shell::window_pid(w.hwnd))),
                            );
                        }
                    } else if it.launch.is_some() {
                        add(Entry::item("Open"), Some(Do::Launch));
                    }
                    if it.folder {
                        add(Entry::item("Recent Items").gesture("Shift+Click"), Some(Do::FolderStack));
                    }
                    if it.wins.len() >= 2 {
                        add(Entry::item("Show All Windows"), Some(Do::ShowAll));
                        add(Entry::item("Minimize All"), Some(Do::MinimizeAll));
                        add(Entry::Sep, None);
                    }
                    if !it.pinned() && !it.running() && self.cfg.recent.iter().any(|r| r["Key"] == it.key.as_str()) {
                        add(Entry::item("Remove from Recents"), Some(Do::ForgetRecent));
                    }
                    if it.pinned() {
                        add(Entry::item("Remove from Dock"), Some(Do::Unpin));
                    } else if it.launch.is_some() {
                        add(Entry::item("Keep in Dock"), Some(Do::Keep));
                    }
                    if it.exe.as_ref().is_some_and(|e| std::path::Path::new(e).exists()) {
                        add(Entry::item("Show in Explorer"), Some(Do::Explorer));
                    }
                    add(Entry::Sep, None);
                    add(Entry::item("Dock Settings…"), Some(Do::Settings));
                    if it.running() {
                        add(Entry::Sep, None);
                        add(Entry::item(crate::i18n::fill("Quit {}…", &it.name)), Some(Do::QuitApp));
                    }
                }
                anchor = self.menu_anchor(i);
            }
        }
        let chosen = self.popup(&entries, anchor, dpi);
        self.wake();
        let d = chosen.and_then(|c| acts.get_mut(c).and_then(|a| a.take()))?;
        let i = idx.unwrap_or(0);
        match d {
            Do::Hide => self.set_auto_hide(!self.cfg.auto_hide),
            Do::QuitDock => {
                crate::alert::confirm_quit_dock();
            }
            Do::Settings => return Some(Act::OpenSettings),
            Do::Apps => return Some(Act::OpenApps),
            Do::OpenTrash => shell::launch(TRASH),
            Do::EmptyTrash => {
                crate::alert::confirm_empty_trash();
            }
            Do::Activate(h) if unsafe { IsIconic(h) }.as_bool() => {
                return Some(Act::Restore { front: h, minimized: vec![h] });
            }
            Do::Activate(h) => shell::activate(h),
            Do::FolderStack => self.downloads_menu(i),
            Do::Launch => {
                if self.items[i].launch.as_deref() == Some(APPS_ITEM) {
                    return Some(Act::OpenApps);
                }
                if let Some(l) = self.items[i].launch.clone() {
                    if let Some(session) = crate::wechat::find(&l, self.items[i].exe.as_deref()) {
                        return Some(Act::RecallWeChat(session));
                    }
                    shell::launch(&l);
                }
            }
            Do::NewWindow => self.open_new_window(i),
            Do::ShowAll => {
                let wins: Vec<HWND> = self.items[i].wins.iter().map(|w| w.hwnd).collect();
                let iconic = |h: &HWND| unsafe { IsIconic(*h) }.as_bool();
                for h in wins.iter().rev().filter(|h| !iconic(h)) {
                    shell::raise(*h);
                }
                let minimized: Vec<HWND> = wins.iter().copied().filter(iconic).collect();
                let front = wins.iter().copied().find(|h| !iconic(h)).or(minimized.first().copied())?;
                if minimized.is_empty() {
                    shell::activate(front);
                    return None;
                }
                return Some(Act::Restore { front, minimized });
            }
            Do::MinimizeAll => {
                let wins: Vec<HWND> = self.items[i].wins.iter().map(|w| w.hwnd).collect();
                let front = self.last_app;
                if wins.contains(&front) && !unsafe { IsIconic(front) }.as_bool() {
                    unsafe {
                        let _ = windows::Win32::Graphics::Dwm::DwmFlush();
                        let _ = windows::Win32::Graphics::Dwm::DwmFlush();
                    }
                    return Some(Act::Minimize { fg: front, wins });
                }
                crate::genie::minimize_all(&wins);
            }
            Do::Unpin => self.unpin(i),
            Do::Keep => self.keep(i),
            Do::Explorer => {
                if let Some(e) = self.items[i].exe.clone() {
                    shell::show_in_explorer(&e);
                }
            }
            Do::CloseTab(h, pid) => close_tab(h, pid),
            Do::CloseCurrent(h, pid) => {
                if let Some(w) = self.items[i].wins.iter().find(|w| w.hwnd == h && w.pid == pid) {
                    let title_clip: String = w.title.chars().take(70).collect();
                    let body = crate::i18n::fill("Close the window “{}”?", &title_clip);
                    let target = (w.hwnd.0 as isize, w.pid);
                    crate::alert::post(crate::alert::AlertReq {
                        icon: crate::alert::AlertIcon::Warning,
                        title: crate::i18n::t("Close Current Window…").trim_end_matches('…').to_string(),
                        body,
                        confirm_label: crate::i18n::t("Close").into(),
                        cancel_label: Some(crate::i18n::t("Cancel").into()),
                        tone: crate::alert::AlertTone::Destructive,
                        default_confirm: false,
                        on_confirm: Some(Box::new(move || request_close(&[target]))),
                    });
                }
            }
            Do::QuitApp => {
                let it = &self.items[i];
                let targets: Vec<(isize, u32)> = it.wins.iter().map(|w| (w.hwnd.0 as isize, w.pid)).collect();
                crate::alert::confirm_close_all(&it.name, targets);
            }
            Do::ToggleRecents => {
                self.cfg.show_recents = !self.cfg.show_recents;
                self.persist();
                self.refresh(false);
            }
            Do::ToggleStack => {
                self.cfg.downloads_stack = !self.cfg.downloads_stack;
                self.persist();
                self.refresh(false);
            }
            Do::ToggleTransparent => {
                let old = self.cfg.clone();
                self.cfg.dock_transparent = !self.cfg.dock_transparent;
                self.persist();
                self.settings_changed(&old, true);
            }
            Do::OpenClipboard => return Some(Act::OpenClipboard),
            Do::OpenSysMon => return Some(Act::OpenSysMon),
            Do::HideStack => {
                self.cfg.downloads_stack = false;
                self.persist();
                self.items[i].leaving = true;
                self.refresh(false);
            }
            Do::ForgetRecent => {
                let key = self.items[i].key.clone();
                self.cfg.recent.retain(|r| r["Key"] != key.as_str());
                self.persist();
                self.refresh(false);
            }
        }
        None
    }

    fn backdrop_tick(&mut self) {
        let (frames, layout) = std::mem::take(&mut self.bd_due);
        self.bd_last = self.clock.elapsed().as_secs_f64();
        let Some(b) = self.backdrop.as_mut().filter(|_| !self.cfg.dock_transparent && self.cfg.live_glass) else { return };
        if frames {
            b.handled(false);
        }
        if layout {
            b.handled(true);
            unsafe { SetTimer(self.hwnd, TIMER_BACKDROP_RECHECK, 100, None) };
        }
        if self.hidden {
            b.clear();
        } else if b.update(b.region()) {
            self.backdrop_gen += 1;
            self.wake();
        }
    }

    fn popup(&mut self, entries: &[Entry], anchor: Anchor, dpi: f64) -> Option<usize> {
        self.menu_up = true;
        self.label_alpha.snap(0.0);
        self.frame();
        let chosen = menu::popup(self.hwnd, entries, anchor, dpi);
        self.menu_up = false;
        chosen
    }

    fn drop_files(&mut self, files: &[String], x: i32, y: i32) {
        self.wake();
        let (mx, my) = (x as f64 / self.dpi - self.win_x(), y as f64 / self.dpi - self.win_y());
        let Some(i) = self.item_at(self.along(mx, my)) else { return };
        let it = &mut self.items[i];
        if it.trash {
            crate::dropfiles::recycle(files);
            return;
        }
        if it.stack || it.folder || it.launch.as_deref() == Some(APPS_ITEM) {
            return;
        }
        let aumid = it.aumid.clone().or_else(|| {
            it.launch
                .as_deref()
                .filter(|l| l.len() > 17 && l.is_char_boundary(17) && l[..17].eq_ignore_ascii_case("shell:AppsFolder\\"))
                .map(|l| l[17..].to_string())
        });
        let target = it.exe.clone().or_else(|| it.launch.clone());
        crate::dropfiles::open_with(target.as_deref(), aumid.as_deref(), files);
        if !it.running() {
            it.launching = true;
        }
    }

    fn downloads_menu(&mut self, i: usize) {
        let Some(mut dir) = self.items[i].launch.clone() else { return };
        let mut parents = Vec::new();
        loop {
            let (tx, rx) = std::sync::mpsc::channel();
            let d = dir.clone();
            static LISTING: Mutex<()> = Mutex::new(());
            let _ = std::thread::Builder::new().name("folder-stack".into()).spawn(move || {
                let Ok(_permit) = LISTING.try_lock() else { return };
                use std::cmp::Reverse;
                let mut newest = std::collections::BinaryHeap::with_capacity(16);
                let Ok(rd) = std::fs::read_dir(&d) else { return };
                let start = Instant::now();
                for e in rd.flatten() {
                    if start.elapsed() > Duration::from_millis(170) {
                        return;
                    }
                    let name = e.file_name().to_string_lossy().into_owned();
                    if name.starts_with('.') || name.eq_ignore_ascii_case("desktop.ini") {
                        continue;
                    }
                    let Ok(md) = e.metadata() else { continue };
                    let Ok(t) = md.created().or_else(|_| md.modified()) else { continue };
                    newest.push(Reverse((t, name, e.path().to_string_lossy().into_owned(), md.is_dir())));
                    if newest.len() > 15 {
                        newest.pop();
                    }
                }
                let files: Vec<_> = newest.into_sorted_vec().into_iter().map(|v| v.0).collect();
                let _ = tx.send(files);
            });
            let Ok(files) = rx.recv_timeout(Duration::from_millis(180)) else {
                shell::launch(&dir);
                return;
            };
            let mut entries: Vec<Entry> = files
                .iter()
                .map(|f| {
                    let t: String = if f.1.chars().count() > 44 {
                        f.1.chars().take(43).chain(Some('…')).collect()
                    } else {
                        f.1.clone()
                    };
                    if f.3 { Entry::named(t).gesture("›") } else { Entry::named(t) }
                })
                .collect();
            if entries.is_empty() {
                entries.push(Entry::item("No files").enabled(false));
            }
            if !parents.is_empty() {
                entries.insert(0, Entry::item("Back").gesture("‹"));
            }
            entries.push(Entry::Sep);
            entries.push(Entry::item("Open in Explorer"));
            let anchor = self.menu_anchor(i);
            let n = entries.len();
            let chosen = self.popup(&entries, anchor, self.dpi);
            self.wake();
            let Some(c) = chosen else { return };
            if c == n - 1 {
                shell::launch(&dir);
                return;
            }
            if c == 0 && !parents.is_empty() {
                dir = parents.pop().unwrap();
                continue;
            }
            let Some(file) = files.get(c - usize::from(!parents.is_empty())) else { return };
            if !file.3 || parents.len() >= 16 {
                shell::launch(&file.2);
                return;
            }
            parents.push(dir);
            dir = file.2.clone();
        }
    }

    // -------------------------------------------------------------- frame (analytical physics + GPU render)

    pub fn frame(&mut self) {
        if self.hidden {
            self.awake = false;
            return;
        }
        let t = self.clock.elapsed().as_secs_f64();
        let dt = (t - self.last_t).clamp(0.0, 0.05);
        self.last_t = t;
        let now = Instant::now();
        let instant = self.cfg.reduce_motion;

        if self.pressed.is_some() {
            self.track_drag(dt);
        } else if self.drag_tilt.advance(0.0, anim::DRAG_TILT, dt, instant) {
            // settle pendulum back to upright
        }

        let (b, gap, plate_h, mag) = (self.b(), self.gap(), self.plate_h(), self.cfg.magnify);
        let (mx, my) = self.cursor();
        let edge = self.edge();
        let side = edge.vertical();
        let span = if side { self.win_h } else { self.win_w };
        let pointer = self.along(mx, my);
        let plate_bottom = self.win_h - self.bottom_gap();
        let plate_top = plate_bottom - plate_h;
        let tallest = self.items.iter().map(|i| i.size).fold(b, f64::max);
        let (px0, _, pw0, _) = self.plate_box();

        let mut hovering = self.hide.value < 0.5
            && pointer >= self.plate_left
            && pointer <= self.plate_left + self.plate_w
            && match edge {
                DockEdge::Bottom => my >= plate_bottom - icon_pad(edge) - tallest - 6.0 && my <= self.win_h + 2.0,
                DockEdge::Left => mx >= px0 - 6.0 && mx <= px0 + pw0 + tallest + 6.0,
                DockEdge::Right => mx >= px0 - tallest - 6.0 && mx <= px0 + pw0 + 6.0,
            };
        if self.dragging {
            hovering = match edge {
                DockEdge::Bottom => my >= plate_top - 70.0,
                DockEdge::Left => mx <= px0 + pw0 + 70.0,
                DockEdge::Right => mx >= px0 - 70.0,
            };
        }

        // Auto-hide analytical spring with approach-velocity boost
        let cross = match edge {
            DockEdge::Bottom => my,
            DockEdge::Left => -mx,
            DockEdge::Right => mx,
        };
        let toward = (cross - self.last_cross.replace(cross).unwrap_or(cross)) / dt.max(0.004);
        let boost = if self.hide.value > 0.0 && !self.fullscreen { (toward / 900.0).clamp(0.0, 1.0) } else { 0.0 };
        let hide_spec = anim::AUTO_HIDE.scaled((1.0 + 0.45 * boost) * self.cfg.hide_speed.clamp(0.25, 4.0));
        let slides = self.cfg.auto_hide || self.fullscreen;
        let mut show = true;
        let mut moving = false;
        let prev_wing_cap = if self.hide.value < 0.5 && !self.dragging && !self.menu_up {
            self.wing_layout.hit_capsule(mx, my)
        } else {
            None
        };
        if slides {
            if hovering
                || prev_wing_cap.is_some()
                || self.wing_pressed.is_some()
                || self.dragging
                || self.pressed.is_some()
                || self.at_bottom_edge()
                || crate::picker::is_open()
            {
                self.last_near = now;
            }
            show = (now < self.peek_until && !self.fullscreen)
                || now_secs(now, self.last_near) < self.cfg.hide_delay_ms / 1000.0;
            let goal = if show { 0.0 } else { 1.0 };
            moving |= self.hide.advance(goal, hide_spec, dt, instant);
            self.hide.value = self.hide.value.clamp(0.0, 1.0);
        } else {
            moving |= self.hide.advance(0.0, hide_spec, dt, instant);
            self.hide.value = self.hide.value.clamp(0.0, 1.0);
        }

        // Precompute shared analytical spring matrices ONCE per frame for all icons!
        let speed = self.cfg.magnify_speed.clamp(0.25, 4.0);
        let scale_coeff = (if hovering { anim::MAGNIFY_IN } else { anim::MAGNIFY_OUT }).scaled(speed).coeff(dt, instant);
        let pres_coeff = anim::PRESENCE.coeff(dt, instant);
        let press_coeff = anim::PRESS.coeff(dt, instant);
        let dot_coeff = anim::DOT.coeff(dt, instant);
        let slot_coeff = anim::SLOT_REORDER.coeff(dt, instant);

        // Liquid lens smooth tracking
        let lit = hovering && !instant && !self.dragging;
        if lit {
            if !self.lens_active {
                self.lens_x.snap(pointer);
                self.lens_active = true;
            } else {
                moving |= self.lens_x.advance(pointer, anim::LENS_TRACK.scaled(speed.sqrt()), dt, false);
            }
        }
        moving |= self.lens_power.advance(if lit { 1.0 } else { 0.0 }, anim::FADE, dt, instant);
        self.lens_power.value = self.lens_power.value.clamp(0.0, 1.0);
        if self.lens_power.value <= 0.001 && !lit {
            self.lens_active = false;
        }

        // Magnification wave from resting layout (zero feedback oscillation)
        let rest_w = self.width(|_| 1.0) + self.along_pad() * 2.0;
        let mut x = (span - rest_w) / 2.0 + self.along_pad();
        let r = (b + gap) * 3.0;
        let mut shift = 0.0;
        let fg = unsafe { GetForegroundWindow() };
        let fg_root = unsafe { GetAncestor(fg, GA_ROOTOWNER) };
        let pressed_key = self.pressed.as_deref();
        let dots_on = self.cfg.window_dots;

        for it in &mut self.items {
            if it.sep_before {
                x += gap + 1.0;
            }
            let center = x + b * it.presence.value * 0.5;
            x += (b + gap) * it.presence.value;

            let target_scale = if hovering { 1.0 + (mag - 1.0) * anim::wave(pointer - center, r) } else { 1.0 };
            shift += focus_offset(center - pointer, b, b + gap, target_scale, it.presence.value);

            moving |= it.scale.step(target_scale, scale_coeff);
            it.scale.value = it.scale.value.clamp(1.0, (mag + 0.08).max(1.0));

            moving |= it.presence.step(if it.leaving { 0.0 } else { 1.0 }, pres_coeff);
            it.presence.value = it.presence.value.clamp(0.0, 1.0);

            let is_pressed = pressed_key == Some(it.key.as_str()) && !self.dragging;
            moving |= it.press.step(if is_pressed { 1.0 } else { 0.0 }, press_coeff);

            if it.attention {
                let timed_out = !self.cfg.attention_repeat
                    && it.attention_started.elapsed().as_secs_f64() > ATTENTION_CYCLE * 5.0;
                if it.wins.is_empty() || it.wins.iter().any(|w| w.hwnd == fg || w.hwnd == fg_root) || timed_out {
                    it.attention = false;
                }
            }
            if (it.launching && self.cfg.launch_bounce) || it.attention || it.bounce_t > 0.0 {
                moving = true;
            }
        }
        self.items.retain(|i| !(i.leaving && i.presence.value < 0.008));

        let content_w = self.width(|i| i.scale.value);
        self.plate_w = content_w + self.along_pad() * 2.0;
        let margin = (span - self.plate_w) * 0.5;
        let room = margin.max(0.0).min(b * 0.65);
        let shift_goal = shift.clamp(-room, room);
        moving |= self.focus_shift.step(shift_goal, scale_coeff);
        self.focus_shift.value = self.focus_shift.value.clamp(-room, room);
        self.plate_left = margin + self.focus_shift.value;

        // Compute bottom Dock Left (Music) & Right (Desktop / Snip / Lock) wing capsules
        let want_expand = if self.wing_media.is_some() { 1.0 } else { 0.0 };
        moving |= self.wing_expand.advance(want_expand, anim::FADE, dt, instant);
        self.wing_expand.value = self.wing_expand.value.clamp(0.0, 1.0);
        self.wing_layout = if self.main_dock() && edge == DockEdge::Bottom {
            let mag_exc = 1.125 * b * (mag - 1.0).max(0.0);
            WingLayout::compute(
                self.screen_w,
                self.win_w,
                rest_w,
                mag_exc,
                self.plate_left,
                plate_top,
                self.plate_w,
                plate_h,
                self.wing_expand.value,
            )
        } else {
            WingLayout::default()
        };
        let wing_active = self.hide.value < 0.5 && !self.dragging && !self.menu_up;
        self.wing_hover = if wing_active { self.wing_layout.hit(mx, my) } else { None };
        self.wing_capsule_hover = if wing_active { self.wing_layout.hit_capsule(mx, my) } else { None };

        // Place icons along the dock with smooth spring reorder
        self.hovered = None;
        self.seps.clear();
        let mut x = self.plate_left + self.along_pad();
        for (idx, it) in self.items.iter_mut().enumerate() {
            if it.sep_before {
                self.seps.push(x + 0.5);
                x += gap + 1.0;
            }
            let size = b * it.scale.value * it.presence.value;
            it.slot_x = x;
            if it.displaced {
                let still = it.pos_x.step(x, slot_coeff);
                it.displaced = still;
                moving |= still;
            } else {
                it.pos_x.snap(x);
            }
            it.size = size;

            if it.attention || it.attention_bounce {
                let prev = it.bounce_t % ATTENTION_CYCLE;
                it.bounce_t += dt;
                it.attention_bounce = true;
                let cur = it.bounce_t % ATTENTION_CYCLE;
                if !it.attention && cur < prev {
                    it.bounce_t = 0.0;
                    it.attention_bounce = false;
                }
            } else if (it.launching && self.cfg.launch_bounce) || it.bounce_t > 0.0 {
                let prev = it.bounce_t % LAUNCH_PERIOD;
                it.bounce_t += dt * if it.launching || it.folder { 1.0 } else { 1.45 };
                let cur = it.bounce_t % LAUNCH_PERIOD;
                if !it.launching && cur < prev {
                    it.bounce_t = 0.0;
                }
            }

            let want_dot = if it.running() { 1.0 } else { 0.0 };
            moving |= it.dot.step(want_dot, dot_coeff);
            let want_dots = if dots_on { it.wins.len().clamp(1, MAX_DOTS) as f64 } else { 1.0 };
            moving |= it.dots.step(want_dots, dot_coeff);

            if hovering && !self.dragging && pointer >= x - gap * 0.5 && pointer < x + size + gap * 0.5 {
                self.hovered = Some(idx);
            }
            x += (b * it.scale.value + gap) * it.presence.value;
        }

        if self.drag_files {
            self.publish_drop_zones(gap);
            self.spring_tick();
        } else {
            self.spring = None;
            self.picker_tick();
        }
        if self.cfg.attention_repeat && self.items.iter().any(|i| i.attention) {
            self.peek(ATTENTION_CYCLE);
        }

        // Morphing hover tooltip pill (spring-interpolated X / Y / Width + Opacity)
        let wing_tip = if self.hovered.is_none() && !self.menu_up && !crate::picker::is_open() {
            self.wing_hover
        } else {
            None
        };
        let want_label = if (self.hovered.is_some() || wing_tip.is_some()) && !self.menu_up && !crate::picker::is_open() {
            1.0
        } else {
            0.0
        };
        if let Some(i) = self.hovered {
            let item = &self.items[i];
            let name = if item.key == "trash" || item.key == "downloads" || item.launch.as_deref() == Some(APPS_ITEM) {
                crate::i18n::t(&item.name)
            } else {
                &item.name
            };
            if self.label.as_ref().map(|l| l.0.as_str()) != Some(name) {
                let font = Font { face: gfx::ui_face(), px: (14.0 * self.dpi).round().max(9.0) as i32, weight: 500 };
                self.label = crate::dwrite::rasterize(name, font, true).map(|m| (name.to_string(), m));
                self.label_ver = self.label_ver.wrapping_add(1);
            }
            if let Some((_, txt)) = &self.label {
                let it = &self.items[i];
                let (lw, lh) = (txt.w as f64 / self.dpi + 22.0, txt.h as f64 / self.dpi + 10.0);
                let (ix, iy) = self.icon_xy(it.pos_x.value, it.size, 0.0);
                let (tx, ty) = match edge {
                    DockEdge::Bottom => (
                        (it.pos_x.value + it.size * 0.5 - lw * 0.5).clamp(4.0, (self.win_w - lw - 4.0).max(4.0)),
                        iy - lh - 10.0,
                    ),
                    DockEdge::Left => (
                        (ix + it.size + 10.0).min((self.win_w - lw - 4.0).max(4.0)),
                        (it.pos_x.value + it.size * 0.5 - lh * 0.5).clamp(4.0, (self.win_h - lh - 4.0).max(4.0)),
                    ),
                    DockEdge::Right => (
                        (ix - lw - 10.0).max(4.0),
                        (it.pos_x.value + it.size * 0.5 - lh * 0.5).clamp(4.0, (self.win_h - lh - 4.0).max(4.0)),
                    ),
                };
                if self.label_alpha.value <= 0.05 || instant || self.label_w.value <= 1.0 {
                    self.label_x.snap(tx);
                    self.label_y.snap(ty);
                    self.label_w.snap(lw);
                } else {
                    let lc = anim::LABEL_GLIDE.coeff(dt, false);
                    moving |= self.label_x.step(tx, lc);
                    moving |= self.label_y.step(ty, lc);
                    moving |= self.label_w.step(lw, lc);
                }
                self.label_h = lh;
            }
        } else if let Some(btn) = wing_tip {
            let playing = self.wing_media.as_ref().is_some_and(|m| m.playing);
            let name = btn.label(playing);
            if self.label.as_ref().map(|l| l.0.as_str()) != Some(name) {
                let font = Font { face: gfx::ui_face(), px: (14.0 * self.dpi).round().max(9.0) as i32, weight: 500 };
                self.label = crate::dwrite::rasterize(name, font, true).map(|m| (name.to_string(), m));
                self.label_ver = self.label_ver.wrapping_add(1);
            }
            if let (Some((_, txt)), Some((bx, by, bw, _))) = (&self.label, self.wing_layout.button_rect(btn)) {
                let (lw, lh) = (txt.w as f64 / self.dpi + 22.0, txt.h as f64 / self.dpi + 10.0);
                let tx = (bx + bw * 0.5 - lw * 0.5).clamp(4.0, (self.win_w - lw - 4.0).max(4.0));
                let ty = by - lh - 10.0;
                if self.label_alpha.value <= 0.05 || instant || self.label_w.value <= 1.0 {
                    self.label_x.snap(tx);
                    self.label_y.snap(ty);
                    self.label_w.snap(lw);
                } else {
                    let lc = anim::LABEL_GLIDE.coeff(dt, false);
                    moving |= self.label_x.step(tx, lc);
                    moving |= self.label_y.step(ty, lc);
                    moving |= self.label_w.step(lw, lc);
                }
                self.label_h = lh;
            }
        }
        moving |= self.label_alpha.advance(want_label, anim::FADE, dt, instant);
        self.label_alpha.value = self.label_alpha.value.clamp(0.0, 1.0);

        self.render_gpu();

        if self.fullscreen && !show && self.hide.value >= 0.995 {
            self.conceal();
            return;
        }
        let peeking = now < self.peek_until && !self.fullscreen;
        let hide_target = if slides && !peeking && now_secs(now, self.last_near) >= self.cfg.hide_delay_ms / 1000.0 {
            1.0
        } else {
            0.0
        };
        if !moving
            && !self.dragging
            && self.pressed.is_none()
            && self.wing_pressed.is_none()
            && self.wing_capsule_hover.is_none()
            && (self.hide.value - hide_target).abs() < 0.001
            && self.hide.velocity == 0.0
            && !hovering
            && self.items.iter().all(|i| !i.leaving)
        {
            self.awake = false;
            if let Some(g) = self.gpu.as_mut() {
                g.trim_cache(64);
            }
        }
    }

    fn publish_drop_zones(&self, gap: f64) {
        use crate::dropfiles::Zone;
        let (d, wx, wy) = (self.dpi, self.win_x(), self.win_y());
        let (ox, oy) = self.slide_offset();
        let (px, py, pw, ph) = self.plate_box();
        let edge = self.edge();
        let outer = match edge {
            DockEdge::Bottom => py + ph,
            DockEdge::Left => px,
            DockEdge::Right => px + pw,
        };
        let win_h = self.win_h;
        let zones = self
            .items
            .iter()
            .filter(|it| !it.leaving && !it.stack && !it.folder && (it.trash || it.launch.is_some() || it.exe.is_some() || it.aumid.is_some()))
            .map(|it| {
                let g = gap * 0.5;
                let cross = crate::config::icon_cross(edge, outer, icon_pad(edge), it.size, 0.0);
                let (ix, iy) = match edge {
                    DockEdge::Bottom => (it.pos_x.value, cross),
                    DockEdge::Left | DockEdge::Right => (cross, it.pos_x.value),
                };
                let (l, t, r, btm) = match edge {
                    DockEdge::Bottom => (it.pos_x.value - g, iy - 8.0, it.pos_x.value + it.size + g, win_h),
                    DockEdge::Left => (px, it.pos_x.value - g, ix + it.size + 8.0, it.pos_x.value + it.size + g),
                    DockEdge::Right => (ix - 8.0, it.pos_x.value - g, px + pw, it.pos_x.value + it.size + g),
                };
                (
                    ((wx + l + ox) * d).round() as i32,
                    ((wy + t + oy) * d).round() as i32,
                    ((wx + r + ox) * d).round() as i32,
                    ((wy + btm + oy) * d).round() as i32,
                    if it.trash { Zone::Trash } else { Zone::Open },
                )
            })
            .collect();
        crate::dropfiles::set_zones(self.hwnd, zones);
    }

    fn spring_tick(&mut self) {
        let cand = self.hovered.filter(|&i| !self.items[i].leaving && !self.items[i].wins.is_empty());
        let Some(i) = cand else {
            self.spring = None;
            return;
        };
        let key = self.items[i].key.clone();
        match &mut self.spring {
            Some((k, since, done)) if *k == key => {
                if *done || since.elapsed().as_secs_f64() < SPRING_DWELL {
                    return;
                }
                *done = true;
            }
            _ => {
                self.spring = Some((key, Instant::now(), false));
                return;
            }
        }
        let wins = &self.items[i].wins;
        let h = wins.iter().find(|w| unsafe { !IsIconic(w.hwnd).as_bool() }).unwrap_or(&wins[0]).hwnd;
        shell::bring_up(h);
    }

    fn picker_tick(&mut self) {
        let cand = self
            .hovered
            .filter(|_| self.cfg.window_preview && !self.menu_up && !self.dragging && self.pressed.is_none() && self.hide.value < 0.05)
            .filter(|&i| !self.items[i].leaving && self.items[i].wins.len() >= 2);
        let Some(i) = cand else {
            self.picker_hover = None;
            return;
        };
        let key = self.items[i].key.clone();
        match &mut self.picker_hover {
            Some((k, since, done)) if *k == key => {
                if *done || since.elapsed().as_secs_f64() < PICKER_DWELL {
                    return;
                }
                *done = true;
            }
            _ => {
                self.picker_hover = Some((key, Instant::now(), false));
                return;
            }
        }
        if !crate::picker::available() || crate::picker::open_for(&self.items[i].key) {
            return;
        }
        let it = &self.items[i];
        let d = self.dpi;
        let (sx, sy, w, h) = self.icon_screen(it.pos_x.value, it.size);
        let (ox, oy) = self.slide_offset();
        let anchor = RECT {
            left: ((sx + ox) * d).round() as i32,
            top: ((sy + oy) * d).round() as i32,
            right: ((sx + ox + w) * d).round() as i32,
            bottom: ((sy + oy + h) * d).round() as i32,
        };
        let mut wins: Vec<(isize, String)> = it.wins.iter().map(|w| (w.hwnd.0 as isize, w.title.clone())).collect();
        wins.sort_by_key(|w| it.ring.iter().position(|h| *h == w.0).unwrap_or(usize::MAX));
        crate::picker::show(crate::picker::Request {
            key: it.key.clone(),
            wins,
            icon: it.icon.as_deref().cloned(),
            anchor,
            monitor: self.display.rect,
            scale: d as f32,
            motion: !self.cfg.reduce_motion,
            dock: self.hwnd.0 as isize,
            side: match self.edge() {
                DockEdge::Left => 1,
                DockEdge::Right => -1,
                DockEdge::Bottom => 0,
            },
        });
    }

    fn width(&self, scale: impl Fn(&Item) -> f64) -> f64 {
        let (b, gap) = (self.b(), self.gap());
        let mut w = 0.0;
        for it in &self.items {
            if it.sep_before {
                w += gap + 1.0;
            }
            w += (b * scale(it) + gap) * it.presence.value;
        }
        (w - gap).max(0.0)
    }

    fn compute_frame_hash(&self, pw: u32, ph: u32, win_x: f64, win_y: f64) -> u64 {
        let mut h: u64 = 0xcbf29ce484222325;
        let mut mix = |v: u64| {
            h ^= v;
            h = h.wrapping_mul(0x100000001b3);
        };
        mix(pw as u64);
        mix(ph as u64);
        mix(win_x.to_bits());
        mix(win_y.to_bits());
        mix(self.hide.value.to_bits());
        mix(self.plate_left.to_bits());
        mix(self.plate_w.to_bits());
        mix(self.lens_x.value.to_bits());
        mix(self.lens_power.value.to_bits());
        mix(self.label_alpha.value.to_bits());
        mix(self.label_x.value.to_bits());
        mix(self.label_y.value.to_bits());
        mix(self.label_w.value.to_bits());
        mix(self.drag_x.to_bits());
        mix(self.drag_tilt.value.to_bits());
        mix(
            (self.dragging as u64)
                | ((self.drag_out as u64) << 1)
                | ((self.system_dark as u64) << 2)
                | ((self.cfg.dock_transparent as u64) << 3),
        );
        mix(self.backdrop_gen);
        mix(self.label_ver);
        mix(self.wing_expand.value.to_bits());
        mix(self.wing_media.as_ref().map_or(0, crate::music::Media::key_hash));
        mix(
            self.wing_hover.map_or(0u64, |b| (b as u64) + 1)
                | (self.wing_pressed.map_or(0u64, |b| (b as u64) + 1) << 8)
                | (self.wing_capsule_hover.map_or(0u64, |c| (c as u64) + 1) << 16)
                | ((self.wing_dark_ink[0] as u64) << 24)
                | ((self.wing_dark_ink[1] as u64) << 25),
        );
        if let Some(wr) = self.wing_layout.left {
            mix(wr.x.to_bits());
            mix(wr.w.to_bits());
        }
        if let Some(wr) = self.wing_layout.right {
            mix(wr.x.to_bits());
            mix(wr.w.to_bits());
        }
        if self.wing_capsule_hover.is_some() {
            let (mx, _) = self.cursor();
            mix((mx.round() as i64) as u64);
        }
        for it in &self.items {
            mix(it.pos_x.value.to_bits());
            mix(it.size.to_bits());
            mix(it.presence.value.to_bits());
            mix(it.press.value.to_bits());
            mix(it.dot.value.to_bits());
            mix(it.dots.value.to_bits());
            mix(it.bounce_t.to_bits());
            mix(it.badge as u64);
            mix(it.icon.as_ref().map_or(0, |i| Rc::as_ptr(i) as u64));
        }
        h.max(1)
    }

    fn render_gpu(&mut self) {
        self.render_gpu_inner(false);
    }

    fn render_gpu_inner(&mut self, retried: bool) {
        let dpi = self.dpi;
        let d = dpi as f32;
        let (pw, ph) = ((self.win_w * dpi).round().max(1.0) as u32, (self.win_h * dpi).round().max(1.0) as u32);
        let (win_x, win_y) = (self.win_x(), self.win_y());
        let (wx_px, wy_px) = ((win_x * dpi).round() as i32, (win_y * dpi).round() as i32);

        // Rasterize badge numbers lazily only when count or DPI/scale changes (DirectWrite grayscale)
        let b = self.b();
        let badge_h = b * 0.38;
        let badge_px = (badge_h * 0.64 * dpi * self.cfg.magnify).round().max(8.0) as i32;
        for it in &mut self.items {
            if it.badge > 0 && it.badge_text.as_ref().map(|t| (t.0, t.1)) != Some((it.badge, badge_px)) {
                let s = if it.badge > 999 { "999+".to_string() } else { it.badge.to_string() };
                it.badge_text = crate::dwrite::rasterize(&s, Font { face: gfx::ui_face(), px: badge_px, weight: 600 }, true)
                    .map(|m| (it.badge, badge_px, m));
            }
        }

        let edge = self.edge();
        let vertical = edge.vertical();
        let (sox, soy) = self.slide_offset();
        let (plx, ply, plw, plh) = self.plate_box();
        let radius = plate_radius(edge) as f32;

        // Compute tight screen-pixel interactive hit bounds for the invisible input window (`self.hwnd`).
        // The DirectComposition visual window (`vis_hwnd`) is WS_EX_LAYERED | WS_EX_TRANSPARENT so all
        // transparent headroom above/beside the dock and gaps between wing capsules pass clicks straight through.
        let tallest = self.items.iter().map(|i| i.size).fold(b, f64::max);
        let want_rect = (wx_px, wy_px, pw as i32, ph as i32);
        let dr = self.display.rect;
        let clamp_rect = |raw: RECT| -> Option<RECT> {
            let r = RECT {
                left: raw.left.max(dr.left),
                top: raw.top.max(dr.top),
                right: raw.right.min(dr.right),
                bottom: raw.bottom.min(dr.bottom),
            };
            (r.right > r.left && r.bottom > r.top).then_some(r)
        };
        let mut hit_rects: Vec<RECT> = Vec::with_capacity(3);
        if self.hide.value < 0.98 && plw > 1.0 && plh > 1.0 {
            let main_raw = match edge {
                DockEdge::Bottom => {
                    let top_dip = (ply + soy - 2.0).min(ply + soy + plh - icon_pad(edge) - tallest - 2.0);
                    RECT {
                        left: wx_px + ((plx + sox - 2.0) * dpi).floor() as i32,
                        top: wy_px + (top_dip * dpi).floor() as i32,
                        right: wx_px + ((plx + sox + plw + 2.0) * dpi).ceil() as i32,
                        bottom: wy_px + ph as i32,
                    }
                }
                DockEdge::Left => {
                    let right_dip = (plx + sox + plw + 2.0).max(plx + sox + icon_pad(edge) + tallest + 2.0);
                    RECT {
                        left: wx_px,
                        top: wy_px + ((ply + soy - 2.0) * dpi).floor() as i32,
                        right: wx_px + (right_dip * dpi).ceil() as i32,
                        bottom: wy_px + ((ply + soy + plh + 2.0) * dpi).ceil() as i32,
                    }
                }
                DockEdge::Right => {
                    let left_dip = (plx + sox - 2.0).min(plx + sox + plw - icon_pad(edge) - tallest - 2.0);
                    RECT {
                        left: wx_px + (left_dip * dpi).floor() as i32,
                        top: wy_px + ((ply + soy - 2.0) * dpi).floor() as i32,
                        right: wx_px + pw as i32,
                        bottom: wy_px + ((ply + soy + plh + 2.0) * dpi).ceil() as i32,
                    }
                }
            };
            if let Some(r) = clamp_rect(main_raw) {
                hit_rects.push(r);
            }
            for wr in [self.wing_layout.left, self.wing_layout.right].into_iter().flatten() {
                let raw = RECT {
                    left: wx_px + ((wr.x + sox - 2.0) * dpi).floor() as i32,
                    top: wy_px + ((wr.y + soy - 2.0) * dpi).floor() as i32,
                    right: wx_px + ((wr.x + wr.w + sox + 2.0) * dpi).ceil() as i32,
                    bottom: wy_px + ((wr.y + wr.h + soy + 2.0) * dpi).ceil() as i32,
                };
                if let Some(r) = clamp_rect(raw) {
                    hit_rects.push(r);
                }
            }
        }
        let want_hit = if hit_rects.is_empty() {
            (wx_px, wy_px + ph as i32, 0, 0)
        } else {
            let l = hit_rects.iter().map(|r| r.left).min().unwrap();
            let t = hit_rects.iter().map(|r| r.top).min().unwrap();
            let r = hit_rects.iter().map(|r| r.right).max().unwrap();
            let bt = hit_rects.iter().map(|r| r.bottom).max().unwrap();
            (l, t, r - l, bt - t)
        };

        // Skip redundant GPU present if nothing moved
        let frame_hash = self.compute_frame_hash(pw, ph, win_x, win_y);
        if self.drawn_hash == frame_hash
            && self.placed_rect == want_rect
            && self.placed_hit_rect == want_hit
            && self.placed_hit_rects == hit_rects
        {
            return;
        }
        self.drawn_hash = frame_hash;

        // Recover D3D11 device seamlessly if GPU reset occurred
        if self.gpu.as_ref().is_none_or(|g| !g.is_healthy()) {
            self.gpu = DockGpu::new().ok();
            self.placed_rect = (0, 0, 0, 0);
            if let Some(g) = &self.gpu {
                if !self.hidden {
                    g.show();
                }
            }
        }
        let Some(_) = self.gpu.as_ref() else { return };

        // Move/resize click-through visual window and tight hit window ONLY when bounds actually change
        if self.placed_rect != want_rect {
            if let Some(g) = &self.gpu {
                g.set_bounds(want_rect.0, want_rect.1, want_rect.2, want_rect.3, !self.menu_up);
            }
            self.placed_rect = want_rect;
        }
        if self.placed_hit_rect != want_hit || self.placed_hit_rects != hit_rects {
            let flags = if self.menu_up { SWP_NOACTIVATE | SWP_NOZORDER } else { SWP_NOACTIVATE };
            unsafe {
                let _ = SetWindowPos(self.hwnd, HWND_TOPMOST, want_hit.0, want_hit.1, want_hit.2, want_hit.3, flags);
                if hit_rects.len() <= 1 {
                    let _ = SetWindowRgn(self.hwnd, HRGN::default(), false);
                } else {
                    let mut acc = HRGN::default();
                    for rc in &hit_rects {
                        let part = CreateRectRgn(
                            rc.left - want_hit.0,
                            rc.top - want_hit.1,
                            rc.right - want_hit.0,
                            rc.bottom - want_hit.1,
                        );
                        if !part.is_invalid() {
                            if acc.is_invalid() {
                                acc = part;
                            } else {
                                let _ = CombineRgn(acc, acc, part, RGN_OR);
                                let _ = DeleteObject(part);
                            }
                        }
                    }
                    if !acc.is_invalid() && SetWindowRgn(self.hwnd, acc, false) == 0 {
                        let _ = DeleteObject(acc);
                    }
                }
            }
            self.placed_hit_rect = want_hit;
            self.placed_hit_rects = hit_rects;
        }

        let transparent = self.cfg.dock_transparent;
        // Prepare crisp 1:1 native wallpaper + live window backdrop texture (with 16 DIP refraction margin)
        if transparent {
            self.behind = None;
        } else {
            let pad_dip = 16.0;
            let (rl, rt, rr, rb) = match edge {
                DockEdge::Bottom => (win_x, win_y + ply - pad_dip, win_x + self.win_w, win_y + ply + plh + pad_dip),
                DockEdge::Left | DockEdge::Right => (
                    win_x + plx - pad_dip,
                    win_y + ply - pad_dip,
                    win_x + plx + plw + pad_dip,
                    win_y + ply + plh + pad_dip,
                ),
            };
            let dr = self.display.rect;
            let region = RECT {
                left: ((rl * dpi).floor() as i32).max(dr.left),
                top: ((rt * dpi).floor() as i32).max(dr.top),
                right: ((rr * dpi).ceil() as i32).min(dr.right),
                bottom: ((rb * dpi).ceil() as i32).min(dr.bottom),
            };
            let glass_id = self.glass.as_ref().map_or(0, |g| g.data().as_ptr() as usize);
            let bd_cached = self.behind.as_ref().is_some_and(|c| c.0 == region && c.1 == self.backdrop_gen && c.2 == glass_id)
                && self.backdrop.as_ref().filter(|_| self.cfg.live_glass).is_none_or(|b| b.region() == region);
            if !bd_cached {
                let prev = self.behind.take();
                if let Some(g) = &self.glass {
                    if self.wall_strip.as_ref().is_none_or(|w| w.0 != region || w.1 != glass_id) {
                        if let Some(mut strip) = Pixmap::new((region.right - region.left).max(1) as u32, (region.bottom - region.top).max(1) as u32) {
                            let (sx, sy, ox, oy) = self.glass_map;
                            let dx = (self.display.rect.left - region.left) as f32 + ox;
                            let dy = (self.display.rect.top - region.top) as f32 + oy;
                            let quality = if (sx - 1.0).abs() < 0.001 && (sy - 1.0).abs() < 0.001 {
                                FilterQuality::Nearest
                            } else {
                                FilterQuality::Bilinear
                            };
                            strip.draw_pixmap(
                                0,
                                0,
                                g.as_ref(),
                                &PixmapPaint { quality, ..Default::default() },
                                Transform::from_scale(sx, sy).post_translate(dx, dy),
                                None,
                            );
                            self.wall_strip = Some((region, glass_id, strip));
                        }
                    }
                    if let Some((_, _, strip)) = &self.wall_strip {
                        let mut comp = match prev {
                            Some((_, _, _, mut old_pm))
                                if old_pm.width() == strip.width() && old_pm.height() == strip.height() =>
                            {
                                old_pm.data_mut().copy_from_slice(strip.data());
                                old_pm
                            }
                            _ => strip.clone(),
                        };
                        if let Some(bd) = self.backdrop.as_mut().filter(|_| self.cfg.live_glass) {
                            if region != bd.region() {
                                bd.update(region);
                            }
                            bd.draw(region, &mut comp);
                        }
                        // Zero CPU acrylic blur: keep full 1:1 native sharpness for Apple Clear Liquid Glass optics.
                        self.behind = Some((region, self.backdrop_gen, glass_id, comp));
                    }
                }
            }

            // Update contrast-aware running dot brightness from the cached backdrop strip (O(1) array lookup)
            if let Some((reg, _, _, comp)) = &self.behind {
                let (bw, bh) = (comp.width() as i32, comp.height() as i32);
                let data = comp.data();
                for it in &mut self.items {
                    if it.size < 0.5 {
                        continue;
                    }
                    let (dcx, dcy) = match edge {
                        DockEdge::Bottom => (it.pos_x.value + it.size * 0.5, ply + plh - 5.0),
                        DockEdge::Left => (plx + 3.5, it.pos_x.value + it.size * 0.5),
                        DockEdge::Right => (plx + plw - 3.5, it.pos_x.value + it.size * 0.5),
                    };
                    let sx = ((win_x + dcx + sox) * dpi).round() as i32 - reg.left;
                    let sy = ((win_y + dcy + soy) * dpi).round() as i32 - reg.top;
                    if sx >= 0 && sx < bw && sy >= 0 && sy < bh {
                        let off = ((sy * bw + sx) * 4) as usize;
                        let lum = 0.0722 * data[off] as f32 + 0.7152 * data[off + 1] as f32 + 0.2126 * data[off + 2] as f32;
                        let thresh = if it.dot_dark { 132.0 } else { 154.0 };
                        it.dot_dark = lum > thresh;
                    }
                }

                // Sample average backdrop luma under Left & Right wing capsules for adaptive glyph contrast
                for (wi, wr) in [self.wing_layout.left, self.wing_layout.right].into_iter().enumerate() {
                    let Some(wr) = wr else { continue };
                    let x0 = (((win_x + wr.x + sox) * dpi).round() as i32 - reg.left).clamp(0, (bw - 1).max(0));
                    let y0 = (((win_y + wr.y + soy) * dpi).round() as i32 - reg.top).clamp(0, (bh - 1).max(0));
                    let x1 = (((win_x + wr.x + wr.w + sox) * dpi).round() as i32 - reg.left).clamp(x0 + 1, bw.max(1));
                    let y1 = (((win_y + wr.y + wr.h + soy) * dpi).round() as i32 - reg.top).clamp(y0 + 1, bh.max(1));
                    let step_x = ((x1 - x0) / 8).max(1);
                    let step_y = ((y1 - y0) / 4).max(1);
                    let (mut sum, mut cnt) = (0.0f32, 0u32);
                    let mut sy = y0;
                    while sy < y1 {
                        let mut sx = x0;
                        while sx < x1 {
                            let off = ((sy * bw + sx) * 4) as usize;
                            sum += 0.0722 * data[off] as f32 + 0.7152 * data[off + 1] as f32 + 0.2126 * data[off + 2] as f32;
                            cnt += 1;
                            sx += step_x;
                        }
                        sy += step_y;
                    }
                    if cnt > 0 {
                        let avg = sum / cnt as f32;
                        let thresh = if self.wing_dark_ink[wi] { 136.0 } else { 160.0 };
                        self.wing_dark_ink[wi] = avg > thresh;
                    }
                }
            }
        }

        // Pre-compute icon reflection RGB & stable content-addressed texture key (never raw Rc pointer)
        for it in &mut self.items {
            if let Some(ic) = &it.icon {
                let ptr = Rc::as_ptr(ic) as usize;
                if it.reflection.is_none_or(|(_, p)| p != ptr) {
                    let rgb = gfx::icon_reflection(ic);
                    it.reflection = Some(([rgb[0] as f32 / 255.0, rgb[1] as f32 / 255.0, rgb[2] as f32 / 255.0], ptr));
                }
                if it.icon_tex_key.is_none_or(|(p, _)| p != ptr) {
                    it.icon_tex_key = Some((ptr, dock_icon_key(&it.key, ic)));
                }
            } else {
                it.icon_tex_key = None;
            }
        }

        let tint = self.cfg.dock_tint_rgba(self.system_dark).map_or([0.0; 4], |(r, g, b, a)| {
            [r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0, a as f32 / 255.0]
        });

        let (cmx, _) = self.cursor();
        let Some(gpu) = self.gpu.as_mut() else { return };
        if gpu.ensure_size(pw, ph).is_err() {
            if !retried {
                crate::gfx::reset_d3d();
                self.gpu = DockGpu::new().ok();
                self.placed_rect = (0, 0, 0, 0);
                self.drawn_hash = 0;
                if let Some(g) = &self.gpu {
                    if !self.hidden {
                        g.show();
                    }
                }
                self.render_gpu_inner(true);
            }
            return;
        }
        let bd_xform = if let Some((reg, gen, gid, comp)) = &self.behind {
            gpu.sync_backdrop((*gen, *gid ^ ((reg.left as usize) << 16) ^ (reg.top as usize)), comp);
            let ox = (reg.left - wx_px) as f32;
            let oy = (reg.top - wy_px) as f32;
            [ox, oy, 1.0 / comp.width().max(1) as f32, 1.0 / comp.height().max(1) as f32]
        } else {
            gpu.clear_backdrop();
            [0.0, 0.0, 1.0, 1.0]
        };

        gpu.begin_frame();

        // 1. Separators (analytical dual-contrast SDF hairline: crisp over both light and dark wallpapers)
        let sep_rgba = [1.0, 1.0, 1.0, 0.44];
        for &sx in &self.seps {
            let pad = if vertical { (plh.min(plw) * 0.24) as f32 } else { (plh * 0.20).round() as f32 };
            if vertical {
                gpu.push_rrect(
                    ((plx + sox) as f32 + pad) * d,
                    ((sx + soy) as f32) * d,
                    (plw as f32 - 2.0 * pad) * d,
                    1.5 * d,
                    0.75 * d,
                    [0.0, 0.0, 0.0, 0.22],
                    0.0,
                    0.0,
                );
                gpu.push_rrect(
                    ((plx + sox) as f32 + pad) * d,
                    ((sx + soy - 0.5) as f32) * d,
                    (plw as f32 - 2.0 * pad) * d,
                    1.0 * d,
                    0.5 * d,
                    sep_rgba,
                    0.0,
                    0.0,
                );
            } else {
                gpu.push_rrect(
                    ((sx + sox) as f32) * d,
                    ((ply + soy) as f32 + pad) * d,
                    1.5 * d,
                    (plh as f32 - 2.0 * pad) * d,
                    0.75 * d,
                    [0.0, 0.0, 0.0, 0.22],
                    0.0,
                    0.0,
                );
                gpu.push_rrect(
                    ((sx + sox - 0.5) as f32) * d,
                    ((ply + soy) as f32 + pad) * d,
                    1.0 * d,
                    (plh as f32 - 2.0 * pad) * d,
                    0.5 * d,
                    sep_rgba,
                    0.0,
                    0.0,
                );
            }
        }

        // 2. Icons, contact reflection glows, running dots (dragged icon floats on top)
        let pressed_key = self.pressed.clone();
        let last = pressed_key.as_ref().and_then(|k| self.items.iter().position(|i| &i.key == k));
        let mut badges_to_draw = Vec::new();
        let outer = match edge {
            DockEdge::Bottom => ply + plh,
            DockEdge::Left => plx,
            DockEdge::Right => plx + plw,
        };

        for idx in (0..self.items.len()).filter(|&i| Some(i) != last).chain(last) {
            let it = &self.items[idx];
            if it.size < 0.5 {
                continue;
            }
            let is_pressed = pressed_key.as_deref() == Some(it.key.as_str());
            let (bounce, squash_x, squash_y) = if it.attention_bounce {
                let cur = it.bounce_t % ATTENTION_CYCLE;
                let h = if cur < ATTENTION_HOP {
                    b * 0.88 * (std::f64::consts::PI * cur / ATTENTION_HOP).sin()
                } else {
                    0.0
                };
                (h, 1.0, 1.0)
            } else if it.bounce_t > 0.0 {
                let (hr, sx, sy) = anim::launch_bounce(it.bounce_t, LAUNCH_PERIOD);
                (b * hr, sx, sy)
            } else {
                (0.0, 1.0, 1.0)
            };

            // Tactile spring press squash (shrinks ~6% on mouse-down, elastic rebound on release)
            let press_scale = 1.0 - 0.065 * it.press.value;
            let drag_lift = if is_pressed && self.dragging { 1.06 } else { 1.0 };
            let draw_w = it.size * squash_x * press_scale * drag_lift;
            let draw_h = it.size * squash_y * press_scale * drag_lift;
            let along = if is_pressed && self.dragging {
                self.drag_x - it.size * 0.5
            } else {
                it.pos_x.value
            };
            let cross = crate::config::icon_cross(edge, outer, icon_pad(edge), it.size, bounce);
            let (base_x, base_y) = match edge {
                DockEdge::Bottom => (along, cross),
                DockEdge::Left | DockEdge::Right => (cross, along),
            };
            let ix = base_x + (it.size - draw_w) * 0.5;
            let iy = base_y + (it.size - draw_h);

            let opacity = if is_pressed && self.dragging {
                if self.drag_out { 0.45 } else { 0.94 }
            } else {
                (it.presence.value * 1.3).min(1.0)
            } as f32;
            let dim = (it.press.value * 0.24).clamp(0.0, 0.3) as f32;
            let tilt = if is_pressed && self.dragging { self.drag_tilt.value as f32 } else { 0.0 };

            // Grounded ambient drop shadow (transparent dock) or colored optical glass reflection (glass plate)
            if !vertical && !(is_pressed && self.dragging) && it.size >= 8.0 {
                let lift_fade = (1.0 - (bounce / b * 1.4).clamp(0.0, 1.0)) as f32;
                let fx = ((ix + draw_w * 0.5 + sox) * dpi) as f32;
                if transparent {
                    let fy = ((iy + draw_h + soy + 1.2) * dpi) as f32;
                    let sh_a = opacity * (0.24 + 0.08 * (it.scale.value - 1.0).clamp(0.0, 1.0) as f32) * lift_fade;
                    gpu.push_contact_glow(fx, fy, (draw_w * 0.42 * dpi) as f32, (draw_h * 0.11 * dpi) as f32, [0.0, 0.0, 0.0], sh_a);
                } else if let Some((rgb, _)) = it.reflection {
                    let glow_a = opacity * (0.28 + 0.14 * (it.scale.value - 1.0).clamp(0.0, 1.0) as f32) * lift_fade;
                    let fy = ((ply + plh - icon_pad(edge) + soy + 1.5) * dpi) as f32;
                    gpu.push_contact_glow(fx, fy, (draw_w * 0.48 * dpi) as f32, (draw_h * 0.16 * dpi) as f32, rgb, glow_a);
                }
            }

            if let Some(ic) = &it.icon {
                let key = it.icon_tex_key.map_or_else(|| dock_icon_key(&it.key, ic), |(_, k)| k);
                if gpu.ensure_texture(key, ic, true) {
                    gpu.push_texture(
                        key,
                        ((ix + sox) * dpi) as f32,
                        ((iy + soy) * dpi) as f32,
                        (draw_w * dpi) as f32,
                        (draw_h * dpi) as f32,
                        opacity,
                        dim,
                        tilt,
                    );
                }
            }

            // Running indicator dots (analytical SDF circles)
            let da = (it.dot.value * it.presence.value) as f32;
            if da > 0.01 {
                let count = it.dots.value.max(1.0);
                let rad = (2.05 - 0.22 * (count - 1.0).min(1.0)) as f32;
                for k in 0..count.ceil() as usize {
                    let ak = da * (count - k as f64).clamp(0.0, 1.0) as f32;
                    let dx = (k as f64 - (count - 1.0) * 0.5) * DOT_STEP;
                    let (dcx, dcy) = match edge {
                        DockEdge::Bottom => (base_x + it.size * 0.5 + dx, ply + plh - 5.2),
                        DockEdge::Left => (plx + 4.0, base_y + it.size * 0.5 + dx),
                        DockEdge::Right => (plx + plw - 4.0, base_y + it.size * 0.5 + dx),
                    };
                    let rgba = if transparent {
                        [0.98, 0.98, 1.0, 0.96 * ak]
                    } else if it.dot_dark {
                        [0.12, 0.12, 0.14, 0.88 * ak]
                    } else {
                        [0.96, 0.96, 0.98, 0.90 * ak]
                    };
                    if transparent {
                        let hrad = rad + 1.05;
                        let hdiam = hrad * 2.0 * d;
                        gpu.push_rrect(
                            ((dcx + sox) * dpi) as f32 - hrad * d,
                            ((dcy + soy + 0.4) * dpi) as f32 - hrad * d,
                            hdiam,
                            hdiam,
                            hrad * d,
                            [0.0, 0.0, 0.0, 0.52 * ak],
                            0.0,
                            0.0,
                        );
                    }
                    let diam = rad * 2.0 * d;
                    gpu.push_rrect(
                        ((dcx + sox) * dpi) as f32 - rad * d,
                        ((dcy + soy) * dpi) as f32 - rad * d,
                        diam,
                        diam,
                        rad * d,
                        rgba,
                        0.0,
                        0.0,
                    );
                }
            }

            if it.badge > 0 {
                badges_to_draw.push((idx, ix, iy, draw_w, opacity));
            }
        }

        // 3. Unread badges (SDF pill + fixed-slot DirectWrite grayscale text)
        for (idx, ix, iy, draw_w, op) in badges_to_draw {
            let it = &mut self.items[idx];
            let Some((b_val, b_px, txt)) = &it.badge_text else { continue };
            let (b_val, b_px) = (*b_val, *b_px);
            let s = draw_w / b;
            let h = badge_h * s;
            let text_scale = s / self.cfg.magnify;
            let (tw, th) = (txt.w as f64 / dpi * text_scale, txt.h as f64 / dpi * text_scale);
            let bw = (tw + 2.0 * 0.26 * h).max(h);
            let bx = ix + draw_w * 0.94 - bw * 0.72;
            let by = iy + draw_w * 0.05 - h * 0.32;
            // Subtle drop shadow
            gpu.push_rrect(
                ((bx - 0.5 + sox) * dpi) as f32,
                ((by + 0.8 + soy) * dpi) as f32,
                ((bw + 1.0) * dpi) as f32,
                ((h + 1.0) * dpi) as f32,
                ((h * 0.5 + 0.5) * dpi) as f32,
                [0.0, 0.0, 0.0, 0.24 * op],
                0.0,
                0.0,
            );
            // macOS system red pill (#FF3B30)
            gpu.push_rrect(
                ((bx + sox) * dpi) as f32,
                ((by + soy) * dpi) as f32,
                (bw * dpi) as f32,
                (h * dpi) as f32,
                (h * 0.5 * dpi) as f32,
                [1.0, 0.23, 0.19, op],
                0.0,
                0.0,
            );
            let slot = dock_badge_slot(&it.key);
            let ok = if !gpu.has_texture(slot) || it.badge_uploaded != Some((b_val, b_px)) {
                let up = gpu.upsert_slot_rgba(slot, txt.w, txt.h, &txt.bgra);
                if up {
                    it.badge_uploaded = Some((b_val, b_px));
                }
                up
            } else {
                true
            };
            if ok {
                let tx = bx + (bw - tw) * 0.5;
                let ty = by + (h - th) * 0.5 - h * 0.02;
                gpu.push_dwrite_text(
                    slot,
                    ((tx + sox) * dpi).round() as f32,
                    ((ty + soy) * dpi).round() as f32,
                    (tw * dpi) as f32,
                    (th * dpi) as f32,
                    [1.0, 1.0, 1.0, op],
                );
            }
        }

        // 3b. Bottom Dock wing capsule foregrounds (Music controls + Desktop / Snip / Lock)
        // Uses fixed slots SLOT_WING_LEFT / SLOT_WING_RIGHT updated in-place via UpdateSubresource (zero orphan keys).
        let wing_op = (1.0 - self.hide.value * 0.6).clamp(0.0, 1.0) as f32;
        if wing_op > 0.01 {
            if let Some(lr) = self.wing_layout.left {
                if let Some(pm) = self.wing_cache.left_pixmap(
                    lr,
                    self.wing_layout.extra_w,
                    dpi,
                    self.wing_media.as_ref(),
                    self.wing_hover,
                    self.wing_pressed,
                    self.wing_dark_ink[0],
                ) {
                    let sig = Arc::as_ptr(&pm) as usize;
                    let ok = if !gpu.has_texture(SLOT_WING_LEFT) || self.wing_tex_sig[0] != sig {
                        let up = gpu.upsert_slot_rgba(SLOT_WING_LEFT, pm.width(), pm.height(), pm.data());
                        if up {
                            self.wing_tex_sig[0] = sig;
                        }
                        up
                    } else {
                        true
                    };
                    if ok {
                        gpu.push_texture(
                            SLOT_WING_LEFT,
                            ((lr.x + sox) * dpi).round() as f32,
                            ((lr.y + soy) * dpi).round() as f32,
                            pm.width() as f32,
                            pm.height() as f32,
                            wing_op,
                            0.0,
                            0.0,
                        );
                    }
                }
            }
            if let Some(rr) = self.wing_layout.right {
                if let Some(pm) = self.wing_cache.right_pixmap(
                    rr,
                    dpi,
                    self.wing_hover,
                    self.wing_pressed,
                    self.wing_dark_ink[1],
                ) {
                    let sig = Arc::as_ptr(&pm) as usize;
                    let ok = if !gpu.has_texture(SLOT_WING_RIGHT) || self.wing_tex_sig[1] != sig {
                        let up = gpu.upsert_slot_rgba(SLOT_WING_RIGHT, pm.width(), pm.height(), pm.data());
                        if up {
                            self.wing_tex_sig[1] = sig;
                        }
                        up
                    } else {
                        true
                    };
                    if ok {
                        gpu.push_texture(
                            SLOT_WING_RIGHT,
                            ((rr.x + sox) * dpi).round() as f32,
                            ((rr.y + soy) * dpi).round() as f32,
                            pm.width() as f32,
                            pm.height() as f32,
                            wing_op,
                            0.0,
                            0.0,
                        );
                    }
                }
            }
        }

        // 4. Morphing Hover Tooltip Pill (Dynamic-Island style spring glide + DirectWrite fixed slot)
        let la = self.label_alpha.value as f32;
        if la > 0.01 {
            if let Some((_, txt)) = &self.label {
                let mut lx = self.label_x.value;
                let mut ly = self.label_y.value;
                let lw = self.label_w.value;
                let lh = self.label_h;
                let lift = if self.cfg.reduce_motion { 0.0 } else { (1.0 - la as f64) * 4.5 };
                match edge {
                    DockEdge::Bottom => ly += lift,
                    DockEdge::Left => lx -= lift,
                    DockEdge::Right => lx += lift,
                }
                // Soft shadow under pill
                gpu.push_rrect(
                    ((lx - 1.0 + sox) * dpi) as f32,
                    ((ly + 1.5 + soy) * dpi) as f32,
                    ((lw + 2.0) * dpi) as f32,
                    ((lh + 2.0) * dpi) as f32,
                    (8.5 * dpi) as f32,
                    [0.0, 0.0, 0.0, 0.22 * la],
                    0.0,
                    0.0,
                );
                // Dark frosted pill with crisp 1px specular border
                gpu.push_rrect(
                    ((lx + sox) * dpi) as f32,
                    ((ly + soy) * dpi) as f32,
                    (lw * dpi) as f32,
                    (lh * dpi) as f32,
                    (7.5 * dpi) as f32,
                    [0.14, 0.14, 0.16, 0.86 * la],
                    0.9 * d,
                    0.26,
                );
                let ok = if !gpu.has_texture(SLOT_TOOLTIP) || self.label_uploaded_ver != self.label_ver {
                    let up = gpu.upsert_slot_rgba(SLOT_TOOLTIP, txt.w, txt.h, &txt.bgra);
                    if up {
                        self.label_uploaded_ver = self.label_ver;
                    }
                    up
                } else {
                    true
                };
                if ok {
                    let tw = txt.w as f32;
                    let th = txt.h as f32;
                    let tx = ((lx + (lw - tw as f64 / dpi) * 0.5 + sox) * dpi).round() as f32;
                    let ty = ((ly + (lh - th as f64 / dpi) * 0.5 + soy) * dpi).round() as f32;
                    gpu.push_dwrite_text(SLOT_TOOLTIP, tx, ty, tw, th, [1.0, 1.0, 1.0, la]);
                }
            }
        }

        let plate_alpha = if transparent { 0.0 } else { (1.0 - self.hide.value * 0.35).clamp(0.0, 1.0) as f32 };
        let mut plates = Vec::with_capacity(3);
        plates.push(PlateUniforms {
            win_size: [pw as f32, ph as f32],
            plate_pos: [((plx + sox) * dpi) as f32, ((ply + soy) * dpi) as f32],
            plate_size: [(plw * dpi) as f32, (plh * dpi) as f32],
            plate_radius: radius * d,
            dpi: d,
            tint_rgba: tint,
            lens_pos: if vertical {
                [((plx + plw * 0.5 + sox) * dpi) as f32, ((self.lens_x.value + soy) * dpi) as f32]
            } else {
                [((self.lens_x.value + sox) * dpi) as f32, ((ply + plh * 0.44 + soy) * dpi) as f32]
            },
            lens_power: if transparent { 0.0 } else { self.lens_power.value as f32 },
            plate_alpha,
            bd_xform,
            has_backdrop: 0.0,
            dark_mode: if self.system_dark { 1.0 } else { 0.0 },
            vertical: if vertical { 1.0 } else { 0.0 },
            pad0: 0.0,
        });
        for (wi, wr) in [self.wing_layout.left, self.wing_layout.right].into_iter().enumerate() {
            let Some(wr) = wr else { continue };
            let cap_hot = self.wing_capsule_hover == Some(wi) && !self.cfg.reduce_motion && !transparent;
            plates.push(PlateUniforms {
                win_size: [pw as f32, ph as f32],
                plate_pos: [((wr.x + sox) * dpi) as f32, ((wr.y + soy) * dpi) as f32],
                plate_size: [(wr.w * dpi) as f32, (wr.h * dpi) as f32],
                plate_radius: (wr.r * dpi) as f32,
                dpi: d,
                tint_rgba: tint,
                lens_pos: [((cmx + sox) * dpi) as f32, ((wr.y + wr.h * 0.44 + soy) * dpi) as f32],
                lens_power: if cap_hot { 0.85 } else { 0.0 },
                plate_alpha,
                bd_xform,
                has_backdrop: 0.0,
                dark_mode: if self.system_dark { 1.0 } else { 0.0 },
                vertical: 0.0,
                pad0: 0.0,
            });
        }

        if gpu.finish_and_present(&plates).is_err() && !retried {
            self.gpu = DockGpu::new().ok();
            self.placed_rect = (0, 0, 0, 0);
            self.drawn_hash = 0;
            if let Some(g) = &self.gpu {
                if !self.hidden {
                    g.show();
                }
            }
            self.render_gpu_inner(true);
        }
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
                        let ms = match (idle, deep, self.main_dock()) {
                            (_, true, true) => 4600,
                            (_, true, false) => 5300,
                            (true, _, true) => 3300,
                            (true, _, false) => 3850,
                            _ => 900,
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

// ------------------------------------------------------------------ background shell tiles worker

#[derive(Default)]
struct ShellTiles {
    gen: u64,
    downloads: Option<String>,
    downloads_icon: Option<Pixmap>,
    trash_icon: Option<Pixmap>,
}

type TileKey = (Option<String>, u32);

#[derive(Default)]
struct TileState {
    entries: Vec<(TileKey, Option<Instant>, ShellTiles)>,
    busy: Option<TileKey>,
    serial: u64,
    invalidated: bool,
}

impl TileState {
    fn begin(&mut self, key: &TileKey, age: Duration) -> bool {
        if self.busy.is_some() {
            return false;
        }
        if let Some(i) = self.entries.iter().position(|v| &v.0 == key) {
            let entry = self.entries.remove(i);
            let fresh = entry.1.is_some_and(|at| at.elapsed() < age);
            self.entries.push(entry);
            if fresh {
                return false;
            }
        } else {
            if self.entries.len() >= 8 {
                self.entries.remove(0);
            }
            self.entries.push((key.clone(), None, ShellTiles::default()));
        }
        self.busy = Some(key.clone());
        self.invalidated = false;
        true
    }

    fn publish(&mut self, key: &TileKey, update: impl FnOnce(&mut ShellTiles) -> bool, finished: bool) {
        if let Some((_, stamp, tiles)) = self.entries.iter_mut().find(|v| &v.0 == key) {
            if update(tiles) || tiles.gen == 0 {
                self.serial = self.serial.wrapping_add(1).max(1);
                tiles.gen = self.serial;
            }
            if finished && !self.invalidated {
                *stamp = Some(Instant::now());
            }
        }
        if finished {
            self.busy = None;
        }
    }

    fn stale(&mut self) {
        self.invalidated = true;
        for entry in &mut self.entries {
            entry.1 = None;
        }
    }
}

fn tiles() -> std::sync::MutexGuard<'static, TileState> {
    static CACHE: std::sync::LazyLock<Mutex<TileState>> = std::sync::LazyLock::new(Default::default);
    CACHE.lock().unwrap_or_else(|e| e.into_inner())
}

fn replace_tile(slot: &mut Option<Pixmap>, next: Option<Pixmap>) -> bool {
    if let (Some(a), Some(b)) = (&*slot, &next) {
        if a.width() == b.width() && a.data() == b.data() {
            return false;
        }
    } else if slot.is_none() && next.is_none() {
        return false;
    }
    *slot = next;
    true
}

fn shell_tiles(configured: Option<String>, px: u32, max_age: Duration, seen: u64, notify_hwnd: isize) -> Option<ShellTiles> {
    static WORKER: std::sync::OnceLock<std::sync::mpsc::Sender<((Option<String>, u32), isize)>> = std::sync::OnceLock::new();
    let key = (configured, px);
    if tiles().begin(&key, max_age) {
        let tx = WORKER.get_or_init(|| {
            let (tx, rx) = std::sync::mpsc::channel::<((Option<String>, u32), isize)>();
            let _ = std::thread::Builder::new().name("shell-tiles".into()).spawn(move || {
                use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
                let initialized = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok() };
                while let Ok((mut job, mut hwnd)) = rx.recv() {
                    while let Ok((newer, nh)) = rx.try_recv() {
                        job = newer;
                        hwnd = nh;
                    }
                    let px = job.1;
                    let trash = shell::icon(TRASH, px.max(256)).map(|p| tile::native(p, px));
                    tiles().publish(&job, |l| replace_tile(&mut l.trash_icon, trash), false);
                    let dir = job.0.clone().filter(|d| std::path::Path::new(d).is_dir()).or_else(downloads_dir);
                    let icon = dir.as_deref().and_then(|d| shell::icon(d, px.max(256))).map(|p| tile::native(p, px));
                    tiles().publish(
                        &job,
                        |l| {
                            let changed = replace_tile(&mut l.downloads_icon, icon) || l.downloads != dir;
                            l.downloads = dir;
                            changed
                        },
                        true,
                    );
                    if hwnd != 0 {
                        unsafe {
                            let _ = PostMessageW(HWND(hwnd as *mut _), crate::picker::WM_DOCK_REFRESH, WPARAM(0), LPARAM(0));
                        }
                    }
                }
                if initialized {
                    unsafe { CoUninitialize() };
                }
            });
            tx
        });
        if tx.send((key.clone(), notify_hwnd)).is_err() {
            tiles().busy = None;
        }
    }
    let t = tiles();
    let l = &t.entries.iter().find(|v| v.0 == key)?.2;
    if l.gen == 0 || l.gen == seen {
        return None;
    }
    Some(ShellTiles {
        gen: l.gen,
        downloads: l.downloads.clone(),
        downloads_icon: l.downloads_icon.clone(),
        trash_icon: l.trash_icon.clone(),
    })
}

pub(crate) fn shell_tiles_stale() {
    tiles().stale();
}

fn downloads_dir() -> Option<String> {
    use windows::Win32::UI::Shell::{FOLDERID_Downloads, SHGetKnownFolderPath, KNOWN_FOLDER_FLAG};
    unsafe {
        if let Ok(p) = SHGetKnownFolderPath(&FOLDERID_Downloads, KNOWN_FOLDER_FLAG(0), None) {
            let s = p.to_string().ok();
            windows::Win32::System::Com::CoTaskMemFree(Some(p.0 as *const std::ffi::c_void));
            if let Some(s) = s.filter(|s| std::path::Path::new(s).is_dir()) {
                return Some(s);
            }
        }
    }
    std::env::var("USERPROFILE")
        .ok()
        .map(|h| format!("{h}\\Downloads"))
        .filter(|s| std::path::Path::new(s).is_dir())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bottom_geometry_at_reference_size() {
        let e = DockEdge::Bottom;
        let b = 38.0;
        assert_eq!(b + (b * slot_gap(e)).floor(), 47.0);
        assert_eq!(thickness(e, b), 61.0);
        assert_eq!(crate::config::icon_cross(e, 61.0, icon_pad(e), b, 0.0), 10.0);
        assert_eq!(plate_radius(e), 20.0);
    }

    #[test]
    fn tab_command_requires_known_executable() {
        assert!(tab_app(r"C:\Program Files\browser\CHROME.EXE"));
        assert!(tab_app("Code.exe"));
        assert!(!tab_app("fakechrome.exe"));
        assert!(!tab_app("explorer.exe"));
    }

    #[test]
    fn wave_preserves_total_expansion_and_peak() {
        for j in 0..100 {
            let p = j as f64 / 100.0;
            let expanded: f64 = (-3..=4).map(|i| anim::wave(i as f64 - p, 3.0)).sum();
            assert!((expanded - 2.25).abs() < 1e-9);
        }
        assert_eq!(anim::wave(0.0, 3.0), 1.0);
        assert!(anim::wave(2.0, 3.0) < 0.07);
    }

    #[test]
    fn slow_sweep_keeps_plate_stationary() {
        for b in [24.0_f64, 38.0, 48.0, 64.0] {
            let pitch = b + (b * 0.24).floor();
            for j in 0..=256 {
                let p = pitch * j as f64 / 256.0;
                let correction: f64 = (-4..=5)
                    .map(|i| {
                        let d = i as f64 * pitch - p;
                        focus_offset(d, b, pitch, 1.0 + 0.55 * anim::wave(d, 3.0 * pitch), 1.0)
                    })
                    .sum();
                assert!(correction.abs() < 0.03, "shift={correction} at {p}");
            }
        }
    }

    #[test]
    fn icon_churn_keeps_hot_entries_and_bounds_memory() {
        let mut cache = IconCache::default();
        let key = |i: usize| (i.to_string(), None, None, 128, true);
        let image = Rc::new(Pixmap::new(128, 128).unwrap());
        cache.put(key(0), image.clone());
        for i in 1..2000 {
            assert!(cache.fetch(&key(0)).is_some());
            cache.put(key(i), image.clone());
            assert!(cache.bytes <= IconCache::LIMIT);
        }
        assert!(cache.fetch(&key(1)).is_none());
        assert_eq!(cache.bytes, cache.entries.len() * image.data().len());
    }

    #[test]
    fn mixed_dpi_refreshes_once_per_size_and_retains_invalidation() {
        let mut cache = TileState::default();
        let age = Duration::from_secs(28);
        for px in [64, 96] {
            let key = (None, px);
            assert!(cache.begin(&key, age));
            assert!(!cache.begin(&(None, 128), age));
            cache.publish(&key, |_| true, true);
        }
        assert_eq!(cache.serial, 2);
        cache.stale();
        assert!(cache.begin(&(None, 64), age));
    }
}
