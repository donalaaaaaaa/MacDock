#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod config;
mod hotkeys;
mod ime;
mod notify_cal;
mod shell;
mod sysctl;
mod takeover;
mod taskbar;
mod tray;

pub(crate) use macdock_glass::{display, draw, gpu, text, wallpaper};

use std::cell::RefCell;
use std::collections::HashMap;
use std::os::windows::io::{FromRawHandle, OwnedHandle};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tiny_skia::Pixmap;
use windows::core::w;
use windows::Devices::Radios::RadioKind;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SYSTEMTIME, WPARAM};
use windows::Win32::Graphics::Gdi::{CreateRoundRectRgn, DeleteObject, SetWindowRgn};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Threading::{CreateMutexW, GetCurrentProcessId};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, RegisterHotKey, ReleaseCapture, SetCapture, TrackMouseEvent, UnregisterHotKey,
    HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_SHIFT, TME_LEAVE, TRACKMOUSEEVENT, VK_LBUTTON, VK_RBUTTON,
};
use windows::Win32::UI::Shell::{DragAcceptFiles, DragFinish, DragQueryFileW, DragQueryPoint, HDROP};
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu,
    DestroyWindow, DispatchMessageW, FindWindowW, GetCursorPos, GetMessageW, IsWindow, LoadCursorW, PostMessageW,
    PostQuitMessage, RegisterClassW, RegisterWindowMessageW, SetLayeredWindowAttributes, SetTimer, SetWindowPos,
    ShowWindow, TrackPopupMenu, TranslateMessage, ASFW_ANY, HMENU, HWND_TOPMOST, IDC_ARROW, LWA_ALPHA, MA_NOACTIVATE,
    MF_CHECKED, MF_GRAYED, MF_SEPARATOR, MF_STRING, MF_UNCHECKED, MSG, SWP_NOACTIVATE, SW_HIDE, SW_SHOWNOACTIVATE,
    TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_NONOTIFY, TPM_RETURNCMD, WM_APP, WM_CANCELMODE, WM_CAPTURECHANGED,
    WM_CLOSE, WM_DESTROY, WM_DISPLAYCHANGE,
    WM_DPICHANGED, WM_DROPFILES, WM_ENDSESSION, WM_HOTKEY, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_QUERYENDSESSION, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_TIMER,
    WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};

// ============================================================================
// Variant A (Selected Base): Balanced Clear Liquid Glass Geometry (DIPs)
// ============================================================================
const PLATE_H_DIP: f32 = 52.0;
const PLATE_RADIUS_DIP: f32 = 20.0;
const BOTTOM_GAP_DIP: f32 = 12.0;
const RIGHT_GAP_DIP: f32 = 16.0;
const RESERVE_DIP: f32 = 68.0;
const ICON_SIZE_DIP: f32 = 36.0;
const MIN_ICON_SIZE_DIP: f32 = 24.0;
const ICON_SLOT_DIP: f32 = 42.0;
const DOCK_PAD_X_DIP: f32 = 10.0;
const DOCK_GAP_DIP: f32 = 4.0;
const DOCK_TRAY_SAFE_GAP_DIP: f32 = 16.0;
const HOVER_MAX_SCALE: f32 = 1.14;
const HOVER_MAX_LIFT_DIP: f32 = 3.0;
const FLYOUT_GAP_DIP: f32 = 8.0;
const DRAG_THRESHOLD_DIP: f32 = 8.0;
const TOOLTIP_DELAY_MS: u64 = 180;
const WINLIST_DELAY_MS: u64 = 260;

const SHADOW_PAD_DIP: f32 = 34.0;
const TOOLTIP_SHADOW_PAD_DIP: f32 = 18.0;
const TOOLTIP_SHADOW_SCALE: f32 = 0.42;
const TOOLTIP_SHADOW_ALPHA: f32 = 0.52;

const BACKDROP_BAND_DIP: f32 = 160.0;
const MAX_ICON_CACHE: usize = 96;
const WM_SETTINGCHANGE: u32 = 0x001A;
const WM_POWERBROADCAST: u32 = 0x0218;
const WM_DEVICECHANGE: u32 = 0x0219;

const TIMER_ANIM: usize = 1;
const TIMER_POLL: usize = 2;
const TIMER_TRAY_STOP: usize = 3;
const TIMER_PREWARM: usize = 4;
const HOTKEY_EXIT_ID: i32 = 1;
const CB_APPBAR: u32 = WM_APP + 10;
const WM_QUICK_DATA: u32 = WM_APP + 45;
const WM_DRAIN_INPUT: u32 = WM_APP + 99;
const WM_MOUSELEAVE: u32 = 0x02A3;

// Window roles
const ROLE_CTRL: usize = 0;
const ROLE_DOCK: usize = 1;
const ROLE_TRAY: usize = 2;
const ROLE_OVERFLOW: usize = 3;
const ROLE_QUICK: usize = 4;
const ROLE_START_MENU: usize = 5;
const ROLE_WINLIST: usize = 6;
const ROLE_NOTIFY_CAL: usize = 7;

// Special Dock slot sentinels (leftmost Start button & rightmost Recycle Bin icon, no divider line)
const DOCK_IDX_START: isize = -1;
const DOCK_IDX_TRASH: isize = -2;
const DOCK_IDX_MORE: isize = -3;

// Context menu IDs
const CMD_LAUNCH_NEW: u32 = 101;
const CMD_TOGGLE_PIN: u32 = 102;
const CMD_CLOSE_WIN: u32 = 103;
const CMD_TRASH_OPEN: u32 = 110;
const CMD_TRASH_EMPTY: u32 = 111;
const CMD_TRASH_NATIVE: u32 = 112;
const CMD_SETTINGS: u32 = 201;
const CMD_REFRESH: u32 = 202;
const CMD_RESYNC_TASKBAR: u32 = 203;
const CMD_NATIVE_WIN_N: u32 = 204;
const CMD_TOGGLE_AUTOSTART: u32 = 205;
const CMD_EXIT_RESTORE: u32 = 299;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum OpenFlyout {
    None,
    TrayOverflow,
    QuickControl,
    StartMenu,
    NotifyCalendar,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum TrayZone {
    Chevron,
    Ime,
    Quick,
    Clock,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum QuickDrag {
    None,
    Brightness,
    Volume,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum QuickPage {
    Main,
    Wifi,
    Bluetooth,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum PowerConfirm {
    None,
    Restart,
    Shutdown,
}

#[derive(Clone, Debug)]
struct WindowEntry {
    hwnd: HWND,
    title: String,
    active: bool,
}

struct DockItem {
    key: String,
    target: String,
    name: String,
    pinned: bool,
    windows: Vec<WindowEntry>,
    icon_crisp_hash: u64,
    icon_crisp: Option<Arc<Pixmap>>,
    icon_hi_hash: u64,
    icon_hi: Option<Arc<Pixmap>>,
    hover_t: f32,
}

fn dock_items_visually_equal(a: &[DockItem], b: &[DockItem]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b.iter()).all(|(x, y)| {
        x.key == y.key
            && x.target == y.target
            && x.name == y.name
            && x.pinned == y.pinned
            && x.icon_crisp_hash == y.icon_crisp_hash
            && x.icon_hi_hash == y.icon_hi_hash
            && x.windows.len() == y.windows.len()
            && x.windows
                .iter()
                .zip(y.windows.iter())
                .all(|(wx, wy)| wx.hwnd == wy.hwnd && wx.active == wy.active && wx.title == wy.title)
    })
}

/// Subtract `delta` from `now` without panicking on early-boot systems whose monotonic clock
/// uptime is smaller than `delta`.
fn past_instant_safe(now: Instant, delta: Duration, fallback: Instant) -> Instant {
    now.checked_sub(delta).unwrap_or(fallback)
}

impl DockItem {
    fn is_running(&self) -> bool {
        !self.windows.is_empty()
    }

    fn is_active(&self) -> bool {
        self.windows.iter().any(|w| w.active)
    }

    fn primary_hwnd(&self) -> Option<HWND> {
        self.windows
            .iter()
            .find(|w| w.active)
            .or_else(|| self.windows.first())
            .map(|w| w.hwnd)
    }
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

struct HitWindow {
    hwnd: HWND,
    rect: RECT,
    radius: i32,
    visible: bool,
}

impl HitWindow {
    fn new(class_name: windows::core::PCWSTR, role: usize) -> windows::core::Result<Self> {
        unsafe {
            let hinst = GetModuleHandleW(None)?;
            let cursor = LoadCursorW(None, IDC_ARROW).unwrap_or_default();
            let wc = WNDCLASSW {
                lpfnWndProc: Some(hit_wndproc),
                hInstance: hinst.into(),
                hCursor: cursor,
                lpszClassName: class_name,
                ..Default::default()
            };
            let _ = RegisterClassW(&wc);
            let hwnd = CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE,
                class_name,
                w!("WinBarA Hit"),
                WS_POPUP,
                0,
                0,
                1,
                1,
                HWND::default(),
                HMENU::default(),
                hinst,
                None,
            )?;
            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 1, LWA_ALPHA);
            ROLES.with(|r| {
                r.borrow_mut().insert(hwnd.0 as isize, role);
            });
            Ok(Self {
                hwnd,
                rect: RECT::default(),
                radius: 0,
                visible: false,
            })
        }
    }

    fn place(&mut self, x: i32, y: i32, w: i32, h: i32, radius: i32, show: bool) {
        let w = w.max(1);
        let h = h.max(1);
        let next = RECT {
            left: x,
            top: y,
            right: x + w,
            bottom: y + h,
        };
        unsafe {
            let size_changed = (self.rect.right - self.rect.left) != w
                || (self.rect.bottom - self.rect.top) != h
                || self.radius != radius;
            if self.rect != next {
                let _ = SetWindowPos(self.hwnd, HWND_TOPMOST, x, y, w, h, SWP_NOACTIVATE);
                self.rect = next;
            }
            if size_changed && radius > 0 {
                let rgn = CreateRoundRectRgn(0, 0, w + 1, h + 1, radius * 2, radius * 2);
                if !rgn.is_invalid() {
                    if SetWindowRgn(self.hwnd, rgn, false) == 0 {
                        let _ = DeleteObject(rgn);
                    } else {
                        self.radius = radius;
                    }
                }
            }
            if show != self.visible {
                let _ = ShowWindow(self.hwnd, if show { SW_SHOWNOACTIVATE } else { SW_HIDE });
                self.visible = show;
            }
        }
    }

    fn hide(&mut self) {
        if self.visible {
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
            self.visible = false;
        }
    }
}

impl Drop for HitWindow {
    fn drop(&mut self) {
        if !self.hwnd.0.is_null() {
            unsafe {
                let _ = DestroyWindow(self.hwnd);
            }
            self.hwnd = HWND::default();
        }
    }
}

/// Pure geometry result for Variant A's Dock (with automatic dynamic shrink) and Right-Corner Status Capsule.
#[derive(Clone, Copy, Debug)]
struct BarGeometry {
    dock_rect: RECT,
    tray_rect: RECT,
    plate_radius_px: f32,
    reserve_px: i32,
    icon_dip: f32,
    slot_dip: f32,
    gap_dip: f32,
    pad_x_dip: f32,
    visible_apps: usize,
}

/// Compute screen-space window geometry for the dedicated hover tooltip GlassSurface.
/// Clamps to monitor edges (never to the narrow Dock width) and reserves symmetric
/// `TOOLTIP_SHADOW_PAD_DIP` padding on all 4 sides so its ambient shadow never clips.
fn compute_tooltip_window_rect(
    mon: RECT,
    dock_top: i32,
    tip_cx_screen: f32,
    pill_w: f32,
    pill_h: f32,
    dpi: f32,
) -> (i32, i32, u32, u32, f32) {
    let tip_pad = (TOOLTIP_SHADOW_PAD_DIP * dpi).round();
    let edge = (8.0 * dpi).round();
    let min_x = mon.left as f32 + edge;
    let max_x = (mon.right as f32 - edge - pill_w).max(min_x);
    let pill_x = (tip_cx_screen - pill_w * 0.5).round().clamp(min_x, max_x);
    let pill_y = (dock_top as f32 - pill_h - 10.0 * dpi)
        .round()
        .max(mon.top as f32 + (4.0 * dpi).round());
    let win_x = (pill_x - tip_pad).round() as i32;
    let win_y = (pill_y - tip_pad).round() as i32;
    let win_w = (pill_w + tip_pad * 2.0).round().max(1.0) as u32;
    let win_h = (pill_h + tip_pad * 2.0).round().max(1.0) as u32;
    (win_x, win_y, win_w, win_h, tip_pad)
}

fn compute_bar_geometry(mon: RECT, dpi: f32, dock_item_count: usize, tray_width_dip: f32) -> BarGeometry {
    let plate_h = (PLATE_H_DIP * dpi).round() as i32;
    let bottom_gap = (BOTTOM_GAP_DIP * dpi).round() as i32;
    let right_gap = (RIGHT_GAP_DIP * dpi).round() as i32;
    let reserve_px = (RESERVE_DIP * dpi).round() as i32;
    let y = mon.bottom - bottom_gap - plate_h;

    // Right-corner status capsule: STRICTLY anchored to bottom-right original position!
    let tray_w = (tray_width_dip * dpi).round() as i32;
    let tray_right = mon.right - right_gap;
    let tray_left = tray_right - tray_w;
    let tray_rect = RECT {
        left: tray_left,
        top: y,
        right: tray_right,
        bottom: y + plate_h,
    };

    // Work in physical pixels for both bounds so the two windows cannot overlap
    // due to a fractional DPI rounding difference.
    let mon_w = mon.right - mon.left;
    let max_dock_right = tray_left - (DOCK_TRAY_SAFE_GAP_DIP * dpi).round() as i32;
    let max_width_px = (max_dock_right - mon.left - right_gap).max(1);
    let max_width = max_width_px as f32 / dpi;
    let centered_width = (2 * (max_dock_right - mon.left) - mon_w) as f32 / dpi;
    let min_shrink = MIN_ICON_SIZE_DIP / ICON_SIZE_DIP;
    let smallest = (20.0 / (ICON_SIZE_DIP * dpi)).clamp(0.45, min_shrink);
    let slots_width = max_width - 2.0 * DOCK_PAD_X_DIP * 0.75;
    let max_slots = ((slots_width / smallest + DOCK_GAP_DIP) / (ICON_SLOT_DIP + DOCK_GAP_DIP))
        .floor().max(4.0) as usize;
    let total_slots = (dock_item_count + 2).min(max_slots);
    // Start and Trash stay put. On overflow, one more slot pages through the apps.
    let visible_apps = if dock_item_count + 2 > max_slots { max_slots - 3 } else { dock_item_count };
    let natural_slots_w =
        total_slots as f32 * ICON_SLOT_DIP + (total_slots.saturating_sub(1)) as f32 * DOCK_GAP_DIP;
    let natural_w_dip = DOCK_PAD_X_DIP * 2.0 + natural_slots_w;

    let preferred = (centered_width.max(180.0) / natural_w_dip).clamp(min_shrink, 1.0);
    let pad_x_dip = (DOCK_PAD_X_DIP * preferred.max(0.75)).min(max_width * 0.25);
    let shrink = preferred.min((max_width - pad_x_dip * 2.0) / natural_slots_w);

    let icon_dip = ICON_SIZE_DIP * shrink;
    let slot_dip = ICON_SLOT_DIP * shrink;
    let gap_dip = DOCK_GAP_DIP * shrink;
    let dock_w_dip =
        pad_x_dip * 2.0 + total_slots as f32 * slot_dip + (total_slots.saturating_sub(1)) as f32 * gap_dip;
    let dock_w = ((dock_w_dip * dpi).round() as i32).min(max_width_px);

    let mut dock_left = mon.left + (mon_w - dock_w) / 2;
    if dock_left + dock_w > max_dock_right {
        dock_left = (max_dock_right - dock_w).max(mon.left + right_gap);
    }
    let dock_rect = RECT {
        left: dock_left,
        top: y,
        right: dock_left + dock_w,
        bottom: y + plate_h,
    };

    BarGeometry {
        dock_rect,
        tray_rect,
        plate_radius_px: PLATE_RADIUS_DIP * dpi,
        reserve_px,
        icon_dip,
        slot_dip,
        gap_dip,
        pad_x_dip,
        visible_apps,
    }
}

/// Pure helper for reordering a slice when dragging `from` to `to`.
fn reorder_vec<T>(v: &mut Vec<T>, from: usize, to: usize) {
    if from < v.len() && to < v.len() && from != to {
        let item = v.remove(from);
        v.insert(to, item);
    }
}

/// Pure helper: pick which window to activate when clicking a multi-window app icon.
fn pick_cycle_window(windows: &[WindowEntry]) -> Option<HWND> {
    if let Some(active_idx) = windows.iter().position(|w| w.active) {
        let next = (active_idx + 1) % windows.len();
        windows.get(next).map(|w| w.hwnd)
    } else {
        windows.first().map(|w| w.hwnd)
    }
}

const START_MENU_ROWS: &[(&str, &str, u8)] = &[
    ("\u{E756}", "终端", 0),
    ("\u{EA18}", "终端 (管理员)", 1),
    ("\u{E9D9}", "任务管理器", 2),
    ("\u{E713}", "系统设置", 3),
    ("\u{E8B7}", "资源管理器", 4),
    ("\u{E7F4}", "设备管理器", 5),
    ("\u{EDA2}", "磁盘管理", 6),
    ("\u{E768}", "运行 (Win+R)", 7),
];

struct App {
    own_pid: u32,
    display: display::Display,
    cfg: config::Config,
    tracker: shell::ShellTracker,
    icon_cache: HashMap<(String, u32), Option<Arc<Pixmap>>>,
    pinned_meta: HashMap<String, (shell::AppIdentity, String)>,
    items: Vec<DockItem>,
    first_dock_app: usize,
    start_logo: Option<Pixmap>,
    start_logo_hi: Option<Pixmap>,
    start_logo_px: u32,
    trash_empty: Option<Pixmap>,
    trash_empty_hi: Option<Pixmap>,
    trash_full: Option<Pixmap>,
    trash_full_hi: Option<Pixmap>,
    trash_icon_px: u32,
    trash_items: u64,
    trash_bytes: u64,
    last_trash_poll: Instant,

    backdrop: Option<gpu::SharedBackdrop>,
    flyout_backdrop: Option<gpu::SharedBackdrop>,
    flyout_dark: bool,
    wallpaper_sig: u64,
    text_cache: text::DirectWriteCache,
    glyph_cache: HashMap<u64, Pixmap>,
    running_name_cache: HashMap<String, String>,

    ctrl_hwnd: HWND,
    dock_hit: HitWindow,
    dock_gpu: gpu::GlassSurface,
    tooltip_gpu: gpu::GlassSurface,
    tooltip_cache_key: Option<(i32, i32, u32, u32, String, bool, u64)>,
    tray_hit: HitWindow,
    tray_gpu: gpu::GlassSurface,
    overflow_hit: HitWindow,
    overflow_gpu: gpu::GlassSurface,
    quick_hit: HitWindow,
    quick_gpu: gpu::GlassSurface,
    startmenu_hit: HitWindow,
    startmenu_gpu: gpu::GlassSurface,
    winlist_hit: HitWindow,
    winlist_gpu: gpu::GlassSurface,
    notify_hit: HitWindow,
    notify_gpu: gpu::GlassSurface,

    // Dock interactive & drag state
    geom: BarGeometry,
    dock_hover_idx: Option<isize>,
    dock_hover_since: Instant,
    dock_tooltip_suppressed: bool,
    dock_pressed_idx: Option<isize>,
    dock_press_x: f32,
    dock_dragging: bool,
    drag_from_idx: usize,
    drag_target_idx: usize,
    drag_cursor_x: f32,
    dock_start_hover_t: f32,
    dock_trash_hover_t: f32,
    dock_cursor: Option<(f32, f32)>,
    dock_lens_power: f32,
    dock_tracking: bool,

    // Multi-window hover list state
    winlist_item_idx: Option<usize>,
    winlist_hover_row: Option<usize>,
    winlist_hover_close: Option<usize>,
    winlist_cursor: Option<(f32, f32)>,
    winlist_tracking: bool,
    winlist_row_rects: Vec<(RectF, RectF, HWND)>, // (row_rect, close_rect, hwnd)

    // Right-corner Status Capsule state
    tray_hover_zone: Option<TrayZone>,
    tray_cursor: Option<(f32, f32)>,
    tray_lens_power: f32,
    tray_tracking: bool,
    tray_zones: [(TrayZone, RectF); 4],

    // Flyout state
    open_flyout: OpenFlyout,
    overflow_hover: Option<usize>,
    overflow_pressed: Option<usize>,
    overflow_cursor: Option<(f32, f32)>,
    overflow_tracking: bool,
    overflow_cells: Vec<(usize, RectF)>,

    quick_page: QuickPage,
    quick_cursor: Option<(f32, f32)>,
    quick_hover_id: Option<u16>,
    quick_tracking: bool,
    quick_drag: QuickDrag,
    quick_tile_rects: [RectF; 4],
    quick_split_rects: [RectF; 2],
    quick_bright_rect: RectF,
    quick_vol_rect: RectF,
    quick_mute_rect: RectF,
    quick_sub_spots: Vec<(u16, RectF)>,
    quick_list_scroll: usize,
    quick_wifi_slot: Arc<Mutex<(bool, Vec<sysctl::WifiNetwork>)>>,
    quick_bt_slot: Arc<Mutex<(bool, Vec<sysctl::BtDevice>)>>,
    last_wifi_scan_at: Option<Instant>,
    last_bt_scan_at: Option<Instant>,
    quick_status_msg: Option<(String, Instant)>,
    bright_user_until: Instant,
    vol_user_until: Instant,

    // Glass Start Right-Click Menu state
    startmenu_cursor: Option<(f32, f32)>,
    startmenu_hover: Option<u8>,
    startmenu_tracking: bool,
    startmenu_row_rects: Vec<(u8, RectF)>,
    power_confirm: PowerConfirm,
    power_confirm_at: Instant,

    // Liquid Glass Notification + Lunar Calendar + Focus Session flyout state
    notices: Vec<notify_cal::NoticeItem>,
    notice_scroll: usize,
    dnd_enabled: bool,
    cal_expanded: bool,
    cal_view_year: i32,
    cal_view_month: u32,
    focus_timer: notify_cal::FocusTimer,
    notify_cursor: Option<(f32, f32)>,
    notify_hover_id: Option<u16>, // 1=dnd, 2=clear_all, 3=cal_toggle, 4=prev_m, 5=today, 6=next_m, 7=f_minus, 8=f_plus, 9=f_start/pause, 10=f_stop, 100+i=card, 200+i=dismiss
    notify_tracking: bool,
    notify_card_top: RectF,
    notify_card_bot: RectF,
    notify_hit_spots: Vec<(u16, RectF)>,

    ime_state: ime::ImeState,
    last_ext_fg: isize,
    sys_slot: Arc<Mutex<sysctl::SysState>>,
    sys_state: sysctl::SysState,
    clock_time: String,
    clock_date: String,

    fullscreen_hidden: bool,
    taskbar_created_msg: u32,
    anim_running: bool,
    last_frame_at: Instant,
    last_sys_refresh: Instant,
    last_fast_sys_poll: Instant,
    last_wallpaper_poll: Instant,
    last_activity_at: Instant,
    last_ws_trim_at: Option<Instant>,
    started_at: Instant,
    boot_guard: Option<macdock_ipc::safety::BootGuard>,
    sys_force_poll: bool,
    last_bright_apply: Instant,
    prev_mouse_down: bool,
    dock_dirty: bool,
    tray_dirty: bool,
    fly_dirty: bool,
    winlist_dirty: bool,
    shutdown_done: bool,
}

static TASKBAR_CREATED_MSG: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static SHUTTING_DOWN: AtomicBool = AtomicBool::new(false);

// Lock-free in-flight guards to prevent rapid-click thread storms and out-of-order toggle races.
static TRASH_EMPTY_IN_FLIGHT: AtomicBool = AtomicBool::new(false);
static WIFI_SCAN_IN_FLIGHT: AtomicBool = AtomicBool::new(false);
static BT_SCAN_IN_FLIGHT: AtomicBool = AtomicBool::new(false);
static WIFI_TOGGLE_IN_FLIGHT: AtomicBool = AtomicBool::new(false);
static BT_TOGGLE_IN_FLIGHT: AtomicBool = AtomicBool::new(false);
static WIFI_CONNECT_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

struct InFlightGuard(&'static AtomicBool);

impl InFlightGuard {
    fn try_acquire(flag: &'static AtomicBool) -> Option<Self> {
        flag.compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| Self(flag))
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

fn spawn_empty_recycle_bin() {
    let Some(guard) = InFlightGuard::try_acquire(&TRASH_EMPTY_IN_FLIGHT) else {
        return;
    };
    // Run Windows' native confirmation dialog off the UI thread so Dock stays responsive.
    let _ = std::thread::Builder::new()
        .name("winbar-trash-empty".into())
        .spawn(move || {
            let _guard = guard;
            let _com = sysctl::ComGuard::init_sta();
            let _ = shell::empty_recycle_bin_with_confirm(HWND::default());
        });
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
    static ROLES: RefCell<HashMap<isize, usize>> = RefCell::new(HashMap::new());
    static PENDING_INPUT: RefCell<Vec<(usize, u32, WPARAM, LPARAM)>> = const { RefCell::new(Vec::new()) };
}

impl App {
    fn new(smoke_only: bool) -> windows::core::Result<Self> {
        let own_pid = unsafe { GetCurrentProcessId() };
        let disp = display::Display::primary();
        let dpi = disp.scale;
        let mut cfg = config::Config::load(shell::discover_pinned_apps);
        if shell::heal_broken_pinned_targets(&mut cfg.pinned) {
            cfg.save();
        }

        let band_h = ((BACKDROP_BAND_DIP * dpi).round() as u32).min(disp.height_px() as u32);
        let strip = wallpaper::capture_bottom_band(disp.rect, band_h);
        let backdrop = gpu::SharedBackdrop::upload(&strip).ok();
        let wallpaper_sig = wallpaper::wallpaper_fingerprint();

        let ctrl_hwnd = create_ctrl_window()?;
        let dock_hit = HitWindow::new(w!("WinBarADockHit"), ROLE_DOCK)?;
        unsafe {
            DragAcceptFiles(dock_hit.hwnd, true);
        }
        let dock_gpu = gpu::GlassSurface::new()?;
        let tooltip_gpu = gpu::GlassSurface::new_ephemeral()?;
        let tray_hit = HitWindow::new(w!("WinBarATrayHit"), ROLE_TRAY)?;
        let tray_gpu = gpu::GlassSurface::new()?;
        let overflow_hit = HitWindow::new(w!("WinBarAOverflowHit"), ROLE_OVERFLOW)?;
        let overflow_gpu = gpu::GlassSurface::new_ephemeral()?;
        let quick_hit = HitWindow::new(w!("WinBarAQuickHit"), ROLE_QUICK)?;
        let quick_gpu = gpu::GlassSurface::new_ephemeral()?;
        let startmenu_hit = HitWindow::new(w!("WinBarAStartMenuHit"), ROLE_START_MENU)?;
        let startmenu_gpu = gpu::GlassSurface::new_ephemeral()?;
        let winlist_hit = HitWindow::new(w!("WinBarAWinListHit"), ROLE_WINLIST)?;
        let winlist_gpu = gpu::GlassSurface::new_ephemeral()?;
        let notify_hit = HitWindow::new(w!("WinBarANotifyHit"), ROLE_NOTIFY_CAL)?;
        let notify_gpu = gpu::GlassSurface::new_ephemeral()?;
        let local_st: SYSTEMTIME = unsafe { GetLocalTime() };

        ROLES.with(|r| {
            r.borrow_mut().insert(ctrl_hwnd.0 as isize, ROLE_CTRL);
        });

        let sys_init = sysctl::read_fast_snapshot(&sysctl::SysState::default());
        let sys_slot = Arc::new(Mutex::new(sys_init.clone()));

        let (clock_time, clock_date) = format_local_clock();
        let ime_state = ime::read_state(own_pid, 0, None);
        let start_logo_px = (ICON_SIZE_DIP * dpi * 0.78).round() as u32;
        let start_logo = draw::start_logo(start_logo_px);
        let start_logo_hi = draw::start_logo((start_logo_px * 2).max(48));
        let trash_icon_px = (ICON_SIZE_DIP * dpi).round().clamp(24.0, 96.0) as u32;
        let trash_empty = draw::trash_icon(trash_icon_px, false);
        let trash_empty_hi = draw::trash_icon((trash_icon_px * 2).max(64), false);
        let trash_full = draw::trash_icon(trash_icon_px, true);
        let trash_full_hi = draw::trash_icon((trash_icon_px * 2).max(64), true);
        let (trash_items, trash_bytes) = shell::query_recycle_bin();
        let geom = compute_bar_geometry(disp.rect, dpi, 1, 204.0);
        let taskbar_created_msg = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };
        TASKBAR_CREATED_MSG.store(taskbar_created_msg, std::sync::atomic::Ordering::Release);
        let now = Instant::now();

        let mut app = Self {
            own_pid,
            display: disp,
            cfg,
            tracker: shell::ShellTracker::default(),
            icon_cache: HashMap::new(),
            pinned_meta: HashMap::new(),
            items: Vec::new(),
            first_dock_app: 0,
            start_logo,
            start_logo_hi,
            start_logo_px,
            trash_empty,
            trash_empty_hi,
            trash_full,
            trash_full_hi,
            trash_icon_px,
            trash_items,
            trash_bytes,
            last_trash_poll: now,
            backdrop,
            flyout_backdrop: None,
            flyout_dark: strip.is_dark(),
            wallpaper_sig,
            text_cache: text::DirectWriteCache::default(),
            glyph_cache: HashMap::new(),
            running_name_cache: HashMap::new(),
            ctrl_hwnd,
            dock_hit,
            dock_gpu,
            tooltip_gpu,
            tooltip_cache_key: None,
            tray_hit,
            tray_gpu,
            overflow_hit,
            overflow_gpu,
            quick_hit,
            quick_gpu,
            startmenu_hit,
            startmenu_gpu,
            winlist_hit,
            winlist_gpu,
            notify_hit,
            notify_gpu,
            geom,
            dock_hover_idx: None,
            dock_hover_since: now,
            dock_tooltip_suppressed: false,
            dock_pressed_idx: None,
            dock_press_x: 0.0,
            dock_dragging: false,
            drag_from_idx: 0,
            drag_target_idx: 0,
            drag_cursor_x: 0.0,
            dock_start_hover_t: 0.0,
            dock_trash_hover_t: 0.0,
            dock_cursor: None,
            dock_lens_power: 0.0,
            dock_tracking: false,
            winlist_item_idx: None,
            winlist_hover_row: None,
            winlist_hover_close: None,
            winlist_cursor: None,
            winlist_tracking: false,
            winlist_row_rects: Vec::new(),
            tray_hover_zone: None,
            tray_cursor: None,
            tray_lens_power: 0.0,
            tray_tracking: false,
            tray_zones: [
                (TrayZone::Chevron, RectF::default()),
                (TrayZone::Ime, RectF::default()),
                (TrayZone::Quick, RectF::default()),
                (TrayZone::Clock, RectF::default()),
            ],
            open_flyout: OpenFlyout::None,
            overflow_hover: None,
            overflow_pressed: None,
            overflow_cursor: None,
            overflow_tracking: false,
            overflow_cells: Vec::new(),
            quick_page: QuickPage::Main,
            quick_cursor: None,
            quick_hover_id: None,
            quick_tracking: false,
            quick_drag: QuickDrag::None,
            quick_tile_rects: [RectF::default(); 4],
            quick_split_rects: [RectF::default(); 2],
            quick_bright_rect: RectF::default(),
            quick_vol_rect: RectF::default(),
            quick_mute_rect: RectF::default(),
            quick_sub_spots: Vec::new(),
            quick_list_scroll: 0,
            quick_wifi_slot: Arc::new(Mutex::new((false, Vec::new()))),
            quick_bt_slot: Arc::new(Mutex::new((false, Vec::new()))),
            last_wifi_scan_at: None,
            last_bt_scan_at: None,
            quick_status_msg: None,
            bright_user_until: now,
            vol_user_until: now,
            startmenu_cursor: None,
            startmenu_hover: None,
            startmenu_tracking: false,
            startmenu_row_rects: Vec::new(),
            power_confirm: PowerConfirm::None,
            power_confirm_at: now,
            notices: Vec::new(),
            notice_scroll: 0,
            dnd_enabled: notify_cal::read_dnd(),
            cal_expanded: true,
            cal_view_year: local_st.wYear as i32,
            cal_view_month: local_st.wMonth as u32,
            focus_timer: notify_cal::FocusTimer::default(),
            notify_cursor: None,
            notify_hover_id: None,
            notify_tracking: false,
            notify_card_top: RectF::default(),
            notify_card_bot: RectF::default(),
            notify_hit_spots: Vec::new(),
            ime_state,
            last_ext_fg: ime_state.target_hwnd,
            sys_slot,
            sys_state: sys_init,
            clock_time,
            clock_date,
            fullscreen_hidden: false,
            taskbar_created_msg,
            anim_running: false,
            last_frame_at: now,
            last_sys_refresh: now,
            last_fast_sys_poll: now,
            last_wallpaper_poll: now,
            last_activity_at: now,
            last_ws_trim_at: None,
            started_at: now,
            boot_guard: None,
            sys_force_poll: false,
            last_bright_apply: now,
            prev_mouse_down: false,
            dock_dirty: true,
            tray_dirty: true,
            fly_dirty: false,
            winlist_dirty: false,
            shutdown_done: false,
        };
        app.refresh_dock_items();
        app.relayout(!smoke_only);
        Ok(app)
    }

    fn is_dark_glass(&self) -> bool {
        self.backdrop.as_ref().map(|b| b.is_dark).unwrap_or(self.sys_state.dark_mode)
    }

    fn ink_rgb(&self) -> [u8; 3] {
        if self.is_dark_glass() {
            [252, 253, 255]
        } else {
            [18, 20, 26]
        }
    }

    fn muted_ink_rgb(&self) -> [u8; 3] {
        if self.is_dark_glass() {
            [218, 224, 238]
        } else {
            [54, 60, 72]
        }
    }

    fn flyout_is_dark(&self) -> bool {
        if self.flyout_backdrop.is_some() {
            self.flyout_dark
        } else {
            self.is_dark_glass()
        }
    }

    fn flyout_ink_rgb(&self) -> [u8; 3] {
        if self.flyout_is_dark() {
            [252, 253, 255]
        } else {
            [16, 18, 24]
        }
    }

    fn flyout_muted_ink_rgb(&self) -> [u8; 3] {
        if self.flyout_is_dark() {
            [216, 222, 236]
        } else {
            [58, 64, 78]
        }
    }

    fn active_flyout_backdrop(&self) -> Option<&gpu::SharedBackdrop> {
        self.flyout_backdrop.as_ref().or(self.backdrop.as_ref())
    }

    fn capture_flyout_live_backdrop(&mut self, rect: RECT) {
        let mon = self.display.rect;
        let clamped = RECT {
            left: rect.left.clamp(mon.left, mon.right - 1),
            top: rect.top.clamp(mon.top, mon.bottom - 1),
            right: rect.right.clamp(mon.left + 1, mon.right),
            bottom: rect.bottom.clamp(mon.top + 1, mon.bottom),
        };
        let blur_r = (6.0 * self.display.scale).round().max(4.0) as usize;
        if let Some(strip) = wallpaper::capture_live_rect(clamped, blur_r) {
            self.flyout_dark = strip.is_dark();
            self.flyout_backdrop = gpu::SharedBackdrop::upload(&strip).ok();
        } else {
            self.flyout_dark = self.is_dark_glass();
            self.flyout_backdrop = None;
        }
    }

    fn start_live(&mut self) {
        taskbar::hide();
        let _ = taskbar::reserve_bottom(self.ctrl_hwnd, self.display.rect, self.geom.reserve_px, CB_APPBAR);
        taskbar::clamp_overhanging_maximized_windows(self.display.rect, self.own_pid);
        hotkeys::set_taskmgr_intercept(find_mactaskmgr_exe().is_some());
        hotkeys::set_explorer_intercept(find_macexplorer_exe().is_some());
        hotkeys::start(self.ctrl_hwnd);
        unsafe {
            let _ = RegisterHotKey(
                self.ctrl_hwnd,
                HOTKEY_EXIT_ID,
                HOT_KEY_MODIFIERS((MOD_CONTROL | MOD_ALT | MOD_SHIFT).0),
                b'Q' as u32,
            );
            SetTimer(self.ctrl_hwnd, TIMER_POLL, 500, None);
            SetTimer(self.ctrl_hwnd, TIMER_PREWARM, 1200, None);
        }
        self.dock_dirty = true;
        self.tray_dirty = true;
        self.render_dirty(true);
        gpu::trim_gpu();
    }

    fn shutdown(&mut self) {
        if self.shutdown_done {
            return;
        }
        self.shutdown_done = true;
        SHUTTING_DOWN.store(true, Ordering::Release);
        if let Some(ref mut g) = self.boot_guard {
            g.mark_healthy();
        }
        self.focus_timer.stop();
        notify_cal::restore_dnd_on_exit();
        hotkeys::stop();
        self.close_flyout();
        self.close_winlist();
        unsafe {
            let _ = UnregisterHotKey(self.ctrl_hwnd, HOTKEY_EXIT_ID);
            let _ = windows::Win32::UI::WindowsAndMessaging::KillTimer(self.ctrl_hwnd, TIMER_POLL);
            let _ = windows::Win32::UI::WindowsAndMessaging::KillTimer(self.ctrl_hwnd, TIMER_ANIM);
            let _ = windows::Win32::UI::WindowsAndMessaging::KillTimer(self.ctrl_hwnd, TIMER_TRAY_STOP);
            let _ = windows::Win32::UI::WindowsAndMessaging::KillTimer(self.ctrl_hwnd, TIMER_PREWARM);
        }
        // Cleanly exit hidden standby companions so quitting MacDock leaves zero background processes.
        let _ = macdock_ipc::pipe::try_send(
            &macdock_ipc::pipe::pipe_path("MacExplorer"),
            &macdock_ipc::pipe::IpcCommand::ShutdownIfHidden,
            20,
        );
        let _ = macdock_ipc::pipe::try_send(
            &macdock_ipc::pipe::pipe_path("MacTaskMgr"),
            &macdock_ipc::pipe::IpcCommand::ShutdownIfHidden,
            20,
        );
        self.anim_running = false;
        self.dock_hit.hide();
        self.dock_gpu.hide();
        self.hide_dock_tooltip();
        self.tray_hit.hide();
        self.tray_gpu.hide();
        tray::stop();
        taskbar::restore(false);
    }

    fn ensure_anim_timer(&mut self) {
        if !self.anim_running {
            unsafe {
                SetTimer(self.ctrl_hwnd, TIMER_ANIM, 16, None);
            }
            self.anim_running = true;
            self.last_frame_at = Instant::now();
        }
    }

    fn tray_width_dip() -> f32 {
        204.0
    }

    fn ensure_start_logo_size(&mut self) {
        let want = (self.geom.icon_dip * self.display.scale * 0.78).round().max(18.0) as u32;
        if want != self.start_logo_px {
            self.start_logo_px = want;
            self.start_logo = draw::start_logo(want);
            self.start_logo_hi = draw::start_logo((want * 2).max(48));
        }
        let want_trash = (self.geom.icon_dip * self.display.scale).round().clamp(24.0, 96.0) as u32;
        if want_trash != self.trash_icon_px {
            self.trash_icon_px = want_trash;
            self.trash_empty = draw::trash_icon(want_trash, false);
            self.trash_empty_hi = draw::trash_icon((want_trash * 2).max(64), false);
            self.trash_full = draw::trash_icon(want_trash, true);
            self.trash_full_hi = draw::trash_icon((want_trash * 2).max(64), true);
        }
    }

    fn relayout(&mut self, show_windows: bool) {
        let dpi = self.display.scale;
        let prev_icon_dip = self.geom.icon_dip;
        self.geom = compute_bar_geometry(self.display.rect, dpi, self.items.len(), Self::tray_width_dip());
        self.first_dock_app = self.first_dock_app.min(self.items.len().saturating_sub(self.geom.visible_apps));
        self.ensure_start_logo_size();

        // If dynamic shrink changed the physical icon size, refresh 1:1 Lanczos-3 bitmaps cleanly
        if (self.geom.icon_dip - prev_icon_dip).abs() > 0.25 && !self.items.is_empty() {
            let base_px = (self.geom.icon_dip * dpi).round().clamp(20.0, 96.0) as u32;
            let targets: Vec<String> = self.items.iter().map(|it| it.target.clone()).collect();
            for (i, t) in targets.iter().enumerate() {
                let pm = self.cached_icon(t, base_px);
                if let Some(it) = self.items.get_mut(i) {
                    it.icon_crisp = pm;
                    it.icon_crisp_hash = draw::hash_key("dock_ic_1x", &[str_hash(t), base_px as u64]);
                }
            }
        }

        let show = show_windows && !self.fullscreen_hidden;
        let pad = (SHADOW_PAD_DIP * dpi).round() as i32;
        let rad_i = self.geom.plate_radius_px.round() as i32;

        // Dock hit & visual (uniform shadow padding on all 4 sides; hover tooltip uses its own dedicated surface)
        let dr = self.geom.dock_rect;
        let dw = (dr.right - dr.left).max(1);
        let dh = (dr.bottom - dr.top).max(1);
        self.dock_hit.place(dr.left, dr.top, dw, dh, rad_i, show);
        let _ = self.dock_gpu.place(
            dr.left - pad,
            dr.top - pad,
            (dw + pad * 2) as u32,
            (dh + pad * 2) as u32,
            show,
        );
        if !show {
            self.hide_dock_tooltip();
        }

        // Right-corner Status Capsule (STRICT bottom-right original anchor!)
        let tr = self.geom.tray_rect;
        let tw = (tr.right - tr.left).max(1);
        let th = (tr.bottom - tr.top).max(1);
        self.tray_hit.place(tr.left, tr.top, tw, th, rad_i, show);
        let _ = self.tray_gpu.place(
            tr.left - pad,
            tr.top - pad,
            (tw + pad * 2) as u32,
            (th + pad * 2) as u32,
            show,
        );

        let pad_x = (7.0 * dpi).round();
        let h_f = th as f32;
        let z_y = (5.0 * dpi).round();
        let z_h = (h_f - 10.0 * dpi).round().max(10.0);
        let mut cx = pad_x;
        let chev_w = (22.0 * dpi).round();
        let r_chev = RectF { x: cx, y: z_y, w: chev_w, h: z_h };
        cx += chev_w + (2.0 * dpi).round();
        let ime_w = (24.0 * dpi).round();
        let r_ime = RectF { x: cx, y: z_y, w: ime_w, h: z_h };
        cx += ime_w + (3.0 * dpi).round();
        let quick_w = (68.0 * dpi).round();
        let r_quick = RectF { x: cx, y: z_y, w: quick_w, h: z_h };
        cx += quick_w + (5.0 * dpi).round();
        let clock_w = (tw as f32 - pad_x - cx).max((58.0 * dpi).round());
        let r_clock = RectF { x: cx, y: z_y, w: clock_w, h: z_h };
        self.tray_zones = [
            (TrayZone::Chevron, r_chev),
            (TrayZone::Ime, r_ime),
            (TrayZone::Quick, r_quick),
            (TrayZone::Clock, r_clock),
        ];

        self.layout_flyouts(show);
        self.layout_winlist(show);
        self.dock_dirty = true;
        self.tray_dirty = true;
        self.fly_dirty = true;
        self.winlist_dirty = true;
    }

    fn layout_flyouts(&mut self, base_show: bool) {
        let dpi = self.display.scale;
        let pad = (SHADOW_PAD_DIP * dpi).round() as i32;
        let gap = (FLYOUT_GAP_DIP * dpi).round() as i32;
        let rad = (18.0 * dpi).round() as i32;
        let tr = self.geom.tray_rect;
        let dr = self.geom.dock_rect;

        // 1. Compact Tray Overflow Flyout (`^`)
        if base_show && self.open_flyout == OpenFlyout::TrayOverflow {
            let count = tray::with_icons(|icons| {
                let now = Instant::now();
                icons.map(|v| v.iter().filter(|i| i.visible(now)).count()).unwrap_or(0)
            });
            let (w_dip, h_dip, _, _) = overflow_grid_metrics(count);
            let w = (w_dip * dpi).round() as i32;
            let h = (h_dip * dpi).round() as i32;
            let ov_rad = (14.0 * dpi).round() as i32;
            let chev_center_x = tr.left + (18.0 * dpi).round() as i32;
            let max_right = self.display.rect.right - (RIGHT_GAP_DIP * dpi).round() as i32;
            let min_x = self.display.rect.left + 8;
            let x = (chev_center_x - w / 2).clamp(min_x, (max_right - w).max(min_x));
            let y = tr.top - gap - h;
            if !self.overflow_hit.visible {
                self.capture_flyout_live_backdrop(RECT {
                    left: x - pad,
                    top: y - pad,
                    right: x + w + pad,
                    bottom: y + h + pad,
                });
            }
            self.overflow_hit.place(x, y, w, h, ov_rad, true);
            let _ = self.overflow_gpu.place(
                x - pad,
                y - pad,
                (w + pad * 2) as u32,
                (h + pad * 2) as u32,
                true,
            );
        } else {
            self.overflow_hit.hide();
            self.overflow_gpu.hide();
        }

        // 2. Clean Headerless Quick Control Flyout (Main + Wi-Fi & Bluetooth sub-pages)
        if base_show && self.open_flyout == OpenFlyout::QuickControl {
            let w_dip = 308.0;
            let h_dip = match self.quick_page {
                QuickPage::Main => 238.0,
                QuickPage::Wifi | QuickPage::Bluetooth => 314.0,
            };
            let w = (w_dip * dpi).round() as i32;
            let h = (h_dip * dpi).round() as i32;
            let x = tr.right - w;
            let y = tr.top - gap - h;
            if !self.quick_hit.visible {
                // Capture max possible sub-page height once before showing so switching Main <-> Wi-Fi/BT never flashes
                let max_h = (324.0 * dpi).round() as i32;
                let max_y = (tr.top - gap - max_h).max(self.display.rect.top + (12.0 * dpi).round() as i32);
                self.capture_flyout_live_backdrop(RECT {
                    left: x - pad,
                    top: max_y - pad,
                    right: x + w + pad,
                    bottom: tr.top - gap + pad,
                });
            }
            self.quick_hit.place(x, y, w, h, rad, true);
            let _ = self.quick_gpu.place(
                x - pad,
                y - pad,
                (w + pad * 2) as u32,
                (h + pad * 2) as u32,
                true,
            );

            let px = 14.0 * dpi;
            let tile_gap = 8.0 * dpi;
            let tile_w = (w as f32 - px * 2.0 - tile_gap) * 0.5;
            let tile_h = 52.0 * dpi;
            let tile_y0 = 14.0 * dpi;
            let split_w = (28.0 * dpi).round();
            for i in 0..4 {
                let col = (i % 2) as f32;
                let row = (i / 2) as f32;
                let tx = px + col * (tile_w + tile_gap);
                let ty = tile_y0 + row * (tile_h + tile_gap);
                self.quick_tile_rects[i] = RectF {
                    x: tx,
                    y: ty,
                    w: tile_w,
                    h: tile_h,
                };
                if i < 2 {
                    self.quick_split_rects[i] = RectF {
                        x: tx + tile_w - split_w,
                        y: ty,
                        w: split_w,
                        h: tile_h,
                    };
                }
            }
            let sl_x = px + 32.0 * dpi;
            let sl_w = w as f32 - px * 2.0 - 32.0 * dpi - 40.0 * dpi;
            let bright_y = tile_y0 + tile_h * 2.0 + tile_gap + 14.0 * dpi;
            self.quick_bright_rect = RectF {
                x: sl_x,
                y: bright_y,
                w: sl_w,
                h: 28.0 * dpi,
            };
            let vol_y = bright_y + 34.0 * dpi;
            self.quick_mute_rect = RectF {
                x: px - 2.0 * dpi,
                y: vol_y,
                w: 28.0 * dpi,
                h: 28.0 * dpi,
            };
            self.quick_vol_rect = RectF {
                x: sl_x,
                y: vol_y,
                w: sl_w,
                h: 28.0 * dpi,
            };
        } else {
            self.quick_hit.hide();
            self.quick_gpu.hide();
        }

        // 3. Compact 2-Column Liquid Glass Start Right-Click / Win+X Menu
        if base_show && self.open_flyout == OpenFlyout::StartMenu {
            let w_dip = 324.0;
            let pad_m = 10.0;
            let gap_c = 6.0;
            let tool_h = 36.0;
            let div_h = 12.0;
            let power_h = 50.0;
            let foot_h = 34.0;
            let h_dip = pad_m * 2.0
                + (4.0 * tool_h + 3.0 * gap_c)
                + div_h
                + power_h
                + div_h
                + foot_h;
            let w = (w_dip * dpi).round() as i32;
            let h = (h_dip * dpi).round() as i32;
            let m_rad = (18.0 * dpi).round() as i32;
            let max_right = self.display.rect.right - (RIGHT_GAP_DIP * dpi).round() as i32;
            let min_x = self.display.rect.left + 8;
            let x = dr.left.clamp(min_x, (max_right - w).max(min_x));
            let y = dr.top - gap - h;
            if !self.startmenu_hit.visible {
                self.capture_flyout_live_backdrop(RECT {
                    left: x - pad,
                    top: y - pad,
                    right: x + w + pad,
                    bottom: y + h + pad,
                });
            }
            self.startmenu_hit.place(x, y, w, h, m_rad, true);
            let _ = self.startmenu_gpu.place(
                x - pad,
                y - pad,
                (w + pad * 2) as u32,
                (h + pad * 2) as u32,
                true,
            );

            // Precompute hit rects: 2x4 tool cards (0..8), 4 power tiles (10..13), 2 bottom pills (20..21)
            self.startmenu_row_rects.clear();
            let px = (pad_m * dpi).round();
            let g = (gap_c * dpi).round();
            let rw = w as f32 - px * 2.0;
            let col_w = (rw - g) * 0.5;
            let th = (tool_h * dpi).round();
            let dh = (div_h * dpi).round();
            let ph_b = (power_h * dpi).round();
            let fh = (foot_h * dpi).round();

            let mut cy = px;
            for (idx, &(_, _, id)) in START_MENU_ROWS.iter().enumerate() {
                let col = (idx % 2) as f32;
                let row = (idx / 2) as f32;
                self.startmenu_row_rects.push((
                    id,
                    RectF {
                        x: px + col * (col_w + g),
                        y: cy + row * (th + g),
                        w: col_w,
                        h: th,
                    },
                ));
            }
            cy += 4.0 * th + 3.0 * g + dh;
            let pbw = (rw - g * 3.0) * 0.25;
            for k in 0..4u8 {
                self.startmenu_row_rects.push((
                    10 + k,
                    RectF {
                        x: px + k as f32 * (pbw + g),
                        y: cy,
                        w: pbw,
                        h: ph_b,
                    },
                ));
            }
            cy += ph_b + dh;
            self.startmenu_row_rects.push((20, RectF { x: px, y: cy, w: col_w, h: fh }));
            self.startmenu_row_rects.push((21, RectF { x: px + col_w + g, y: cy, w: col_w, h: fh }));
        } else {
            self.startmenu_hit.hide();
            self.startmenu_gpu.hide();
        }

        // 4. Compact Liquid Glass Notification Center + Lunar Calendar + Focus Session Dual-Card Flyout
        if base_show && self.open_flyout == OpenFlyout::NotifyCalendar {
            let w_dip = 296.0;
            let visible_n = self.notices.len().min(3);
            let top_h_dip = if visible_n == 0 {
                74.0
            } else {
                40.0 + visible_n as f32 * 66.0 + (visible_n.saturating_sub(1)) as f32 * 5.0 + 10.0
            };
            let card_gap_dip = 7.0;
            let bot_h_dip = if self.cal_expanded { 250.0 } else { 84.0 };
            let total_h_dip = top_h_dip + card_gap_dip + bot_h_dip;

            let w = (w_dip * dpi).round() as i32;
            let h = (total_h_dip * dpi).round() as i32;
            let x = tr.right - w;
            let y = (tr.top - gap - h).max(self.display.rect.top + (12.0 * dpi).round() as i32);

            if !self.notify_hit.visible {
                // Capture max possible height once before showing so toggling calendar never flashes or self-captures
                let max_h = (520.0 * dpi).round() as i32;
                let max_y = (tr.top - gap - max_h).max(self.display.rect.top + (12.0 * dpi).round() as i32);
                self.capture_flyout_live_backdrop(RECT {
                    left: x - pad,
                    top: max_y - pad,
                    right: x + w + pad,
                    bottom: tr.top - gap + pad,
                });
            }

            self.notify_card_top = RectF {
                x: 0.0,
                y: 0.0,
                w: w as f32,
                h: (top_h_dip * dpi).round(),
            };
            self.notify_card_bot = RectF {
                x: 0.0,
                y: ((top_h_dip + card_gap_dip) * dpi).round(),
                w: w as f32,
                h: (bot_h_dip * dpi).round(),
            };
            self.notify_hit.place(x, y, w, h, rad, true);
            let _ = self.notify_gpu.place(
                x - pad,
                y - pad,
                (w + pad * 2) as u32,
                (h + pad * 2) as u32,
                true,
            );
        } else {
            self.notify_hit.hide();
            self.notify_gpu.hide();
        }
    }

    fn layout_winlist(&mut self, base_show: bool) {
        let dpi = self.display.scale;
        let pad = (SHADOW_PAD_DIP * dpi).round() as i32;
        let gap = (FLYOUT_GAP_DIP * dpi).round() as i32;
        let dr = self.geom.dock_rect;

        let Some(idx) = self.winlist_item_idx else {
            self.winlist_hit.hide();
            self.winlist_gpu.hide();
            return;
        };
        if !base_show || self.open_flyout != OpenFlyout::None || self.dock_dragging {
            self.winlist_hit.hide();
            self.winlist_gpu.hide();
            return;
        }
        let Some(item) = self.items.get(idx) else {
            self.close_winlist();
            return;
        };
        if item.windows.len() < 2 || !(self.first_dock_app..self.first_dock_app + self.geom.visible_apps).contains(&idx) {
            self.close_winlist();
            return;
        }

        let n = item.windows.len().min(8);
        let w_dip = 264.0;
        let pad_w = 8.0;
        let row_h_dip = 32.0;
        let h_dip = pad_w * 2.0 + n as f32 * row_h_dip;
        let w = (w_dip * dpi).round() as i32;
        let h = (h_dip * dpi).round() as i32;
        let w_rad = (14.0 * dpi).round() as i32;

        let slot_cx = dr.left
            + ((self.geom.pad_x_dip
                + (idx - self.first_dock_app + 1) as f32 * (self.geom.slot_dip + self.geom.gap_dip)
                + self.geom.slot_dip * 0.5)
                * dpi)
                .round() as i32;
        let max_right = self.display.rect.right - (RIGHT_GAP_DIP * dpi).round() as i32;
        let min_x = self.display.rect.left + 8;
        let x = (slot_cx - w / 2).clamp(min_x, (max_right - w).max(min_x));
        let y = dr.top - gap - h;
        if !self.winlist_hit.visible {
            self.flush_clear_dock_tooltip();
            self.capture_flyout_live_backdrop(RECT {
                left: x - pad,
                top: y - pad,
                right: x + w + pad,
                bottom: y + h + pad,
            });
        }
        self.winlist_hit.place(x, y, w, h, w_rad, true);
        let _ = self.winlist_gpu.place(
            x - pad,
            y - pad,
            (w + pad * 2) as u32,
            (h + pad * 2) as u32,
            true,
        );
    }

    fn close_winlist(&mut self) {
        if self.winlist_item_idx.is_none() {
            return;
        }
        self.winlist_item_idx = None;
        self.winlist_hover_row = None;
        self.winlist_hover_close = None;
        self.winlist_cursor = None;
        self.winlist_tracking = false;
        self.winlist_row_rects.clear();
        self.winlist_hit.hide();
        self.winlist_gpu.hide();
        if self.open_flyout == OpenFlyout::None {
            self.flyout_backdrop = None;
        }
        self.dock_dirty = true;
        self.last_activity_at = Instant::now();
    }

    fn hide_dock_tooltip(&mut self) {
        if self.tooltip_cache_key.is_some() {
            self.tooltip_gpu.hide();
            self.tooltip_cache_key = None;
        }
    }

    fn update_dock_tooltip(&mut self, tooltip: Option<(f32, String)>) {
        if self.fullscreen_hidden {
            self.hide_dock_tooltip();
            return;
        }
        let Some((tip_cx_screen, title)) = tooltip else {
            self.hide_dock_tooltip();
            return;
        };

        let dpi = self.display.scale;
        let font_px = (12.0 * dpi).round() as u32;
        let Some(mask) = self.text_cache.get_or_rasterize(&title, font_px, 500) else {
            self.hide_dock_tooltip();
            return;
        };
        let tw = mask.w as f32;
        let th = mask.h as f32;
        let pill_w = (tw + 18.0 * dpi).round();
        let pill_h = (th + 8.0 * dpi).max(24.0 * dpi).round();
        let (win_x, win_y, win_w, win_h, tip_pad) =
            compute_tooltip_window_rect(self.display.rect, self.geom.dock_rect.top, tip_cx_screen, pill_w, pill_h, dpi);
        let dark = self.is_dark_glass();
        let cache_key = (win_x, win_y, win_w, win_h, title, dark, self.wallpaper_sig);
        if self.tooltip_cache_key.as_ref() == Some(&cache_key) {
            return;
        }

        if self.tooltip_gpu.place(win_x, win_y, win_w, win_h, true).is_err() {
            self.hide_dock_tooltip();
            return;
        }
        let (bd_xform, has_bd) = match self.backdrop.as_ref() {
            Some(b) => (b.xform_for_window(win_x, win_y), 1.0),
            None => ([0.0, 0.0, 1.0, 1.0], 0.0),
        };
        let plate = gpu::PlateParams {
            win_size: [win_w as f32, win_h as f32],
            plate_pos: [tip_pad, tip_pad],
            plate_size: [pill_w, pill_h],
            plate_radius: pill_h * 0.5,
            dpi,
            tint_rgba: [0.0, 0.0, 0.0, 0.0],
            lens_pos: [tip_pad + pill_w * 0.5, tip_pad + pill_h * 0.5],
            lens_power: 0.0,
            plate_alpha: 1.0,
            bd_xform,
            has_backdrop: has_bd,
            dark_mode: if dark { 1.0 } else { 0.0 },
            frost_strength: 0.56,
            bevel_scale: 0.72,
            shadow_scale: TOOLTIP_SHADOW_SCALE,
            shadow_alpha: TOOLTIP_SHADOW_ALPHA,
            _plate_pad: [0.0, 0.0],
        };
        let ink = self.ink_rgb();
        self.tooltip_gpu.begin_frame();
        self.tooltip_gpu
            .push_text_ct(&mask, tip_pad + (pill_w - tw) * 0.5, tip_pad + (pill_h - th) * 0.5, ink, 1.0);
        let _ = self.tooltip_gpu.present(&[plate], self.backdrop.as_ref());
        self.tooltip_cache_key = Some(cache_key);
    }

    /// Synchronously dismiss any floating Dock hover tooltip ("开始" / app name pill) and wait
    /// for DWM composition before live BitBlt capture so no ghost pill can ever bleed into a flyout!
    fn flush_clear_dock_tooltip(&mut self) {
        let had_tip = self.tooltip_cache_key.is_some();
        let had_hover = self.dock_hover_idx.is_some()
            || self.dock_start_hover_t > 0.01
            || self.dock_trash_hover_t > 0.01
            || self.items.iter().any(|it| it.hover_t > 0.01);
        self.dock_tooltip_suppressed = true;
        self.hide_dock_tooltip();
        if had_hover {
            self.dock_hover_idx = None;
            self.dock_start_hover_t = 0.0;
            self.dock_trash_hover_t = 0.0;
            for it in &mut self.items {
                it.hover_t = 0.0;
            }
            self.render_dock();
            self.dock_dirty = false;
        }
        if had_tip || had_hover {
            unsafe {
                let _ = windows::Win32::Graphics::Dwm::DwmFlush();
                let _ = windows::Win32::Graphics::Dwm::DwmFlush();
            }
        }
    }

    fn toggle_flyout(&mut self, target: OpenFlyout) {
        if self.open_flyout == target {
            self.close_flyout();
            return;
        }
        self.close_winlist();
        unsafe {
            let _ = windows::Win32::UI::WindowsAndMessaging::KillTimer(self.ctrl_hwnd, TIMER_TRAY_STOP);
        }
        self.close_flyout();
        // Clear any floating Dock tooltip pill ("开始" etc.) BEFORE capturing live behind-window glass!
        self.flush_clear_dock_tooltip();
        self.open_flyout = target;
        match target {
            OpenFlyout::TrayOverflow => {
                let _ = tray::start(self.ctrl_hwnd);
                self.overflow_hover = None;
                self.overflow_pressed = None;
            }
            OpenFlyout::QuickControl => {
                sysctl::spawn_full_refresh(self.sys_slot.clone());
                self.quick_page = QuickPage::Main;
                self.quick_list_scroll = 0;
                self.quick_hover_id = None;
                self.quick_drag = QuickDrag::None;
                self.quick_status_msg = None;
                // Pre-warm Wi-Fi & Bluetooth lists immediately so clicking `>` opens populated in 0ms
                self.spawn_quick_wifi_scan(true);
                self.spawn_quick_bt_scan();
            }
            OpenFlyout::StartMenu => {
                self.startmenu_hover = None;
                self.power_confirm = PowerConfirm::None;
            }
            OpenFlyout::NotifyCalendar => {
                self.notices = notify_cal::load_notifications();
                self.notice_scroll = 0;
                self.dnd_enabled = notify_cal::read_dnd();
                let st: SYSTEMTIME = unsafe { GetLocalTime() };
                self.cal_view_year = st.wYear as i32;
                self.cal_view_month = st.wMonth as u32;
                self.notify_hover_id = None;
            }
            OpenFlyout::None => {}
        }
        self.layout_flyouts(!self.fullscreen_hidden);
        self.tray_dirty = true;
        self.fly_dirty = true;
        self.ensure_anim_timer();
        self.render_dirty(true);
    }

    fn close_flyout(&mut self) {
        self.close_flyout_ex(false);
    }

    fn close_flyout_ex(&mut self, defer_tray_stop: bool) {
        if self.open_flyout == OpenFlyout::None {
            return;
        }
        if self.open_flyout == OpenFlyout::TrayOverflow {
            if defer_tray_stop {
                unsafe {
                    SetTimer(self.ctrl_hwnd, TIMER_TRAY_STOP, 300, None);
                }
            } else {
                unsafe {
                    let _ = windows::Win32::UI::WindowsAndMessaging::KillTimer(self.ctrl_hwnd, TIMER_TRAY_STOP);
                }
                tray::stop();
            }
        }
        self.open_flyout = OpenFlyout::None;
        self.overflow_pressed = None;
        self.quick_page = QuickPage::Main;
        self.quick_list_scroll = 0;
        self.quick_drag = QuickDrag::None;
        self.quick_status_msg = None;
        self.startmenu_hover = None;
        self.power_confirm = PowerConfirm::None;
        self.overflow_hit.hide();
        self.overflow_gpu.hide();
        self.quick_hit.hide();
        self.quick_gpu.hide();
        self.startmenu_hit.hide();
        self.startmenu_gpu.hide();
        self.notify_hit.hide();
        self.notify_gpu.hide();
        self.flyout_backdrop = None;
        self.notices.clear();
        self.notices.shrink_to_fit();
        if let Ok(mut g) = self.quick_wifi_slot.lock() {
            g.1.clear();
            g.1.shrink_to_fit();
        }
        if let Ok(mut g) = self.quick_bt_slot.lock() {
            g.1.clear();
            g.1.shrink_to_fit();
        }
        self.text_cache.trim_to(48);
        if self.glyph_cache.len() > 48 {
            self.glyph_cache.clear();
            self.glyph_cache.shrink_to_fit();
        }
        self.last_activity_at = Instant::now();
        self.tray_dirty = true;
        self.render_dirty(true);
    }

    fn resync_pinned_from_windows(&mut self) {
        self.cfg.pinned = shell::discover_pinned_apps();
        self.cfg.save();
        self.icon_cache.clear();
        self.pinned_meta.clear();
        self.refresh_dock_items();
        self.relayout(true);
        self.render_dirty(true);
    }

    fn refresh_dock_items(&mut self) {
        if self.dock_dragging {
            return;
        }
        let windows = self.tracker.app_windows(self.own_pid);
        let old_hover: HashMap<String, f32> = self.items.iter().map(|it| (it.key.clone(), it.hover_t)).collect();
        let base_px = (self.geom.icon_dip * self.display.scale).round().clamp(20.0, 96.0) as u32;
        let hi_px = ((self.geom.icon_dip * self.display.scale * HOVER_MAX_SCALE).round() as u32).clamp(base_px, 128);

        let mut next = Vec::<DockItem>::new();
        let mut seen_keys = std::collections::HashSet::<String>::new();
        let mut matched_win = vec![false; windows.len()];

        // 1. Pinned apps first (preserving exact user order + multi-window grouping)
        let pinned_targets = self.cfg.pinned.clone();
        for target in pinned_targets {
            let (ident, name) = if let Some(cached) = self.pinned_meta.get(&target) {
                (cached.0.clone(), cached.1.clone())
            } else {
                let ident = shell::resolve_target_identity(&target);
                let name = shell::display_name(&target)
                    .map(|s| s.trim_end_matches(".exe").trim_end_matches(".lnk").to_string())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| {
                        std::path::Path::new(&target)
                            .file_stem()
                            .map(|s| s.to_string_lossy().into_owned())
                            .unwrap_or_else(|| "应用".to_string())
                    });
                if self.pinned_meta.len() > 64 {
                    self.pinned_meta.clear();
                }
                self.pinned_meta.insert(target.clone(), (ident.clone(), name.clone()));
                (ident, name)
            };
            if !seen_keys.insert(ident.key.clone()) {
                continue;
            }
            let mut app_wins = Vec::new();
            for (i, w) in windows.iter().enumerate() {
                if matched_win[i] {
                    continue;
                }
                if ident.matches_window(w) {
                    matched_win[i] = true;
                    app_wins.push(WindowEntry {
                        hwnd: w.hwnd,
                        title: w.title.clone(),
                        active: w.active,
                    });
                }
            }
            let icon_crisp = self.cached_icon(&target, base_px);
            let icon_hi = self.cached_icon(&target, hi_px);
            let icon_crisp_hash = draw::hash_key("dock_ic_1x", &[str_hash(&target), base_px as u64]);
            let icon_hi_hash = draw::hash_key("dock_ic_hi", &[str_hash(&target), hi_px as u64]);
            let hover_t = old_hover.get(&ident.key).copied().unwrap_or(0.0);
            next.push(DockItem {
                key: ident.key,
                target,
                name,
                pinned: true,
                windows: app_wins,
                icon_crisp_hash,
                icon_crisp,
                icon_hi_hash,
                icon_hi,
                hover_t,
            });
        }

        // 2. Unpinned running windows (grouped per app identity)
        let mut running_map: HashMap<String, usize> = HashMap::new();
        for (i, w) in windows.iter().enumerate() {
            if matched_win[i] {
                continue;
            }
            let (key, target) = if let Some(ref e) = w.exe {
                let fname = e.rsplit(['\\', '/']).next().unwrap_or(e).to_ascii_lowercase();
                (format!("exe_name:{fname}"), e.clone())
            } else if let Some(ref a) = w.aumid {
                (format!("aumid:{}", a.to_ascii_lowercase()), format!(r"shell:AppsFolder\{a}"))
            } else {
                continue;
            };
            let entry = WindowEntry {
                hwnd: w.hwnd,
                title: w.title.clone(),
                active: w.active,
            };
            if let Some(&idx) = running_map.get(&key) {
                next[idx].windows.push(entry);
                continue;
            }
            let name = if let Some(cached) = self.running_name_cache.get(&key) {
                cached.clone()
            } else {
                let resolved = shell::friendly_name(w.exe.as_deref(), w.aumid.as_deref(), &w.title);
                if self.running_name_cache.len() >= 64 {
                    self.running_name_cache.clear();
                }
                self.running_name_cache.insert(key.clone(), resolved.clone());
                resolved
            };
            let icon_crisp = self.cached_icon(&target, base_px);
            let icon_hi = self.cached_icon(&target, hi_px);
            let icon_crisp_hash = draw::hash_key("dock_ic_1x", &[str_hash(&target), base_px as u64]);
            let icon_hi_hash = draw::hash_key("dock_ic_hi", &[str_hash(&target), hi_px as u64]);
            let hover_t = old_hover.get(&key).copied().unwrap_or(0.0);
            running_map.insert(key.clone(), next.len());
            next.push(DockItem {
                key,
                target,
                name,
                pinned: false,
                windows: vec![entry],
                icon_crisp_hash,
                icon_crisp,
                icon_hi_hash,
                icon_hi,
                hover_t,
            });
            if next.len() >= 36 {
                break;
            }
        }

        let changed = !dock_items_visually_equal(&self.items, &next);
        let count_changed = next.len() != self.items.len();
        self.items = next;
        if changed {
            self.dock_dirty = true;
            self.last_activity_at = Instant::now();
            if self.winlist_item_idx.is_some() {
                self.layout_winlist(!self.fullscreen_hidden);
                self.winlist_dirty = true;
            }
            if count_changed {
                self.relayout(true);
            }
        }
    }

    fn prune_icon_cache_if_needed(&mut self) {
        if self.icon_cache.len() >= MAX_ICON_CACHE {
            let active: std::collections::HashSet<&str> = self.items.iter().map(|i| i.target.as_str()).collect();
            self.icon_cache.retain(|(k, _), _| active.contains(k.as_str()));
            if self.icon_cache.len() >= MAX_ICON_CACHE {
                self.icon_cache.clear();
            }
            self.icon_cache.shrink_to_fit();
        }
    }

    fn cached_icon(&mut self, target: &str, px: u32) -> Option<Arc<Pixmap>> {
        if config::is_unc_or_device_path(target) {
            return draw::fallback_app_icon(px).map(Arc::new);
        }
        let k = (target.to_string(), px);
        if let Some(pm) = self.icon_cache.get(&k) {
            return pm.clone();
        }
        self.prune_icon_cache_if_needed();
        let pm = shell::extract_icon(target, px)
            .or_else(|| draw::fallback_app_icon(px))
            .map(Arc::new);
        self.icon_cache.insert(k, pm.clone());
        pm
    }

    fn cached_real_icon(&mut self, target: &str, px: u32) -> Option<Arc<Pixmap>> {
        if config::is_unc_or_device_path(target) {
            return None;
        }
        let k = (format!("real:{target}"), px);
        if let Some(pm) = self.icon_cache.get(&k) {
            return pm.clone();
        }
        self.prune_icon_cache_if_needed();
        let pm = shell::extract_icon(target, px).map(Arc::new);
        self.icon_cache.insert(k, pm.clone());
        pm
    }

    /// Global cursor exit guard: guarantees hover scale / tooltip / window-list NEVER get stuck
    /// even after SetCapture/ReleaseCapture cancels TrackMouseEvent or another window steals input.
    fn enforce_cursor_leave_guard(&mut self) {
        let mut pt = POINT::default();
        if unsafe { GetCursorPos(&mut pt) }.is_err() {
            return;
        }
        let dpi = self.display.scale;

        if !self.dock_dragging && (self.dock_hover_idx.is_some() || self.dock_cursor.is_some() || self.winlist_item_idx.is_some()) {
            let in_dock = pt_in_rect(pt, self.dock_hit.rect);
            let in_winlist_or_bridge = if self.winlist_item_idx.is_some() {
                let wr = self.winlist_hit.rect;
                let bridge = RECT {
                    left: wr.left.min(self.dock_hit.rect.left),
                    top: wr.top,
                    right: wr.right.max(self.dock_hit.rect.right),
                    bottom: self.dock_hit.rect.bottom,
                };
                pt_in_rect(pt, wr) || (pt_in_rect(pt, bridge) && pt.y >= wr.bottom - (4.0 * dpi) as i32 && pt.y <= self.dock_hit.rect.top + (4.0 * dpi) as i32)
            } else {
                false
            };

            if !in_dock && !in_winlist_or_bridge {
                self.dock_tracking = false;
                self.dock_cursor = None;
                self.dock_hover_idx = None;
                self.dock_tooltip_suppressed = false;
                self.dock_dirty = true;
                self.close_winlist();
                self.ensure_anim_timer();
            } else if !in_dock && in_winlist_or_bridge {
                // Cursor moved up into the window-list popover: keep winlist alive, soften dock cursor
                self.dock_tracking = false;
                self.dock_cursor = None;
                self.dock_dirty = true;
            }
        }

        if (self.tray_hover_zone.is_some() || self.tray_cursor.is_some()) && !pt_in_rect(pt, self.tray_hit.rect) {
            self.tray_tracking = false;
            self.tray_cursor = None;
            self.tray_hover_zone = None;
            self.tray_dirty = true;
            self.ensure_anim_timer();
        }
    }

    fn refresh_ime(&mut self) {
        let next = ime::read_state(self.own_pid, self.last_ext_fg, Some(self.ime_state));
        if next.target_hwnd != 0 {
            self.last_ext_fg = next.target_hwnd;
        }
        self.tray_dirty |= next.is_chinese != self.ime_state.is_chinese || next.lang_id != self.ime_state.lang_id;
        // Identical labels can still belong to different foreground windows.
        self.ime_state = next;
    }

    fn poll_tick(&mut self) {
        if self.started_at.elapsed() >= Duration::from_secs(10) {
            if let Some(ref mut g) = self.boot_guard {
                g.mark_healthy();
            }
        }
        taskbar::keep_hidden();
        if !self.fullscreen_hidden {
            taskbar::ensure_bottom_reserved(self.ctrl_hwnd, self.display.rect, self.geom.reserve_px, CB_APPBAR);
            let _ = taskbar::clamp_foreground_if_overhanging(self.display.rect, self.own_pid);
        }
        self.enforce_cursor_leave_guard();

        // Auto-expire two-click power confirm after 3 seconds
        if self.power_confirm != PowerConfirm::None && self.power_confirm_at.elapsed() >= Duration::from_secs(3) {
            self.power_confirm = PowerConfirm::None;
            if self.open_flyout == OpenFlyout::StartMenu {
                self.fly_dirty = true;
            }
        }

        let fs = taskbar::is_foreground_fullscreen(self.display.rect, self.own_pid);
        if fs != self.fullscreen_hidden {
            self.fullscreen_hidden = fs;
            hotkeys::set_enabled(!fs);
            if fs {
                self.close_flyout();
                self.close_winlist();
                self.hide_dock_tooltip();
                taskbar::unreserve_bottom();
            } else {
                let _ = taskbar::reserve_bottom(self.ctrl_hwnd, self.display.rect, self.geom.reserve_px, CB_APPBAR);
                taskbar::clamp_overhanging_maximized_windows(self.display.rect, self.own_pid);
            }
            self.relayout(true);
        }

        // Advance focus session countdown if active
        if self.focus_timer.tick() {
            if !self.focus_timer.running {
                self.dnd_enabled = notify_cal::read_dnd();
            }
            if self.open_flyout == OpenFlyout::NotifyCalendar {
                self.fly_dirty = true;
            }
        }

        let (tm, dt) = format_local_clock();
        if tm != self.clock_time || dt != self.clock_date {
            self.clock_time = tm;
            self.clock_date = dt;
            self.tray_dirty = true;
        }

        self.refresh_ime();

        let now = Instant::now();
        let quick_open = self.open_flyout == OpenFlyout::QuickControl;
        if self.sys_force_poll || quick_open || self.last_fast_sys_poll.elapsed() >= Duration::from_millis(1500) {
            self.sys_force_poll = false;
            self.last_fast_sys_poll = now;
            let prev = self.sys_slot.lock().map(|g| g.clone()).unwrap_or_else(|_| self.sys_state.clone());
            let mut fast = sysctl::read_fast_snapshot(&prev);
            // Never snap sliders back while the user is actively dragging or just committed a hardware change
            if self.quick_drag == QuickDrag::Brightness || now < self.bright_user_until {
                fast.brightness = self.sys_state.brightness;
            }
            if self.quick_drag == QuickDrag::Volume || now < self.vol_user_until {
                fast.volume = self.sys_state.volume;
                fast.muted = self.sys_state.muted;
            }
            let sys_changed = (fast.volume - self.sys_state.volume).abs() > 0.01
                || fast.muted != self.sys_state.muted
                || fast.battery_pct != self.sys_state.battery_pct
                || fast.charging != self.sys_state.charging
                || fast.wifi_connected != self.sys_state.wifi_connected
                || fast.wifi_on != self.sys_state.wifi_on
                || fast.wifi_name != self.sys_state.wifi_name
                || fast.bt_on != self.sys_state.bt_on
                || fast.bt_available != self.sys_state.bt_available
                || fast.power_saver != self.sys_state.power_saver
                || fast.dark_mode != self.sys_state.dark_mode
                || fast.brightness != self.sys_state.brightness;
            if sys_changed {
                self.sys_state = fast.clone();
                if let Ok(mut g) = self.sys_slot.lock() {
                    *g = fast;
                }
                self.tray_dirty = true;
                if quick_open {
                    self.fly_dirty = true;
                }
            }
        }
        // Only run WMI / WinRT Radio full refresh while Quick Control is actively open
        if quick_open && self.last_sys_refresh.elapsed() >= Duration::from_secs(12) {
            self.last_sys_refresh = now;
            sysctl::spawn_full_refresh(self.sys_slot.clone());
        }

        if self.last_wallpaper_poll.elapsed() >= Duration::from_secs(4) {
            self.last_wallpaper_poll = now;
            let sig = wallpaper::wallpaper_fingerprint();
            if sig != self.wallpaper_sig {
                self.wallpaper_sig = sig;
                let band_h = ((BACKDROP_BAND_DIP * self.display.scale).round() as u32)
                    .min(self.display.height_px() as u32);
                let strip = wallpaper::capture_bottom_band(self.display.rect, band_h);
                self.backdrop = gpu::SharedBackdrop::upload(&strip).ok();
                self.glyph_cache.clear();
                self.dock_dirty = true;
                self.tray_dirty = true;
                self.fly_dirty = true;
                self.winlist_dirty = true;
            }
        }

        if self.last_trash_poll.elapsed() >= Duration::from_secs(2) {
            self.last_trash_poll = now;
            self.refresh_trash_state();
        }

        self.refresh_dock_items();
        self.render_dirty(false);

        // Guarded idle memory/GPU trim (only when truly idle with no active flyout or animation)
        let is_idle = self.open_flyout == OpenFlyout::None
            && self.winlist_item_idx.is_none()
            && self.tooltip_cache_key.is_none()
            && self.dock_hover_idx.is_none()
            && self.tray_hover_zone.is_none()
            && !self.anim_running
            && !self.dock_dragging;
        if is_idle && self.last_activity_at.elapsed() >= Duration::from_secs(15) {
            let cooldown_ok = self
                .last_ws_trim_at
                .map(|t| t.elapsed() >= Duration::from_secs(120))
                .unwrap_or(true);
            if cooldown_ok {
                self.last_ws_trim_at = Some(now);
                self.text_cache.trim_to(40);
                gpu::trim_gpu();
                gpu::trim_process_working_set();
            }
        }
    }

    fn anim_tick(&mut self) {
        self.enforce_cursor_leave_guard();

        let now = Instant::now();
        let dt = now.duration_since(self.last_frame_at).as_secs_f32().clamp(0.001, 0.05);
        self.last_frame_at = now;
        let step = 1.0 - (-18.0 * dt).exp();
        let mut moving = false;

        // Smooth hover scale & cursor lens
        let target_start = if !self.dock_dragging && self.dock_hover_idx == Some(DOCK_IDX_START) { 1.0 } else { 0.0 };
        if (self.dock_start_hover_t - target_start).abs() > 0.003 {
            self.dock_start_hover_t += (target_start - self.dock_start_hover_t) * step;
            self.dock_dirty = true;
            moving = true;
        } else {
            self.dock_start_hover_t = target_start;
        }
        let target_trash = if !self.dock_dragging && self.dock_hover_idx == Some(DOCK_IDX_TRASH) { 1.0 } else { 0.0 };
        if (self.dock_trash_hover_t - target_trash).abs() > 0.003 {
            self.dock_trash_hover_t += (target_trash - self.dock_trash_hover_t) * step;
            self.dock_dirty = true;
            moving = true;
        } else {
            self.dock_trash_hover_t = target_trash;
        }
        for (i, item) in self.items.iter_mut().enumerate() {
            let target = if !self.dock_dragging && self.dock_hover_idx == Some(i as isize) { 1.0 } else { 0.0 };
            if (item.hover_t - target).abs() > 0.003 {
                item.hover_t += (target - item.hover_t) * step;
                self.dock_dirty = true;
                moving = true;
            } else {
                item.hover_t = target;
            }
        }
        let target_dock_lens = if self.dock_cursor.is_some() { 1.0 } else { 0.0 };
        if (self.dock_lens_power - target_dock_lens).abs() > 0.005 {
            self.dock_lens_power += (target_dock_lens - self.dock_lens_power) * step;
            self.dock_dirty = true;
            moving = true;
        } else {
            self.dock_lens_power = target_dock_lens;
        }

        let target_tray_lens = if self.tray_cursor.is_some() { 1.0 } else { 0.0 };
        if (self.tray_lens_power - target_tray_lens).abs() > 0.005 {
            self.tray_lens_power += (target_tray_lens - self.tray_lens_power) * step;
            self.tray_dirty = true;
            moving = true;
        } else {
            self.tray_lens_power = target_tray_lens;
        }

        // Delayed hover reveal: 180ms for single-window tooltip, 260ms for multi-window list popover
        if !self.dock_dragging && !self.dock_tooltip_suppressed && self.open_flyout == OpenFlyout::None {
            if let Some(hidx) = self.dock_hover_idx {
                let elapsed_ms = now.duration_since(self.dock_hover_since).as_millis() as u64;
                if usize::try_from(hidx)
                    .ok()
                    .and_then(|i| self.items.get(i))
                    .is_some_and(|it| it.windows.len() >= 2)
                {
                    if elapsed_ms >= WINLIST_DELAY_MS {
                        if self.winlist_item_idx != Some(hidx as usize) {
                            self.winlist_item_idx = Some(hidx as usize);
                            self.winlist_hover_row = None;
                            self.winlist_hover_close = None;
                            self.layout_winlist(!self.fullscreen_hidden);
                            self.winlist_dirty = true;
                            self.dock_dirty = true;
                        }
                    } else {
                        moving = true;
                    }
                } else {
                    if self.winlist_item_idx.is_some() {
                        self.close_winlist();
                    }
                    if elapsed_ms < TOOLTIP_DELAY_MS + 40 {
                        self.dock_dirty = true;
                        moving = true;
                    }
                }
            }
        }

        // Keep guard ticking while hovering Dock or while any flyout / winlist is open
        if self.dock_hover_idx.is_some() || self.tray_hover_zone.is_some() || self.winlist_item_idx.is_some() {
            moving = true;
        }

        // Click-outside auto-dismiss for open flyouts
        if self.open_flyout != OpenFlyout::None {
            moving = true;
            let down = unsafe {
                (GetAsyncKeyState(VK_LBUTTON.0 as i32) as u16 & 0x8000) != 0
                    || (GetAsyncKeyState(VK_RBUTTON.0 as i32) as u16 & 0x8000) != 0
            };
            if down && !self.prev_mouse_down && self.quick_drag == QuickDrag::None {
                let mut pt = POINT::default();
                unsafe {
                    let _ = GetCursorPos(&mut pt);
                }
                let in_anchor = match self.open_flyout {
                    OpenFlyout::StartMenu => pt_in_rect(pt, self.dock_hit.rect),
                    OpenFlyout::TrayOverflow | OpenFlyout::QuickControl | OpenFlyout::NotifyCalendar => {
                        pt_in_rect(pt, self.tray_hit.rect)
                    }
                    OpenFlyout::None => false,
                };
                let in_fly = match self.open_flyout {
                    OpenFlyout::TrayOverflow => pt_in_rect(pt, self.overflow_hit.rect),
                    OpenFlyout::QuickControl => pt_in_rect(pt, self.quick_hit.rect),
                    OpenFlyout::StartMenu => pt_in_rect(pt, self.startmenu_hit.rect),
                    OpenFlyout::NotifyCalendar => pt_in_rect(pt, self.notify_hit.rect),
                    OpenFlyout::None => false,
                };
                if !in_anchor && !in_fly {
                    self.close_flyout();
                }
            }
            self.prev_mouse_down = down;
        } else {
            self.prev_mouse_down = false;
        }

        self.render_dirty(false);

        if !moving && self.anim_running {
            unsafe {
                let _ = windows::Win32::UI::WindowsAndMessaging::KillTimer(self.ctrl_hwnd, TIMER_ANIM);
            }
            self.anim_running = false;
        }
    }

    fn render_dirty(&mut self, force: bool) {
        if self.fullscreen_hidden {
            return;
        }
        if force || self.dock_dirty {
            self.render_dock();
            self.dock_dirty = false;
        }
        if force || self.tray_dirty {
            self.render_tray_capsule();
            self.tray_dirty = false;
        }
        if (force || self.fly_dirty) && self.open_flyout != OpenFlyout::None {
            match self.open_flyout {
                OpenFlyout::TrayOverflow => self.render_overflow_flyout(),
                OpenFlyout::QuickControl => self.render_quick_flyout(),
                OpenFlyout::StartMenu => self.render_start_menu(),
                OpenFlyout::NotifyCalendar => self.render_notify_calendar(),
                OpenFlyout::None => {}
            }
            self.fly_dirty = false;
        }
        if (force || self.winlist_dirty) && self.winlist_item_idx.is_some() {
            self.render_winlist();
            self.winlist_dirty = false;
        }
    }

    // ------------------------------------------------------------------------
    // Render 1: Variant A Balanced Clear Liquid Glass Dock (dynamic shrink + live drag reorder)
    // ------------------------------------------------------------------------
    fn render_dock(&mut self) {
        let dpi = self.display.scale;
        let pad = (SHADOW_PAD_DIP * dpi).round();
        let dr = self.geom.dock_rect;
        let pw = (dr.right - dr.left) as f32;
        let ph = (dr.bottom - dr.top) as f32;
        let (ww, wh) = self.dock_gpu.size();
        let (wx, wy) = self.dock_gpu.origin();
        let dark = self.is_dark_glass();

        let (bd_xform, has_bd) = match self.backdrop.as_ref() {
            Some(b) => (b.xform_for_window(wx, wy), 1.0),
            None => ([0.0, 0.0, 1.0, 1.0], 0.0),
        };
        let lens_pos = self
            .dock_cursor
            .map(|(cx, cy)| [pad + cx, pad + cy])
            .unwrap_or([pad + pw * 0.5, pad + ph * 0.5]);

        let plate = gpu::PlateParams {
            win_size: [ww as f32, wh as f32],
            plate_pos: [pad, pad],
            plate_size: [pw, ph],
            plate_radius: self.geom.plate_radius_px,
            dpi,
            tint_rgba: [0.0, 0.0, 0.0, 0.0],
            lens_pos,
            lens_power: self.dock_lens_power,
            plate_alpha: 1.0,
            bd_xform,
            has_backdrop: has_bd,
            dark_mode: if dark { 1.0 } else { 0.0 },
            frost_strength: 0.04,
            bevel_scale: 1.12,
            shadow_scale: 1.0,
            shadow_alpha: 1.0,
            _plate_pad: [0.0, 0.0],
        };

        self.dock_gpu.begin_frame();

        let pad_x = self.geom.pad_x_dip * dpi;
        let slot_w = self.geom.slot_dip * dpi;
        let gap_w = self.geom.gap_dip * dpi;
        let stride = slot_w + gap_w;
        let icon_base = self.geom.icon_dip * dpi;
        let center_y = pad + ph * 0.5;

        // 1. Start Button (locked leftmost)
        let start_scale = 1.0 + (HOVER_MAX_SCALE - 1.0) * self.dock_start_hover_t;
        let start_lift = HOVER_MAX_LIFT_DIP * dpi * self.dock_start_hover_t;
        let s_cx = (pad + pad_x + slot_w * 0.5).round();
        if self.dock_start_hover_t > 0.02 || self.open_flyout == OpenFlyout::StartMenu {
            let glow_a = 0.26 * self.dock_start_hover_t.max(if self.open_flyout == OpenFlyout::StartMenu { 0.8 } else { 0.0 });
            self.dock_gpu.push_glow(
                s_cx - 24.0 * dpi,
                center_y - 20.0 * dpi,
                48.0 * dpi,
                42.0 * dpi,
                [0.22, 0.74, 0.97, glow_a],
            );
        }
        if self.dock_start_hover_t < 0.01 {
            if let Some(ref start_logo) = self.start_logo {
                let start_key = draw::hash_key("start_1x", &[start_logo.width() as u64]);
                let sw = start_logo.width() as f32;
                let sh = start_logo.height() as f32;
                self.dock_gpu
                    .push_crisp_pixmap(start_key, start_logo, s_cx - sw * 0.5, center_y - sh * 0.5, 1.0);
            }
        } else if let Some(ref start_logo_hi) = self.start_logo_hi {
            let s_sz = (icon_base * 0.78 * start_scale).round();
            let start_hi_key = draw::hash_key("start_hi", &[start_logo_hi.width() as u64]);
            self.dock_gpu.push_pixmap(
                start_hi_key,
                start_logo_hi,
                s_cx - s_sz * 0.5,
                center_y - s_sz * 0.5 - start_lift,
                s_sz,
                s_sz,
                1.0,
                0.0,
            );
        }

        let show_tip_ready = !self.dock_dragging
            && !self.dock_tooltip_suppressed
            && self.open_flyout == OpenFlyout::None
            && self.winlist_item_idx.is_none()
            && self.dock_hover_since.elapsed().as_millis() as u64 >= TOOLTIP_DELAY_MS;

        let mut tooltip: Option<(f32, String)> = None;
        if show_tip_ready && self.dock_hover_idx == Some(-1) {
            tooltip = Some((wx as f32 + s_cx, "开始".to_string()));
        }

        // 2. App Icons (non-dragged items shift smoothly to open the insertion slot while dragging)
        let apps_x0 = pad + pad_x + stride;
        let mut dragged_overlay: Option<(usize, f32)> = None;

        let visible = self.geom.visible_apps;
        for (idx, item) in self.items.iter().enumerate().skip(self.first_dock_app).take(visible) {
            if self.dock_dragging && idx == self.drag_from_idx {
                let lo = apps_x0 + slot_w * 0.5;
                let hi = apps_x0 + (visible.saturating_sub(1)) as f32 * stride + slot_w * 0.5;
                let clamped_x = clamp_drag_center_x(pad + self.drag_cursor_x, lo, hi);
                dragged_overlay = Some((idx, clamped_x));
                continue;
            }
            let visual_slot = if self.dock_dragging {
                if self.drag_from_idx < self.drag_target_idx && idx > self.drag_from_idx && idx <= self.drag_target_idx {
                    idx - 1
                } else if self.drag_from_idx > self.drag_target_idx && idx >= self.drag_target_idx && idx < self.drag_from_idx {
                    idx + 1
                } else {
                    idx
                }
            } else {
                idx
            };

            let slot = visual_slot.saturating_sub(self.first_dock_app);
            let ic_cx = (apps_x0 + slot as f32 * stride + slot_w * 0.5).round();
            let scale = 1.0 + (HOVER_MAX_SCALE - 1.0) * item.hover_t;
            let lift = HOVER_MAX_LIFT_DIP * dpi * item.hover_t;

            if item.hover_t > 0.02 {
                let gcol = if dark {
                    [1.0, 1.0, 1.0, 0.20 * item.hover_t]
                } else {
                    [1.0, 1.0, 1.0, 0.36 * item.hover_t]
                };
                self.dock_gpu
                    .push_glow(ic_cx - 22.0 * dpi, center_y - 18.0 * dpi, 44.0 * dpi, 40.0 * dpi, gcol);
            }
            if item.hover_t < 0.01 {
                if let Some(ref pm) = item.icon_crisp {
                    let iw = pm.width() as f32;
                    let ih = pm.height() as f32;
                    self.dock_gpu.push_crisp_pixmap(
                        item.icon_crisp_hash,
                        pm,
                        ic_cx - iw * 0.5,
                        center_y - ih * 0.5 - 1.0 * dpi,
                        1.0,
                    );
                }
            } else if let Some(pm) = item.icon_hi.as_ref().or(item.icon_crisp.as_ref()) {
                let sz = (icon_base * scale).round();
                self.dock_gpu.push_pixmap(
                    item.icon_hi_hash,
                    pm,
                    ic_cx - sz * 0.5,
                    center_y - sz * 0.5 - lift - 1.0 * dpi,
                    sz,
                    sz,
                    1.0,
                    0.0,
                );
            }

            // Running indicator: single pill for 1 window, dual-segment pill for 2+ windows
            if item.is_running() {
                let dot_h = (3.0 * dpi).max(2.5);
                let dot_y = pad + ph - dot_h - 3.5 * dpi;
                let active_col = [0.055, 0.647, 0.914, 0.96];
                let idle_col = if dark { [0.94, 0.96, 1.0, 0.68] } else { [0.12, 0.14, 0.19, 0.54] };
                if item.windows.len() >= 2 {
                    let main_w = 10.0 * dpi;
                    let sub_w = 4.0 * dpi;
                    let gap_d = 2.5 * dpi;
                    let total_d = main_w + gap_d + sub_w;
                    let x0 = ic_cx - total_d * 0.5;
                    self.dock_gpu.push_rrect(
                        x0,
                        dot_y,
                        main_w,
                        dot_h,
                        dot_h * 0.5,
                        if item.is_active() { active_col } else { idle_col },
                        0.0,
                        0.0,
                    );
                    self.dock_gpu.push_rrect(
                        x0 + main_w + gap_d,
                        dot_y,
                        sub_w,
                        dot_h,
                        dot_h * 0.5,
                        idle_col,
                        0.0,
                        0.0,
                    );
                } else {
                    let (dot_w, dot_col) = if item.is_active() {
                        (14.0 * dpi, active_col)
                    } else {
                        (5.0 * dpi, idle_col)
                    };
                    self.dock_gpu
                        .push_rrect(ic_cx - dot_w * 0.5, dot_y, dot_w, dot_h, dot_h * 0.5, dot_col, 0.0, 0.0);
                }
            }

            if show_tip_ready && self.dock_hover_idx == Some(idx as isize) && item.windows.len() < 2 {
                tooltip = Some((wx as f32 + ic_cx, item.name.clone()));
            }
        }

        let mut trash_cx = (apps_x0 + visible as f32 * stride + slot_w * 0.5).round();
        if visible < self.items.len() {
            let dot = (3.0 * dpi).min(slot_w / 7.0).max(1.0);
            let ink = if dark { 1.0 } else { 0.12 };
            let hovered = self.dock_hover_idx == Some(DOCK_IDX_MORE);
            let color = [ink, ink, ink, if hovered { 1.0 } else { 0.72 }];
            for i in -1..=1 {
                let left = trash_cx + i as f32 * dot * 2.0 - dot * 0.5;
                self.dock_gpu.push_rrect(left, center_y - dot * 0.5, dot, dot, dot * 0.5, color, 0.0, 0.0);
            }
            if show_tip_ready && hovered {
                let label = format!("切换应用 · {}–{} / {}", self.first_dock_app + 1, self.first_dock_app + visible, self.items.len());
                tooltip = Some((wx as f32 + trash_cx, label));
            }
            trash_cx += stride;
        }
        let trash_full_now = self.trash_items > 0;
        let trash_scale = 1.0 + (HOVER_MAX_SCALE - 1.0) * self.dock_trash_hover_t;
        let trash_lift = HOVER_MAX_LIFT_DIP * dpi * self.dock_trash_hover_t;
        if self.dock_trash_hover_t > 0.02 {
            let gcol = if dark {
                [1.0, 1.0, 1.0, 0.20 * self.dock_trash_hover_t]
            } else {
                [1.0, 1.0, 1.0, 0.36 * self.dock_trash_hover_t]
            };
            self.dock_gpu
                .push_glow(trash_cx - 22.0 * dpi, center_y - 18.0 * dpi, 44.0 * dpi, 40.0 * dpi, gcol);
        }
        if self.dock_trash_hover_t < 0.01 && self.trash_icon_px as f32 <= icon_base.round() {
            let pm = if trash_full_now { &self.trash_full } else { &self.trash_empty };
            if let Some(pm) = pm.as_ref() {
                let tkey = draw::hash_key("trash_1x", &[pm.width() as u64, trash_full_now as u64]);
                let iw = pm.width() as f32;
                let ih = pm.height() as f32;
                self.dock_gpu
                    .push_crisp_pixmap(tkey, pm, trash_cx - iw * 0.5, center_y - ih * 0.5 - 1.0 * dpi, 1.0);
            }
        } else {
            let pm = if trash_full_now { &self.trash_full_hi } else { &self.trash_empty_hi };
            if let Some(pm) = pm.as_ref() {
                let tkey = draw::hash_key("trash_hi", &[pm.width() as u64, trash_full_now as u64]);
                let sz = (icon_base * trash_scale).round();
                self.dock_gpu.push_pixmap(
                    tkey,
                    pm,
                    trash_cx - sz * 0.5,
                    center_y - sz * 0.5 - trash_lift - 1.0 * dpi,
                    sz,
                    sz,
                    1.0,
                    0.0,
                );
            }
        }
        if show_tip_ready && self.dock_hover_idx == Some(DOCK_IDX_TRASH) {
            tooltip = Some((
                wx as f32 + trash_cx,
                shell::format_recycle_tooltip(self.trash_items, self.trash_bytes),
            ));
        }

        // Draw currently dragged icon floating above the Dock
        if let Some((didx, dcx)) = dragged_overlay {
            if let Some(item) = self.items.get(didx) {
                let sz = (icon_base * 1.12).round();
                let lift = 4.0 * dpi;
                let gcol = [0.22, 0.74, 0.97, 0.28];
                self.dock_gpu
                    .push_glow(dcx - 24.0 * dpi, center_y - 20.0 * dpi, 48.0 * dpi, 44.0 * dpi, gcol);
                if let Some(pm) = item.icon_hi.as_ref().or(item.icon_crisp.as_ref()) {
                    self.dock_gpu.push_pixmap(
                        item.icon_hi_hash,
                        pm,
                        dcx - sz * 0.5,
                        center_y - sz * 0.5 - lift,
                        sz,
                        sz,
                        0.96,
                        0.0,
                    );
                }
            }
        }

        let _ = self.dock_gpu.present(&[plate], self.backdrop.as_ref());

        // 3. Delayed Hover Name Pill on its own dedicated GlassSurface (zero shadow clipping on any edge)
        self.update_dock_tooltip(tooltip);
    }

    // ------------------------------------------------------------------------
    // Render 2: Right-Corner Status Capsule (FIXED bottom-right original position)
    // ------------------------------------------------------------------------
    fn render_tray_capsule(&mut self) {
        let dpi = self.display.scale;
        let pad = (SHADOW_PAD_DIP * dpi).round();
        let tr = self.geom.tray_rect;
        let pw = (tr.right - tr.left) as f32;
        let ph = (tr.bottom - tr.top) as f32;
        let (ww, wh) = self.tray_gpu.size();
        let (wx, wy) = self.tray_gpu.origin();
        let dark = self.is_dark_glass();
        let ink = self.ink_rgb();
        let muted = self.muted_ink_rgb();

        let (bd_xform, has_bd) = match self.backdrop.as_ref() {
            Some(b) => (b.xform_for_window(wx, wy), 1.0),
            None => ([0.0, 0.0, 1.0, 1.0], 0.0),
        };
        let lens_pos = self
            .tray_cursor
            .map(|(cx, cy)| [pad + cx, pad + cy])
            .unwrap_or([pad + pw * 0.5, pad + ph * 0.5]);

        let plate = gpu::PlateParams {
            win_size: [ww as f32, wh as f32],
            plate_pos: [pad, pad],
            plate_size: [pw, ph],
            plate_radius: self.geom.plate_radius_px,
            dpi,
            tint_rgba: [0.0, 0.0, 0.0, 0.0],
            lens_pos,
            lens_power: self.tray_lens_power,
            plate_alpha: 1.0,
            bd_xform,
            has_backdrop: has_bd,
            dark_mode: if dark { 1.0 } else { 0.0 },
            frost_strength: 0.04,
            bevel_scale: 1.12,
            shadow_scale: 1.0,
            shadow_alpha: 1.0,
            _plate_pad: [0.0, 0.0],
        };

        self.tray_gpu.begin_frame();

        for &(zone, r) in &self.tray_zones {
            let active = (zone == TrayZone::Chevron && self.open_flyout == OpenFlyout::TrayOverflow)
                || (zone == TrayZone::Quick && self.open_flyout == OpenFlyout::QuickControl)
                || (zone == TrayZone::Clock && self.open_flyout == OpenFlyout::NotifyCalendar);
            let hovered = self.tray_hover_zone == Some(zone);
            if active || hovered {
                let col = if dark {
                    [1.0, 1.0, 1.0, if active { 0.22 } else { 0.14 }]
                } else {
                    [1.0, 1.0, 1.0, if active { 0.56 } else { 0.42 }]
                };
                self.tray_gpu.push_rrect(
                    pad + r.x,
                    pad + r.y,
                    r.w,
                    r.h,
                    12.0 * dpi,
                    col,
                    1.0,
                    if dark { 0.22 } else { 0.55 },
                );
            }
        }

        // 1. `^` Chevron
        let r_chev = self.tray_zones[0].1;
        let chev_glyph = if self.open_flyout != OpenFlyout::TrayOverflow { "\u{E70E}" } else { "\u{E70D}" };
        let chev_px = (11.5 * dpi).round() as u32;
        if let Some(mask) = self.text_cache.get_fluent_icon(chev_glyph, chev_px) {
            self.tray_gpu.push_text_ct(
                &mask,
                pad + r_chev.x + (r_chev.w - mask.w as f32) * 0.5,
                pad + r_chev.y + (r_chev.h - mask.h as f32) * 0.5,
                ink,
                1.0,
            );
        }

        // 2. `中` / `英` IME indicator
        let r_ime = self.tray_zones[1].1;
        let ime_px = (14.0 * dpi).round() as u32;
        if let Some(mask) = self.text_cache.get_or_rasterize(self.ime_state.label(), ime_px, 500) {
            self.tray_gpu.push_text_ct(
                &mask,
                pad + r_ime.x + (r_ime.w - mask.w as f32) * 0.5,
                pad + r_ime.y + (r_ime.h - mask.h as f32) * 0.5,
                ink,
                1.0,
            );
        }

        // 3. Wi-Fi + Volume + Charging Green Battery
        let r_q = self.tray_zones[2].1;
        let q_cy = pad + r_q.y + r_q.h * 0.5;
        let fluent_px = (14.5 * dpi).round() as u32;
        let wifi_glyph = if self.sys_state.wifi_connected { "\u{E701}" } else { "\u{F384}" };
        let vol_glyph = if self.sys_state.muted || self.sys_state.volume <= 0.01 {
            "\u{E74F}"
        } else if self.sys_state.volume < 0.34 {
            "\u{E993}"
        } else if self.sys_state.volume < 0.68 {
            "\u{E994}"
        } else {
            "\u{E995}"
        };
        let wifi_m = self.text_cache.get_fluent_icon(wifi_glyph, fluent_px);
        let vol_m = self.text_cache.get_fluent_icon(vol_glyph, fluent_px);
        let bat_w = (24.0 * dpi).round() as u32;
        let bat_h = (13.0 * dpi).round() as u32;
        let gap_q = (5.0 * dpi).round();
        let w_wifi = wifi_m.as_ref().map(|m| m.w as f32).unwrap_or(15.0 * dpi);
        let w_vol = vol_m.as_ref().map(|m| m.w as f32).unwrap_or(15.0 * dpi);
        let total_q = w_wifi + w_vol + bat_w as f32 + gap_q * 2.0;
        let mut qx = (pad + r_q.x + (r_q.w - total_q) * 0.5).round();

        if let Some(m) = wifi_m {
            let col = if self.sys_state.wifi_connected { ink } else { muted };
            self.tray_gpu.push_text_ct(&m, qx, q_cy - m.h as f32 * 0.5, col, 1.0);
        }
        qx += w_wifi + gap_q;

        if let Some(m) = vol_m {
            self.tray_gpu.push_text_ct(&m, qx, q_cy - m.h as f32 * 0.5, ink, 1.0);
        }
        qx += w_vol + gap_q;

        let bat_pct = self.sys_state.battery_pct.unwrap_or(100);
        let bat_key = draw::hash_key(
            "bat_v3",
            &[bat_w as u64, bat_h as u64, (bat_pct / 5) as u64, self.sys_state.charging as u64, dark as u64],
        );
        if !self.glyph_cache.contains_key(&bat_key) {
            if let Some(pm) = draw::battery_icon(bat_w, bat_h, bat_pct, self.sys_state.charging, ink) {
                self.glyph_cache.insert(bat_key, pm);
            }
        }
        if let Some(bat_pm) = self.glyph_cache.get(&bat_key) {
            self.tray_gpu
                .push_crisp_pixmap(bat_key, bat_pm, qx, q_cy - bat_h as f32 * 0.5, 1.0);
        }

        // 4. Clock & Date (strictly bottom-right)
        let r_clk = self.tray_zones[3].1;
        let right_edge = (pad + r_clk.x + r_clk.w - 4.0 * dpi).round();
        let time_px = (12.5 * dpi).round() as u32;
        let date_px = (11.5 * dpi).round() as u32;
        let t_mask = self.text_cache.get_or_rasterize(&self.clock_time, time_px, 600);
        let d_mask = self.text_cache.get_or_rasterize(&self.clock_date, date_px, 400);
        if let (Some(tm), Some(dm)) = (t_mask, d_mask) {
            let line_gap = (-dpi).round();
            let total_h = tm.h as f32 + dm.h as f32 + line_gap;
            let top_y = (pad + r_clk.y + (r_clk.h - total_h) * 0.5).round();
            self.tray_gpu.push_text_ct(&tm, right_edge - tm.w as f32, top_y, ink, 1.0);
            self.tray_gpu
                .push_text_ct(&dm, right_edge - dm.w as f32, top_y + tm.h as f32 + line_gap, muted, 1.0);
        }

        let _ = self.tray_gpu.present(&[plate], self.backdrop.as_ref());
    }

    // ------------------------------------------------------------------------
    // Render 3: Compact `^` Hidden Tray Overflow Flyout
    // ------------------------------------------------------------------------
    fn render_overflow_flyout(&mut self) {
        let dpi = self.display.scale;
        let pad = (SHADOW_PAD_DIP * dpi).round();
        let r = self.overflow_hit.rect;
        let pw = (r.right - r.left) as f32;
        let ph = (r.bottom - r.top) as f32;
        let (ww, wh) = self.overflow_gpu.size();
        let (wx, wy) = self.overflow_gpu.origin();
        let dark = self.flyout_is_dark();
        let muted = self.flyout_muted_ink_rgb();

        let (bd_xform, has_bd) = match self.active_flyout_backdrop() {
            Some(b) => (b.xform_for_window(wx, wy), 1.0),
            None => ([0.0, 0.0, 1.0, 1.0], 0.0),
        };
        let lens_pos = self
            .overflow_cursor
            .map(|(cx, cy)| [pad + cx, pad + cy])
            .unwrap_or([pad + pw * 0.5, pad + ph * 0.5]);

        let plate = gpu::PlateParams {
            win_size: [ww as f32, wh as f32],
            plate_pos: [pad, pad],
            plate_size: [pw, ph],
            plate_radius: 14.0 * dpi,
            dpi,
            tint_rgba: [0.0, 0.0, 0.0, 0.0],
            lens_pos,
            lens_power: if self.overflow_cursor.is_some() { 0.85 } else { 0.0 },
            plate_alpha: 1.0,
            bd_xform,
            has_backdrop: has_bd,
            dark_mode: if dark { 1.0 } else { 0.0 },
            frost_strength: 0.14,
            bevel_scale: 0.65,
            shadow_scale: 1.0,
            shadow_alpha: 1.0,
            _plate_pad: [0.0, 0.0],
        };

        self.overflow_gpu.begin_frame();
        self.overflow_cells.clear();
        self.overflow_pressed = None;

        let now = Instant::now();
        let mut visible_items: Vec<(usize, u64, Pixmap)> = Vec::new();
        let count_est = tray::with_icons(|icons| {
            icons.map(|v| v.iter().filter(|i| i.visible(now)).count()).unwrap_or(0)
        });
        let (_, _, cols, _) = overflow_grid_metrics(count_est);
        let pad_c = (8.0 * dpi).round();
        let cell = (34.0 * dpi).round();
        let gap_c = (4.0 * dpi).round();

        tray::with_icons(|icons| {
            if let Some(icons) = icons {
                for (raw_idx, ic) in icons.iter_mut().enumerate() {
                    if !ic.visible(now) {
                        continue;
                    }
                    let slot = visible_items.len();
                    let col = (slot % cols) as f32;
                    let row = (slot / cols) as f32;
                    let lx = pad_c + col * (cell + gap_c);
                    let ly = pad_c + row * (cell + gap_c);
                    ic.place = RECT {
                        left: r.left + lx as i32,
                        top: r.top + ly as i32,
                        right: r.left + (lx + cell) as i32,
                        bottom: r.top + (ly + cell) as i32,
                    };
                    if let Some(ref pm) = ic.image {
                        let key = draw::hash_key("tray_ic", &[ic.hwnd as u64, ic.uid as u64, ic.hicon as u64]);
                        visible_items.push((raw_idx, key, pm.clone()));
                    }
                }
            }
        });

        if visible_items.is_empty() {
            let empty_px = (12.0 * dpi).round() as u32;
            if let Some(mask) = self.text_cache.get_or_rasterize("无托盘图标", empty_px, 400) {
                self.overflow_gpu.push_text_ct(
                    &mask,
                    pad + (pw - mask.w as f32) * 0.5,
                    pad + (ph - mask.h as f32) * 0.5,
                    muted,
                    1.0,
                );
            }
        } else {
            let target_px = (16.0 * dpi).round().clamp(16.0, 48.0) as u32;
            let ic_sz = target_px as f32;
            for (slot, (raw_idx, key, pm)) in visible_items.iter().enumerate() {
                let col = (slot % cols) as f32;
                let row = (slot / cols) as f32;
                let lx = pad_c + col * (cell + gap_c);
                let ly = pad_c + row * (cell + gap_c);
                self.overflow_cells.push((*raw_idx, RectF { x: lx, y: ly, w: cell, h: cell }));
                if self.overflow_hover == Some(slot) {
                    let hcol = if dark { [1.0, 1.0, 1.0, 0.16] } else { [0.06, 0.08, 0.14, 0.10] };
                    self.overflow_gpu
                        .push_rrect(pad + lx, pad + ly, cell, cell, 9.0 * dpi, hcol, 1.0, if dark { 0.28 } else { 0.18 });
                }
                let crisp_key = draw::hash_key("tray_1x", &[*key, target_px as u64]);
                let crisp_pm: &Pixmap = if pm.width() == target_px && pm.height() == target_px {
                    pm
                } else {
                    self.glyph_cache
                        .entry(crisp_key)
                        .or_insert_with(|| draw::resize_lanczos3(pm, target_px, target_px).unwrap_or_else(|| pm.clone()))
                };
                self.overflow_gpu.push_crisp_pixmap(
                    crisp_key,
                    crisp_pm,
                    pad + lx + (cell - ic_sz) * 0.5,
                    pad + ly + (cell - ic_sz) * 0.5,
                    1.0,
                );
            }
        }
        if self.overflow_hover.is_some_and(|slot| slot >= self.overflow_cells.len()) {
            self.overflow_hover = None;
        }

        let bd = self.flyout_backdrop.as_ref().or(self.backdrop.as_ref());
        let _ = self.overflow_gpu.present(&[plate], bd);
    }

    // ------------------------------------------------------------------------
    // Render 4: Clean Headerless Quick Control Flyout
    // ------------------------------------------------------------------------
    fn render_quick_flyout(&mut self) {
        let dpi = self.display.scale;
        let pad = (SHADOW_PAD_DIP * dpi).round();
        let r = self.quick_hit.rect;
        let pw = (r.right - r.left) as f32;
        let ph = (r.bottom - r.top) as f32;
        let (ww, wh) = self.quick_gpu.size();
        let (wx, wy) = self.quick_gpu.origin();
        let dark = self.flyout_is_dark();
        let ink = self.flyout_ink_rgb();
        let muted = self.flyout_muted_ink_rgb();

        let (bd_xform, has_bd) = match self.active_flyout_backdrop() {
            Some(b) => (b.xform_for_window(wx, wy), 1.0),
            None => ([0.0, 0.0, 1.0, 1.0], 0.0),
        };
        let lens_pos = self
            .quick_cursor
            .map(|(cx, cy)| [pad + cx, pad + cy])
            .unwrap_or([pad + pw * 0.5, pad + ph * 0.5]);

        let plate = gpu::PlateParams {
            win_size: [ww as f32, wh as f32],
            plate_pos: [pad, pad],
            plate_size: [pw, ph],
            plate_radius: 18.0 * dpi,
            dpi,
            tint_rgba: [0.0, 0.0, 0.0, 0.0],
            lens_pos,
            lens_power: if self.quick_cursor.is_some() { 0.85 } else { 0.0 },
            plate_alpha: 1.0,
            bd_xform,
            has_backdrop: has_bd,
            dark_mode: if dark { 1.0 } else { 0.0 },
            frost_strength: 0.14,
            bevel_scale: 0.65,
            shadow_scale: 1.0,
            shadow_alpha: 1.0,
            _plate_pad: [0.0, 0.0],
        };

        self.quick_gpu.begin_frame();
        self.quick_sub_spots.clear();
        let px = 14.0 * dpi;
        let sep_col = if dark { [1.0, 1.0, 1.0, 0.14] } else { [0.09, 0.10, 0.14, 0.12] };

        match self.quick_page {
            QuickPage::Main => {
                let wifi_sub = if self.sys_state.wifi_connected {
                    truncate_chars(&self.sys_state.wifi_name, 10)
                } else if self.sys_state.wifi_on {
                    "未连接".to_string()
                } else {
                    "已关闭".to_string()
                };
                let bt_sub = if !self.sys_state.bt_available {
                    "不可用"
                } else if self.sys_state.bt_on {
                    "已开启"
                } else {
                    "已关闭"
                };
                let tiles = [
                    ("\u{E701}", "Wi-Fi", wifi_sub.as_str(), self.sys_state.wifi_on),
                    ("\u{E702}", "蓝牙", bt_sub, self.sys_state.bt_on),
                    ("\u{EC0A}", "节能模式", if self.sys_state.power_saver { "省电优先" } else { "平衡性能" }, self.sys_state.power_saver),
                    ("\u{E793}", "系统外观", if self.sys_state.dark_mode { "深色主题" } else { "浅色主题" }, self.sys_state.dark_mode),
                ];

                let tile_ic_px = (15.0 * dpi).round() as u32;
                for (i, (glyph, title, sub, active)) in tiles.iter().enumerate() {
                    let tr = self.quick_tile_rects[i];
                    let is_split = i < 2;
                    let left_hov = self.quick_hover_id == Some(i as u16);
                    let right_hov = is_split && self.quick_hover_id == Some(20 + i as u16);
                    let any_hov = left_hov || right_hov;
                    let bg = if *active {
                        if dark {
                            [0.18, 0.62, 0.96, if any_hov { 0.42 } else { 0.32 }]
                        } else {
                            [0.055, 0.647, 0.914, if any_hov { 0.28 } else { 0.20 }]
                        }
                    } else if dark {
                        [1.0, 1.0, 1.0, if any_hov { 0.16 } else { 0.09 }]
                    } else {
                        [0.06, 0.08, 0.14, if any_hov { 0.12 } else { 0.06 }]
                    };
                    let border_a = if *active { 0.45 } else if dark { 0.18 } else { 0.16 };
                    self.quick_gpu.push_rrect(pad + tr.x, pad + tr.y, tr.w, tr.h, 12.0 * dpi, bg, 1.0, border_a);

                    if is_split {
                        let sr = self.quick_split_rects[i];
                        if right_hov {
                            let rh_col = if dark { [1.0, 1.0, 1.0, 0.14] } else { [0.06, 0.08, 0.14, 0.10] };
                            self.quick_gpu.push_rrect(
                                pad + sr.x + 2.0 * dpi,
                                pad + sr.y + 3.0 * dpi,
                                sr.w - 4.0 * dpi,
                                sr.h - 6.0 * dpi,
                                8.0 * dpi,
                                rh_col,
                                0.0,
                                0.0,
                            );
                        }
                        if let Some(cm) = self.text_cache.get_fluent_icon("\u{E76C}", (10.5 * dpi).round() as u32) {
                            let ccol = if *active || right_hov { ink } else { muted };
                            self.quick_gpu.push_text_ct(
                                &cm,
                                pad + sr.x + (sr.w - cm.w as f32) * 0.5,
                                pad + sr.y + (sr.h - cm.h as f32) * 0.5,
                                ccol,
                                0.92,
                            );
                        }
                    }

                    if let Some(gm) = self.text_cache.get_fluent_icon(glyph, tile_ic_px) {
                        let gcol = if *active { ink } else { muted };
                        self.quick_gpu.push_text_ct(
                            &gm,
                            pad + tr.x + 10.0 * dpi,
                            pad + tr.y + (tr.h - gm.h as f32) * 0.5,
                            gcol,
                            1.0,
                        );
                    }

                    let tx = pad + tr.x + 31.0 * dpi;
                    if let Some(mask) = self.text_cache.get_or_rasterize(title, (12.0 * dpi).round() as u32, 600) {
                        self.quick_gpu.push_text_ct(&mask, tx, pad + tr.y + 9.0 * dpi, ink, 1.0);
                    }
                    if let Some(mask) = self.text_cache.get_or_rasterize(sub, (10.5 * dpi).round() as u32, 400) {
                        self.quick_gpu.push_text_ct(&mask, tx, pad + tr.y + 27.0 * dpi, muted, 1.0);
                    }
                }

                // Brightness Slider
                let br = self.quick_bright_rect;
                let q_ic_px = (15.5 * dpi).round() as u32;
                if let Some(m) = self.text_cache.get_fluent_icon("\u{E706}", q_ic_px) {
                    self.quick_gpu.push_text_ct(
                        &m,
                        pad + px + (22.0 * dpi - m.w as f32) * 0.5,
                        pad + br.y + (br.h - m.h as f32) * 0.5,
                        ink,
                        if self.sys_state.brightness.is_some() { 1.0 } else { 0.45 },
                    );
                }
                let b_pct = self.sys_state.brightness.unwrap_or(50) as f32 / 100.0;
                draw_glass_slider(
                    &mut self.quick_gpu,
                    pad + br.x,
                    pad + br.y,
                    br.w,
                    br.h,
                    b_pct,
                    dpi,
                    dark,
                    self.quick_hover_id == Some(11),
                    self.quick_drag == QuickDrag::Brightness,
                );
                let b_txt = self.sys_state.brightness.map(|b| format!("{b}%")).unwrap_or_else(|| "N/A".to_string());
                if let Some(mask) = self.text_cache.get_or_rasterize(&b_txt, (11.5 * dpi).round() as u32, 500) {
                    self.quick_gpu.push_text_ct(
                        &mask,
                        pad + pw - px - mask.w as f32,
                        pad + br.y + (br.h - mask.h as f32) * 0.5,
                        if self.quick_drag == QuickDrag::Brightness { ink } else { muted },
                        1.0,
                    );
                }

                // Volume Slider + Mute Button
                let vr = self.quick_vol_rect;
                let mr = self.quick_mute_rect;
                if self.quick_hover_id == Some(10) {
                    let hcol = if dark { [1.0, 1.0, 1.0, 0.14] } else { [0.06, 0.08, 0.14, 0.10] };
                    self.quick_gpu.push_rrect(pad + mr.x, pad + mr.y, mr.w, mr.h, 8.0 * dpi, hcol, 0.0, 0.0);
                }
                let vol_glyph = if self.sys_state.muted || self.sys_state.volume <= 0.01 {
                    "\u{E74F}"
                } else if self.sys_state.volume < 0.34 {
                    "\u{E993}"
                } else if self.sys_state.volume < 0.68 {
                    "\u{E994}"
                } else {
                    "\u{E995}"
                };
                if let Some(m) = self.text_cache.get_fluent_icon(vol_glyph, q_ic_px) {
                    self.quick_gpu.push_text_ct(
                        &m,
                        pad + mr.x + (mr.w - m.w as f32) * 0.5,
                        pad + mr.y + (mr.h - m.h as f32) * 0.5,
                        ink,
                        1.0,
                    );
                }
                let v_fill = if self.sys_state.muted { 0.0 } else { self.sys_state.volume };
                draw_glass_slider(
                    &mut self.quick_gpu,
                    pad + vr.x,
                    pad + vr.y,
                    vr.w,
                    vr.h,
                    v_fill,
                    dpi,
                    dark,
                    self.quick_hover_id == Some(12),
                    self.quick_drag == QuickDrag::Volume,
                );
                let v_pct = if self.sys_state.muted { 0 } else { (self.sys_state.volume * 100.0).round() as u32 };
                let v_txt = format!("{v_pct}%");
                if let Some(mask) = self.text_cache.get_or_rasterize(&v_txt, (11.5 * dpi).round() as u32, 500) {
                    self.quick_gpu.push_text_ct(
                        &mask,
                        pad + pw - px - mask.w as f32,
                        pad + vr.y + (vr.h - mask.h as f32) * 0.5,
                        if self.quick_drag == QuickDrag::Volume { ink } else { muted },
                        1.0,
                    );
                }

                // Bottom Battery Telemetry Footer (uses unified redesigned battery icon)
                let foot_y = ph - 36.0 * dpi;
                self.quick_gpu
                    .push_rrect(pad + px, pad + foot_y, pw - px * 2.0, 1.0, 0.5, sep_col, 0.0, 0.0);

                let fbat_pct = self.sys_state.battery_pct.unwrap_or(100);
                let fbat_w = (21.0 * dpi).round() as u32;
                let fbat_h = (11.5 * dpi).round().max(12.0) as u32;
                let fbat_key = draw::hash_key(
                    "qfoot_bat_v3",
                    &[fbat_w as u64, fbat_h as u64, (fbat_pct / 5) as u64, self.sys_state.charging as u64, dark as u64],
                );
                if !self.glyph_cache.contains_key(&fbat_key) {
                    if let Some(pm) = draw::battery_icon(fbat_w, fbat_h, fbat_pct, self.sys_state.charging, ink) {
                        self.glyph_cache.insert(fbat_key, pm);
                    }
                }
                let bat_label = match self.sys_state.battery_pct {
                    Some(p) if self.sys_state.charging => format!("{p}% · 正在充电"),
                    Some(p) => format!("{p}% · 电池供电"),
                    None => "外接电源".to_string(),
                };
                if let Some(mask) = self.text_cache.get_or_rasterize(&bat_label, (11.5 * dpi).round() as u32, 500) {
                    let row_cy = pad + foot_y + 18.0 * dpi;
                    if let Some(fbat_pm) = self.glyph_cache.get(&fbat_key) {
                        self.quick_gpu.push_crisp_pixmap(
                            fbat_key,
                            fbat_pm,
                            pad + px,
                            (row_cy - fbat_h as f32 * 0.5).round(),
                            1.0,
                        );
                    }
                    self.quick_gpu.push_text_ct(
                        &mask,
                        pad + px + fbat_w as f32 + (7.0 * dpi).round(),
                        (row_cy - mask.h as f32 * 0.5).round(),
                        muted,
                        1.0,
                    );
                }
            }
            QuickPage::Wifi | QuickPage::Bluetooth => {
                let is_wifi = self.quick_page == QuickPage::Wifi;
                let radio_on = if is_wifi { self.sys_state.wifi_on } else { self.sys_state.bt_on };
                let btn_bg = |hovered: bool, active: bool| -> [f32; 4] {
                    if active {
                        if dark {
                            [0.18, 0.62, 0.96, if hovered { 0.55 } else { 0.44 }]
                        } else {
                            [0.055, 0.647, 0.914, if hovered { 0.34 } else { 0.24 }]
                        }
                    } else if dark {
                        [1.0, 1.0, 1.0, if hovered { 0.16 } else { 0.08 }]
                    } else {
                        [0.06, 0.08, 0.14, if hovered { 0.12 } else { 0.055 }]
                    }
                };
                let btn_border = |active: bool| -> f32 {
                    if active { 0.42 } else if dark { 0.18 } else { 0.14 }
                };

                // Header bar: [← Title]          [↻] [Toggle]
                let hdr_h = (44.0 * dpi).round();
                let back_h = (28.0 * dpi).round();
                let hdr_title = if is_wifi { "Wi-Fi" } else { "蓝牙" };
                let title_m = self.text_cache.get_or_rasterize(hdr_title, (13.5 * dpi).round() as u32, 600);
                let back_w = (34.0 * dpi + title_m.as_ref().map(|m| m.w as f32).unwrap_or(40.0 * dpi)).round();
                let back_r = RectF {
                    x: px - 4.0 * dpi,
                    y: (hdr_h - back_h) * 0.5 + 2.0 * dpi,
                    w: back_w,
                    h: back_h,
                };
                self.quick_sub_spots.push((1, back_r));
                if self.quick_hover_id == Some(1) {
                    self.quick_gpu.push_rrect(
                        pad + back_r.x,
                        pad + back_r.y,
                        back_r.w,
                        back_r.h,
                        8.0 * dpi,
                        btn_bg(true, false),
                        1.0,
                        btn_border(false),
                    );
                }
                if let Some(bm) = self.text_cache.get_fluent_icon("\u{E72B}", (12.5 * dpi).round() as u32) {
                    self.quick_gpu.push_text_ct(
                        &bm,
                        pad + back_r.x + 8.0 * dpi,
                        pad + back_r.y + (back_r.h - bm.h as f32) * 0.5,
                        ink,
                        1.0,
                    );
                }
                if let Some(tm) = title_m {
                    self.quick_gpu.push_text_ct(
                        &tm,
                        pad + back_r.x + 26.0 * dpi,
                        pad + back_r.y + (back_r.h - tm.h as f32) * 0.5,
                        ink,
                        1.0,
                    );
                }

                // On/Off Fluent Pill Switch (ID 3)
                let sw_w = (40.0 * dpi).round();
                let sw_h = (20.0 * dpi).round();
                let sw_r = RectF {
                    x: pw - px - sw_w,
                    y: back_r.y + (back_r.h - sw_h) * 0.5,
                    w: sw_w,
                    h: sw_h,
                };
                self.quick_sub_spots.push((3, sw_r));
                let sw_bg = if radio_on {
                    if dark { [0.22, 0.72, 0.98, 0.92] } else { [0.00, 0.48, 0.86, 0.92] }
                } else if dark {
                    [1.0, 1.0, 1.0, if self.quick_hover_id == Some(3) { 0.24 } else { 0.16 }]
                } else {
                    [0.06, 0.08, 0.14, if self.quick_hover_id == Some(3) { 0.24 } else { 0.16 }]
                };
                self.quick_gpu.push_rrect(
                    pad + sw_r.x,
                    pad + sw_r.y,
                    sw_r.w,
                    sw_r.h,
                    sw_h * 0.5,
                    sw_bg,
                    1.0,
                    if radio_on { 0.25 } else { 0.18 },
                );
                let knob_d = (14.0 * dpi).round();
                let knob_x = if radio_on {
                    sw_r.x + sw_r.w - knob_d - 3.0 * dpi
                } else {
                    sw_r.x + 3.0 * dpi
                };
                self.quick_gpu.push_rrect(
                    pad + knob_x,
                    pad + sw_r.y + (sw_r.h - knob_d) * 0.5,
                    knob_d,
                    knob_d,
                    knob_d * 0.5,
                    [1.0, 1.0, 1.0, 0.98],
                    0.0,
                    0.0,
                );

                // Refresh button (ID 2)
                let ref_sz = (26.0 * dpi).round();
                let ref_r = RectF {
                    x: sw_r.x - (8.0 * dpi).round() - ref_sz,
                    y: back_r.y + (back_r.h - ref_sz) * 0.5,
                    w: ref_sz,
                    h: ref_sz,
                };
                self.quick_sub_spots.push((2, ref_r));
                let ref_spinning = if is_wifi {
                    self.quick_wifi_slot.lock().map(|g| g.0).unwrap_or(false)
                } else {
                    self.quick_bt_slot.lock().map(|g| g.0).unwrap_or(false)
                };
                if self.quick_hover_id == Some(2) || ref_spinning {
                    self.quick_gpu.push_rrect(
                        pad + ref_r.x,
                        pad + ref_r.y,
                        ref_r.w,
                        ref_r.h,
                        7.0 * dpi,
                        btn_bg(self.quick_hover_id == Some(2), ref_spinning),
                        1.0,
                        btn_border(ref_spinning),
                    );
                }
                if let Some(rm) = self.text_cache.get_fluent_icon("\u{E72C}", (12.0 * dpi).round() as u32) {
                    self.quick_gpu.push_text_ct(
                        &rm,
                        pad + ref_r.x + (ref_r.w - rm.w as f32) * 0.5,
                        pad + ref_r.y + (ref_r.h - rm.h as f32) * 0.5,
                        if self.quick_hover_id == Some(2) || ref_spinning { ink } else { muted },
                        1.0,
                    );
                }

                // Header divider
                let list_top = hdr_h + 4.0 * dpi;
                self.quick_gpu
                    .push_rrect(pad + px, pad + hdr_h, pw - px * 2.0, 1.0, 0.5, sep_col, 0.0, 0.0);

                let foot_h = (38.0 * dpi).round();
                let foot_y = ph - foot_h;
                let list_h = (foot_y - list_top - 4.0 * dpi).max(40.0);

                // Optional brief status message
                let active_msg = self
                    .quick_status_msg
                    .as_ref()
                    .filter(|(_, at)| at.elapsed() < Duration::from_secs(3))
                    .map(|(s, _)| s.clone());

                if !radio_on {
                    let off_msg = if is_wifi { "Wi-Fi 已关闭" } else { "蓝牙已关闭" };
                    if let Some(m) = self.text_cache.get_or_rasterize(off_msg, (12.0 * dpi).round() as u32, 400) {
                        self.quick_gpu.push_text_ct(
                            &m,
                            pad + (pw - m.w as f32) * 0.5,
                            pad + list_top + (list_h - m.h as f32) * 0.5,
                            muted,
                            0.85,
                        );
                    }
                } else if is_wifi {
                    let (loading, nets) = self
                        .quick_wifi_slot
                        .lock()
                        .map(|g| (g.0, g.1.clone()))
                        .unwrap_or((false, Vec::new()));
                    if nets.is_empty() {
                        let txt = if loading { "正在扫描附近 Wi-Fi 网络..." } else { "未扫描到可用网络" };
                        if let Some(m) = self.text_cache.get_or_rasterize(txt, (12.0 * dpi).round() as u32, 400) {
                            self.quick_gpu.push_text_ct(
                                &m,
                                pad + (pw - m.w as f32) * 0.5,
                                pad + list_top + (list_h - m.h as f32) * 0.5,
                                muted,
                                0.85,
                            );
                        }
                    } else {
                        let vis_max = 4usize;
                        let max_scroll = nets.len().saturating_sub(vis_max);
                        if self.quick_list_scroll > max_scroll {
                            self.quick_list_scroll = max_scroll;
                        }
                        let has_scroll = nets.len() > vis_max;
                        let row_w = pw - px * 2.0 - if has_scroll { 7.0 * dpi } else { 0.0 };
                        let row_h = (48.0 * dpi).round();
                        let row_gap = (4.0 * dpi).round();
                        let vis_n = (nets.len() - self.quick_list_scroll).min(vis_max);
                        for slot in 0..vis_n {
                            let net = &nets[self.quick_list_scroll + slot];
                            let ry = list_top + 4.0 * dpi + slot as f32 * (row_h + row_gap);
                            let rr = RectF { x: px, y: ry, w: row_w, h: row_h };
                            let row_id = 100 + slot as u16;
                            self.quick_sub_spots.push((row_id, rr));
                            let hov = self.quick_hover_id == Some(row_id);
                            self.quick_gpu.push_rrect(
                                pad + rr.x,
                                pad + rr.y,
                                rr.w,
                                rr.h,
                                10.0 * dpi,
                                btn_bg(hov, net.connected),
                                1.0,
                                btn_border(net.connected),
                            );

                            let wifi_glyph = if net.signal >= 75 {
                                "\u{E701}"
                            } else if net.signal >= 50 {
                                "\u{E874}"
                            } else if net.signal >= 25 {
                                "\u{E873}"
                            } else {
                                "\u{E872}"
                            };
                            if let Some(gm) = self.text_cache.get_fluent_icon(wifi_glyph, (15.0 * dpi).round() as u32) {
                                self.quick_gpu.push_text_ct(
                                    &gm,
                                    pad + rr.x + 11.0 * dpi,
                                    pad + rr.y + (rr.h - gm.h as f32) * 0.5,
                                    if net.connected { ink } else { muted },
                                    1.0,
                                );
                            }

                            let tx = pad + rr.x + 34.0 * dpi;
                            let ssid_lbl = truncate_visual(&net.ssid, 20);
                            if let Some(m) = self.text_cache.get_or_rasterize(
                                &ssid_lbl,
                                (12.0 * dpi).round() as u32,
                                if net.connected { 600 } else { 500 },
                            ) {
                                self.quick_gpu.push_text_ct(&m, tx, pad + rr.y + 8.0 * dpi, ink, 1.0);
                            }

                            let sub_lbl = if net.connected {
                                format!("已连接 · 信号 {}%", net.signal)
                            } else if net.has_profile {
                                format!("已保存 · 信号 {}%", net.signal)
                            } else if net.secured {
                                format!("加密 · 信号 {}%", net.signal)
                            } else {
                                format!("开放 · 信号 {}%", net.signal)
                            };
                            if let Some(m) = self.text_cache.get_or_rasterize(&sub_lbl, (10.5 * dpi).round() as u32, 400) {
                                self.quick_gpu.push_text_ct(&m, tx, pad + rr.y + 26.0 * dpi, muted, 0.95);
                            }

                            // Action badge on right
                            let act_txt = if net.connected {
                                "断开"
                            } else if net.has_profile {
                                "连接"
                            } else {
                                "设置"
                            };
                            let act_w = (44.0 * dpi).round();
                            let act_h = (22.0 * dpi).round();
                            let act_x = rr.x + rr.w - act_w - 8.0 * dpi;
                            let act_y = rr.y + (rr.h - act_h) * 0.5;
                            let act_bg = if net.connected {
                                if dark { [1.0, 1.0, 1.0, 0.16] } else { [1.0, 1.0, 1.0, 0.65] }
                            } else if hov {
                                if dark { [0.22, 0.68, 0.98, 0.50] } else { [0.00, 0.48, 0.86, 0.22] }
                            } else if dark {
                                [1.0, 1.0, 1.0, 0.10]
                            } else {
                                [0.06, 0.08, 0.14, 0.07]
                            };
                            self.quick_gpu
                                .push_rrect(pad + act_x, pad + act_y, act_w, act_h, 7.0 * dpi, act_bg, 0.0, 0.0);
                            if let Some(am) = self.text_cache.get_or_rasterize(act_txt, (10.5 * dpi).round() as u32, 500) {
                                self.quick_gpu.push_text_ct(
                                    &am,
                                    pad + act_x + (act_w - am.w as f32) * 0.5,
                                    pad + act_y + (act_h - am.h as f32) * 0.5,
                                    ink,
                                    1.0,
                                );
                            }
                        }

                        if has_scroll {
                            let track_x = pw - px - 3.0 * dpi;
                            let track_h = 4.0 * row_h + 3.0 * row_gap;
                            let thumb_h = (track_h * (vis_max as f32 / nets.len() as f32)).max(24.0 * dpi);
                            let frac = self.quick_list_scroll as f32 / max_scroll.max(1) as f32;
                            let thumb_y = list_top + 4.0 * dpi + (track_h - thumb_h) * frac;
                            let scol = if dark { [1.0, 1.0, 1.0, 0.30] } else { [0.10, 0.12, 0.18, 0.28] };
                            self.quick_gpu
                                .push_rrect(pad + track_x, pad + thumb_y, 3.0 * dpi, thumb_h, 1.5 * dpi, scol, 0.0, 0.0);
                        }
                    }
                } else {
                    // Bluetooth paired Classic + BLE devices
                    let (loading, devs) = self
                        .quick_bt_slot
                        .lock()
                        .map(|g| (g.0, g.1.clone()))
                        .unwrap_or((false, Vec::new()));
                    if devs.is_empty() {
                        let txt = if loading { "正在加载已配对蓝牙设备..." } else { "未发现已配对蓝牙设备" };
                        if let Some(m) = self.text_cache.get_or_rasterize(txt, (12.0 * dpi).round() as u32, 400) {
                            self.quick_gpu.push_text_ct(
                                &m,
                                pad + (pw - m.w as f32) * 0.5,
                                pad + list_top + (list_h - m.h as f32) * 0.5,
                                muted,
                                0.85,
                            );
                        }
                    } else {
                        let vis_max = 4usize;
                        let max_scroll = devs.len().saturating_sub(vis_max);
                        if self.quick_list_scroll > max_scroll {
                            self.quick_list_scroll = max_scroll;
                        }
                        let has_scroll = devs.len() > vis_max;
                        let row_w = pw - px * 2.0 - if has_scroll { 7.0 * dpi } else { 0.0 };
                        let row_h = (48.0 * dpi).round();
                        let row_gap = (4.0 * dpi).round();
                        let vis_n = (devs.len() - self.quick_list_scroll).min(vis_max);
                        for slot in 0..vis_n {
                            let dev = &devs[self.quick_list_scroll + slot];
                            let ry = list_top + 4.0 * dpi + slot as f32 * (row_h + row_gap);
                            let rr = RectF { x: px, y: ry, w: row_w, h: row_h };
                            let row_id = 100 + slot as u16;
                            self.quick_sub_spots.push((row_id, rr));
                            let hov = self.quick_hover_id == Some(row_id);
                            self.quick_gpu.push_rrect(
                                pad + rr.x,
                                pad + rr.y,
                                rr.w,
                                rr.h,
                                10.0 * dpi,
                                btn_bg(hov, dev.connected),
                                1.0,
                                btn_border(dev.connected),
                            );

                            let cat_glyph = match dev.category {
                                sysctl::BtCategory::Audio => "\u{E7F6}",
                                sysctl::BtCategory::Mouse => "\u{E962}",
                                sysctl::BtCategory::Keyboard => "\u{E765}",
                                sysctl::BtCategory::Phone => "\u{E8EA}",
                                sysctl::BtCategory::Other => "\u{E702}",
                            };
                            if let Some(gm) = self.text_cache.get_fluent_icon(cat_glyph, (15.0 * dpi).round() as u32) {
                                self.quick_gpu.push_text_ct(
                                    &gm,
                                    pad + rr.x + 11.0 * dpi,
                                    pad + rr.y + (rr.h - gm.h as f32) * 0.5,
                                    if dev.connected { ink } else { muted },
                                    1.0,
                                );
                            }

                            let tx = pad + rr.x + 34.0 * dpi;
                            let name_lbl = truncate_visual(&dev.name, 22);
                            if let Some(m) = self.text_cache.get_or_rasterize(
                                &name_lbl,
                                (12.0 * dpi).round() as u32,
                                if dev.connected { 600 } else { 500 },
                            ) {
                                self.quick_gpu.push_text_ct(&m, tx, pad + rr.y + 8.0 * dpi, ink, 1.0);
                            }

                            let mut sub_x = tx;
                            if dev.connected {
                                let dsz = (6.0 * dpi).round();
                                self.quick_gpu.push_rrect(
                                    sub_x,
                                    pad + rr.y + 30.0 * dpi,
                                    dsz,
                                    dsz,
                                    dsz * 0.5,
                                    [0.086, 0.639, 0.290, 1.0],
                                    0.0,
                                    0.0,
                                );
                                sub_x += dsz + 5.0 * dpi;
                            }
                            let sub_lbl = if dev.connected { "已连接" } else { "已配对" };
                            let sub_y = pad + rr.y + 26.0 * dpi;
                            let mut sub_cy = sub_y + 7.0 * dpi;
                            if let Some(m) = self.text_cache.get_or_rasterize(sub_lbl, (10.5 * dpi).round() as u32, 400) {
                                sub_cy = sub_y + m.h as f32 * 0.5;
                                self.quick_gpu.push_text_ct(&m, sub_x, sub_y, muted, 0.95);
                                sub_x += m.w as f32;
                            }
                            if dev.connected {
                                if let Some(bp) = dev.battery_pct {
                                    sub_x += (8.0 * dpi).round();
                                    let bw = (20.0 * dpi).round() as u32;
                                    let bh = (11.0 * dpi).round().max(12.0) as u32;
                                    let bkey = draw::hash_key("bt_bat_v3", &[bw as u64, bh as u64, bp as u64, dark as u64]);
                                    if let std::collections::hash_map::Entry::Vacant(e) = self.glyph_cache.entry(bkey) {
                                        if let Some(pm) = draw::bt_battery_icon(bw, bh, bp, dark) {
                                            e.insert(pm);
                                        }
                                    }
                                    if let Some(bpm) = self.glyph_cache.get(&bkey) {
                                        self.quick_gpu.push_crisp_pixmap(
                                            bkey,
                                            bpm,
                                            sub_x,
                                            (sub_cy - bh as f32 * 0.5).round(),
                                            1.0,
                                        );
                                    }
                                    sub_x += bw as f32 + (4.5 * dpi).round();
                                    let pct_lbl = format!("{bp}%");
                                    let pct_col = if bp <= 15 {
                                        [220, 48, 48]
                                    } else if bp <= 34 {
                                        [205, 125, 12]
                                    } else {
                                        ink
                                    };
                                    if let Some(bm) =
                                        self.text_cache.get_or_rasterize(&pct_lbl, (10.5 * dpi).round() as u32, 600)
                                    {
                                        self.quick_gpu.push_text_ct(
                                            &bm,
                                            sub_x,
                                            (sub_cy - bm.h as f32 * 0.5).round(),
                                            pct_col,
                                            0.96,
                                        );
                                    }
                                }
                            }

                            let act_w = (44.0 * dpi).round();
                            let act_h = (22.0 * dpi).round();
                            let act_x = rr.x + rr.w - act_w - 8.0 * dpi;
                            let act_y = rr.y + (rr.h - act_h) * 0.5;
                            let act_bg = if hov {
                                if dark { [0.22, 0.68, 0.98, 0.48] } else { [0.00, 0.48, 0.86, 0.20] }
                            } else if dark {
                                [1.0, 1.0, 1.0, 0.10]
                            } else {
                                [0.06, 0.08, 0.14, 0.07]
                            };
                            self.quick_gpu
                                .push_rrect(pad + act_x, pad + act_y, act_w, act_h, 7.0 * dpi, act_bg, 0.0, 0.0);
                            if let Some(am) = self.text_cache.get_or_rasterize("管理", (10.5 * dpi).round() as u32, 500) {
                                self.quick_gpu.push_text_ct(
                                    &am,
                                    pad + act_x + (act_w - am.w as f32) * 0.5,
                                    pad + act_y + (act_h - am.h as f32) * 0.5,
                                    ink,
                                    1.0,
                                );
                            }
                        }

                        if has_scroll {
                            let track_x = pw - px - 3.0 * dpi;
                            let track_h = 4.0 * row_h + 3.0 * row_gap;
                            let thumb_h = (track_h * (vis_max as f32 / devs.len() as f32)).max(24.0 * dpi);
                            let frac = self.quick_list_scroll as f32 / max_scroll.max(1) as f32;
                            let thumb_y = list_top + 4.0 * dpi + (track_h - thumb_h) * frac;
                            let scol = if dark { [1.0, 1.0, 1.0, 0.30] } else { [0.10, 0.12, 0.18, 0.28] };
                            self.quick_gpu
                                .push_rrect(pad + track_x, pad + thumb_y, 3.0 * dpi, thumb_h, 1.5 * dpi, scol, 0.0, 0.0);
                        }
                    }
                }

                // Footer: divider + "更多 Wi-Fi 设置" / "管理与添加蓝牙设备" (ID 4)
                self.quick_gpu
                    .push_rrect(pad + px, pad + foot_y, pw - px * 2.0, 1.0, 0.5, sep_col, 0.0, 0.0);
                let foot_r = RectF {
                    x: px - 4.0 * dpi,
                    y: foot_y + 4.0 * dpi,
                    w: pw - (px - 4.0 * dpi) * 2.0,
                    h: foot_h - 8.0 * dpi,
                };
                self.quick_sub_spots.push((4, foot_r));
                if self.quick_hover_id == Some(4) {
                    self.quick_gpu.push_rrect(
                        pad + foot_r.x,
                        pad + foot_r.y,
                        foot_r.w,
                        foot_r.h,
                        8.0 * dpi,
                        btn_bg(true, false),
                        0.0,
                        0.0,
                    );
                }
                let foot_txt = active_msg.unwrap_or_else(|| {
                    if is_wifi {
                        "更多 Wi-Fi 设置".to_string()
                    } else {
                        "添加设备与更多蓝牙设置".to_string()
                    }
                });
                if let Some(fm) = self.text_cache.get_or_rasterize(&foot_txt, (11.5 * dpi).round() as u32, 500) {
                    self.quick_gpu.push_text_ct(
                        &fm,
                        pad + px,
                        pad + foot_r.y + (foot_r.h - fm.h as f32) * 0.5,
                        if self.quick_hover_id == Some(4) { ink } else { muted },
                        1.0,
                    );
                }
                if let Some(cm) = self.text_cache.get_fluent_icon("\u{E76C}", (10.0 * dpi).round() as u32) {
                    self.quick_gpu.push_text_ct(
                        &cm,
                        pad + pw - px - cm.w as f32,
                        pad + foot_r.y + (foot_r.h - cm.h as f32) * 0.5,
                        muted,
                        0.9,
                    );
                }
            }
        }

        let bd = self.flyout_backdrop.as_ref().or(self.backdrop.as_ref());
        let _ = self.quick_gpu.present(&[plate], bd);
    }

    // ------------------------------------------------------------------------
    // Render 5: Compact 2-Column Crystal Liquid Glass Start Right-Click / Win+X Menu
    // ------------------------------------------------------------------------
    fn render_start_menu(&mut self) {
        let dpi = self.display.scale;
        let pad = (SHADOW_PAD_DIP * dpi).round();
        let r = self.startmenu_hit.rect;
        let pw = (r.right - r.left) as f32;
        let ph = (r.bottom - r.top) as f32;
        let (ww, wh) = self.startmenu_gpu.size();
        let (wx, wy) = self.startmenu_gpu.origin();
        let dark = self.flyout_is_dark();
        let ink = self.flyout_ink_rgb();
        let muted = self.flyout_muted_ink_rgb();

        let (bd_xform, has_bd) = match self.active_flyout_backdrop() {
            Some(b) => (b.xform_for_window(wx, wy), 1.0),
            None => ([0.0, 0.0, 1.0, 1.0], 0.0),
        };
        let lens_pos = self
            .startmenu_cursor
            .map(|(cx, cy)| [pad + cx, pad + cy])
            .unwrap_or([pad + pw * 0.5, pad + ph * 0.5]);

        let plate = gpu::PlateParams {
            win_size: [ww as f32, wh as f32],
            plate_pos: [pad, pad],
            plate_size: [pw, ph],
            plate_radius: 18.0 * dpi,
            dpi,
            tint_rgba: [0.0, 0.0, 0.0, 0.0],
            lens_pos,
            lens_power: if self.startmenu_cursor.is_some() { 0.85 } else { 0.0 },
            plate_alpha: 1.0,
            bd_xform,
            has_backdrop: has_bd,
            dark_mode: if dark { 1.0 } else { 0.0 },
            frost_strength: 0.14,
            bevel_scale: 0.65,
            shadow_scale: 1.0,
            shadow_alpha: 1.0,
            _plate_pad: [0.0, 0.0],
        };

        self.startmenu_gpu.begin_frame();

        let ic_px = (13.5 * dpi).round() as u32;
        let txt_px = (12.0 * dpi).round() as u32;
        let sub_px = (11.0 * dpi).round() as u32;
        let sep_col = if dark { [1.0, 1.0, 1.0, 0.14] } else { [0.08, 0.10, 0.16, 0.12] };
        let card_bg = |hovered: bool| -> [f32; 4] {
            if dark {
                [1.0, 1.0, 1.0, if hovered { 0.18 } else { 0.09 }]
            } else {
                [0.06, 0.08, 0.14, if hovered { 0.12 } else { 0.055 }]
            }
        };
        let card_border = if dark { 0.18 } else { 0.14 };

        let rows = self.startmenu_row_rects.clone();
        for (id, rr) in rows {
            let hovered = self.startmenu_hover == Some(id);
            if id < 8 {
                // 2x4 compact glass tool card
                self.startmenu_gpu
                    .push_rrect(pad + rr.x, pad + rr.y, rr.w, rr.h, 10.0 * dpi, card_bg(hovered), 1.0, card_border);
                let Some(&(glyph, label, _)) = START_MENU_ROWS.get(id as usize) else {
                    continue;
                };
                if let Some(gm) = self.text_cache.get_fluent_icon(glyph, ic_px) {
                    self.startmenu_gpu.push_text_ct(
                        &gm,
                        pad + rr.x + 10.0 * dpi,
                        pad + rr.y + (rr.h - gm.h as f32) * 0.5,
                        if hovered { ink } else { muted },
                        1.0,
                    );
                }
                if let Some(tm) = self.text_cache.get_or_rasterize(label, txt_px, 500) {
                    self.startmenu_gpu.push_text_ct(
                        &tm,
                        pad + rr.x + 30.0 * dpi,
                        pad + rr.y + (rr.h - tm.h as f32) * 0.5,
                        ink,
                        1.0,
                    );
                }
                if id == 7 {
                    let x0 = (10.0 * dpi).round();
                    self.startmenu_gpu.push_rrect(
                        pad + x0 + 4.0 * dpi,
                        pad + rr.y + rr.h + (6.0 * dpi).round(),
                        pw - x0 * 2.0 - 8.0 * dpi,
                        1.0,
                        0.5,
                        sep_col,
                        0.0,
                        0.0,
                    );
                }
            } else if (10..=13).contains(&id) {
                // 4 compact vertical power tiles: Lock, Sleep, Restart (2-click), Shutdown (2-click)
                let armed = (id == 12 && self.power_confirm == PowerConfirm::Restart)
                    || (id == 13 && self.power_confirm == PowerConfirm::Shutdown);
                let bg = if armed {
                    [0.86, 0.18, 0.22, if hovered { 0.88 } else { 0.76 }]
                } else {
                    card_bg(hovered)
                };
                self.startmenu_gpu.push_rrect(
                    pad + rr.x,
                    pad + rr.y,
                    rr.w,
                    rr.h,
                    11.0 * dpi,
                    bg,
                    1.0,
                    if armed { 0.55 } else { card_border },
                );
                let (glyph, lbl) = match id {
                    10 => ("\u{E72E}", "锁定"),
                    11 => ("\u{E708}", "睡眠"),
                    12 => ("\u{E777}", if armed { "确认重启" } else { "重启" }),
                    _ => ("\u{E7E8}", if armed { "确认关机" } else { "关机" }),
                };
                let danger = id == 13 && !armed;
                let col_g = if armed {
                    [255, 255, 255]
                } else if danger {
                    if dark { [248, 120, 124] } else { [204, 38, 46] }
                } else {
                    ink
                };
                let col_t = if armed {
                    [255, 255, 255]
                } else if danger {
                    col_g
                } else {
                    muted
                };
                if let Some(gm) = self.text_cache.get_fluent_icon(glyph, (14.0 * dpi).round() as u32) {
                    self.startmenu_gpu.push_text_ct(
                        &gm,
                        pad + rr.x + (rr.w - gm.w as f32) * 0.5,
                        pad + rr.y + 8.0 * dpi,
                        col_g,
                        1.0,
                    );
                }
                if let Some(tm) = self.text_cache.get_or_rasterize(lbl, sub_px, if armed { 600 } else { 500 }) {
                    self.startmenu_gpu.push_text_ct(
                        &tm,
                        pad + rr.x + (rr.w - tm.w as f32) * 0.5,
                        pad + rr.y + rr.h - tm.h as f32 - 6.0 * dpi,
                        col_t,
                        1.0,
                    );
                }
                if id == 13 {
                    let x0 = (10.0 * dpi).round();
                    self.startmenu_gpu.push_rrect(
                        pad + x0 + 4.0 * dpi,
                        pad + rr.y + rr.h + (6.0 * dpi).round(),
                        pw - x0 * 2.0 - 8.0 * dpi,
                        1.0,
                        0.5,
                        sep_col,
                        0.0,
                        0.0,
                    );
                }
            } else {
                // Bottom 2 side-by-side compact pills: 20 = resync taskbar, 21 = exit & restore
                let bg = if id == 21 && hovered {
                    [0.86, 0.20, 0.24, 0.26]
                } else {
                    card_bg(hovered)
                };
                self.startmenu_gpu
                    .push_rrect(pad + rr.x, pad + rr.y, rr.w, rr.h, 10.0 * dpi, bg, 1.0, card_border);
                let (glyph, label) = if id == 20 {
                    ("\u{E895}", "同步任务栏")
                } else {
                    ("\u{E7E8}", "退出并恢复")
                };
                let tcol = if id == 21 {
                    if dark { [248, 120, 124] } else { [204, 38, 46] }
                } else {
                    ink
                };
                if let Some(gm) = self.text_cache.get_fluent_icon(glyph, ic_px) {
                    self.startmenu_gpu.push_text_ct(
                        &gm,
                        pad + rr.x + 12.0 * dpi,
                        pad + rr.y + (rr.h - gm.h as f32) * 0.5,
                        if id == 21 { tcol } else { muted },
                        1.0,
                    );
                }
                if let Some(tm) = self.text_cache.get_or_rasterize(label, txt_px, 500) {
                    self.startmenu_gpu.push_text_ct(
                        &tm,
                        pad + rr.x + 32.0 * dpi,
                        pad + rr.y + (rr.h - tm.h as f32) * 0.5,
                        tcol,
                        1.0,
                    );
                }
            }
        }

        let bd = self.flyout_backdrop.as_ref().or(self.backdrop.as_ref());
        let _ = self.startmenu_gpu.present(&[plate], bd);
    }

    // ------------------------------------------------------------------------
    // Render 6: Multi-Window Hover Title List Popover
    // ------------------------------------------------------------------------
    fn render_winlist(&mut self) {
        let Some(idx) = self.winlist_item_idx else { return };
        let Some(item) = self.items.get(idx) else { return };
        let windows: Vec<WindowEntry> = item.windows.iter().take(8).cloned().collect();
        if windows.len() < 2 {
            return;
        }

        let dpi = self.display.scale;
        let pad = (SHADOW_PAD_DIP * dpi).round();
        let r = self.winlist_hit.rect;
        let pw = (r.right - r.left) as f32;
        let ph = (r.bottom - r.top) as f32;
        let (ww, wh) = self.winlist_gpu.size();
        let (wx, wy) = self.winlist_gpu.origin();
        let dark = self.flyout_is_dark();
        let ink = self.flyout_ink_rgb();
        let muted = self.flyout_muted_ink_rgb();

        let (bd_xform, has_bd) = match self.active_flyout_backdrop() {
            Some(b) => (b.xform_for_window(wx, wy), 1.0),
            None => ([0.0, 0.0, 1.0, 1.0], 0.0),
        };
        let lens_pos = self
            .winlist_cursor
            .map(|(cx, cy)| [pad + cx, pad + cy])
            .unwrap_or([pad + pw * 0.5, pad + ph * 0.5]);

        let plate = gpu::PlateParams {
            win_size: [ww as f32, wh as f32],
            plate_pos: [pad, pad],
            plate_size: [pw, ph],
            plate_radius: 14.0 * dpi,
            dpi,
            tint_rgba: [0.0, 0.0, 0.0, 0.0],
            lens_pos,
            lens_power: if self.winlist_cursor.is_some() { 0.80 } else { 0.0 },
            plate_alpha: 1.0,
            bd_xform,
            has_backdrop: has_bd,
            dark_mode: if dark { 1.0 } else { 0.0 },
            frost_strength: 0.14,
            bevel_scale: 0.65,
            shadow_scale: 1.0,
            shadow_alpha: 1.0,
            _plate_pad: [0.0, 0.0],
        };

        self.winlist_gpu.begin_frame();
        self.winlist_row_rects.clear();

        let pad_w = (8.0 * dpi).round();
        let row_h = (32.0 * dpi).round();
        let rw = pw - pad_w * 2.0;
        let close_sz = (22.0 * dpi).round();
        let txt_px = (12.0 * dpi).round() as u32;
        let x_px = (10.5 * dpi).round() as u32;

        for (i, w) in windows.iter().enumerate() {
            let ry = pad_w + i as f32 * row_h;
            let row_rect = RectF { x: pad_w, y: ry, w: rw, h: row_h };
            let close_rect = RectF {
                x: pad_w + rw - close_sz - 4.0 * dpi,
                y: ry + (row_h - close_sz) * 0.5,
                w: close_sz,
                h: close_sz,
            };
            self.winlist_row_rects.push((row_rect, close_rect, w.hwnd));

            if self.winlist_hover_row == Some(i) {
                let hcol = if dark { [1.0, 1.0, 1.0, 0.14] } else { [0.06, 0.08, 0.14, 0.09] };
                self.winlist_gpu
                    .push_rrect(pad + row_rect.x, pad + row_rect.y, row_rect.w, row_rect.h, 8.0 * dpi, hcol, 0.0, 0.0);
            }

            // Active indicator dot
            let dcol = if w.active {
                [0.055, 0.647, 0.914, 0.98]
            } else if dark {
                [1.0, 1.0, 1.0, 0.28]
            } else {
                [0.12, 0.14, 0.19, 0.28]
            };
            let dsz = (5.0 * dpi).round();
            self.winlist_gpu.push_rrect(
                pad + row_rect.x + 8.0 * dpi,
                pad + ry + (row_h - dsz) * 0.5,
                dsz,
                dsz,
                dsz * 0.5,
                dcol,
                0.0,
                0.0,
            );

            // Truncated window title
            let title = truncate_chars(&w.title, 22);
            if let Some(tm) = self.text_cache.get_or_rasterize(&title, txt_px, if w.active { 600 } else { 400 }) {
                self.winlist_gpu.push_text_ct(
                    &tm,
                    pad + row_rect.x + 20.0 * dpi,
                    pad + ry + (row_h - tm.h as f32) * 0.5,
                    if w.active { ink } else { muted },
                    1.0,
                );
            }

            // Close `×` button
            let close_hov = self.winlist_hover_close == Some(i);
            if close_hov {
                self.winlist_gpu.push_rrect(
                    pad + close_rect.x,
                    pad + close_rect.y,
                    close_rect.w,
                    close_rect.h,
                    6.0 * dpi,
                    [0.86, 0.20, 0.24, 0.78],
                    0.0,
                    0.0,
                );
            }
            if let Some(xm) = self.text_cache.get_fluent_icon("\u{E711}", x_px) {
                let xcol = if close_hov { [255, 255, 255] } else { muted };
                self.winlist_gpu.push_text_ct(
                    &xm,
                    pad + close_rect.x + (close_rect.w - xm.w as f32) * 0.5,
                    pad + close_rect.y + (close_rect.h - xm.h as f32) * 0.5,
                    xcol,
                    if close_hov || self.winlist_hover_row == Some(i) { 1.0 } else { 0.55 },
                );
            }
        }

        let bd = self.flyout_backdrop.as_ref().or(self.backdrop.as_ref());
        let _ = self.winlist_gpu.present(&[plate], bd);
    }

    // ------------------------------------------------------------------------
    // Render 7: Dual-Card Liquid Glass Notification Center + Lunar Calendar + Focus
    // ------------------------------------------------------------------------
    fn render_notify_calendar(&mut self) {
        let dpi = self.display.scale;
        let pad = (SHADOW_PAD_DIP * dpi).round();
        let (ww, wh) = self.notify_gpu.size();
        let (wx, wy) = self.notify_gpu.origin();
        let dark = self.flyout_is_dark();
        let ink = self.flyout_ink_rgb();
        let muted = self.flyout_muted_ink_rgb();

        let (bd_xform, has_bd) = match self.active_flyout_backdrop() {
            Some(b) => (b.xform_for_window(wx, wy), 1.0),
            None => ([0.0, 0.0, 1.0, 1.0], 0.0),
        };

        let top_r = self.notify_card_top;
        let bot_r = self.notify_card_bot;
        let in_top = self.notify_cursor.is_some_and(|(cx, cy)| top_r.contains(cx, cy));
        let in_bot = self.notify_cursor.is_some_and(|(cx, cy)| bot_r.contains(cx, cy));

        let top_lens = self
            .notify_cursor
            .filter(|_| in_top)
            .map(|(cx, cy)| [pad + cx, pad + cy])
            .unwrap_or([pad + top_r.x + top_r.w * 0.5, pad + top_r.y + top_r.h * 0.5]);
        let bot_lens = self
            .notify_cursor
            .filter(|_| in_bot)
            .map(|(cx, cy)| [pad + cx, pad + cy])
            .unwrap_or([pad + bot_r.x + bot_r.w * 0.5, pad + bot_r.y + bot_r.h * 0.5]);

        let plate_top = gpu::PlateParams {
            win_size: [ww as f32, wh as f32],
            plate_pos: [pad + top_r.x, pad + top_r.y],
            plate_size: [top_r.w, top_r.h],
            plate_radius: 18.0 * dpi,
            dpi,
            tint_rgba: [0.0, 0.0, 0.0, 0.0],
            lens_pos: top_lens,
            lens_power: if in_top { 0.80 } else { 0.0 },
            plate_alpha: 1.0,
            bd_xform,
            has_backdrop: has_bd,
            dark_mode: if dark { 1.0 } else { 0.0 },
            frost_strength: 0.14,
            bevel_scale: 0.65,
            shadow_scale: 1.0,
            shadow_alpha: 1.0,
            _plate_pad: [0.0, 0.0],
        };
        let plate_bot = gpu::PlateParams {
            win_size: [ww as f32, wh as f32],
            plate_pos: [pad + bot_r.x, pad + bot_r.y],
            plate_size: [bot_r.w, bot_r.h],
            plate_radius: 18.0 * dpi,
            dpi,
            tint_rgba: [0.0, 0.0, 0.0, 0.0],
            lens_pos: bot_lens,
            lens_power: if in_bot { 0.80 } else { 0.0 },
            plate_alpha: 1.0,
            bd_xform,
            has_backdrop: has_bd,
            dark_mode: if dark { 1.0 } else { 0.0 },
            frost_strength: 0.14,
            bevel_scale: 0.65,
            shadow_scale: 1.0,
            shadow_alpha: 1.0,
            _plate_pad: [0.0, 0.0],
        };

        self.notify_gpu.begin_frame();
        self.notify_hit_spots.clear();

        let px = (12.0 * dpi).round();
        let sep_col = if dark { [1.0, 1.0, 1.0, 0.14] } else { [0.09, 0.10, 0.14, 0.12] };
        let accent = [0.055, 0.647, 0.914, 0.95];
        let btn_bg = |hovered: bool, active: bool| -> [f32; 4] {
            if active {
                if dark {
                    [0.18, 0.62, 0.96, if hovered { 0.56 } else { 0.44 }]
                } else {
                    [0.055, 0.647, 0.914, if hovered { 0.34 } else { 0.24 }]
                }
            } else if dark {
                [1.0, 1.0, 1.0, if hovered { 0.18 } else { 0.09 }]
            } else {
                [0.06, 0.08, 0.14, if hovered { 0.12 } else { 0.055 }]
            }
        };
        let btn_border = |active: bool| -> f32 {
            if active { 0.45 } else if dark { 0.18 } else { 0.15 }
        };

        // ====================================================================
        // TOP CARD: Notifications Header + Toast List
        // ====================================================================
        let tx0 = top_r.x;
        let ty0 = top_r.y;
        let tw = top_r.w;

        let hdr_title = if self.notices.is_empty() {
            "通知".to_string()
        } else {
            format!("通知 ({})", self.notices.len())
        };
        if let Some(m) = self.text_cache.get_or_rasterize(&hdr_title, (12.5 * dpi).round() as u32, 600) {
            self.notify_gpu.push_text_ct(
                &m,
                pad + tx0 + px,
                pad + ty0 + (9.0 * dpi).round() + ((22.0 * dpi - m.h as f32) * 0.5).round(),
                ink,
                1.0,
            );
        }

        // "全部清除" button (ID 2)
        let clr_w = (62.0 * dpi).round();
        let clr_h = (23.0 * dpi).round();
        let clr_r = RectF {
            x: tx0 + tw - px - clr_w,
            y: ty0 + (9.0 * dpi).round(),
            w: clr_w,
            h: clr_h,
        };
        self.notify_hit_spots.push((2, clr_r));
        let clr_hov = self.notify_hover_id == Some(2) && !self.notices.is_empty();
        self.notify_gpu.push_rrect(
            pad + clr_r.x,
            pad + clr_r.y,
            clr_r.w,
            clr_r.h,
            7.0 * dpi,
            btn_bg(clr_hov, false),
            1.0,
            btn_border(false),
        );
        if let Some(m) = self.text_cache.get_or_rasterize("全部清除", (10.5 * dpi).round() as u32, 500) {
            let alpha = if self.notices.is_empty() { 0.45 } else { 1.0 };
            self.notify_gpu.push_text_ct(
                &m,
                pad + clr_r.x + (clr_r.w - m.w as f32) * 0.5,
                pad + clr_r.y + (clr_r.h - m.h as f32) * 0.5,
                if self.notices.is_empty() { muted } else { ink },
                alpha,
            );
        }

        // DND toggle button (ID 1)
        let dnd_sz = (23.0 * dpi).round();
        let dnd_r = RectF {
            x: clr_r.x - (5.0 * dpi).round() - dnd_sz,
            y: clr_r.y,
            w: dnd_sz,
            h: dnd_sz,
        };
        self.notify_hit_spots.push((1, dnd_r));
        let dnd_hov = self.notify_hover_id == Some(1);
        self.notify_gpu.push_rrect(
            pad + dnd_r.x,
            pad + dnd_r.y,
            dnd_r.w,
            dnd_r.h,
            7.0 * dpi,
            btn_bg(dnd_hov, self.dnd_enabled),
            1.0,
            btn_border(self.dnd_enabled),
        );
        let dnd_glyph = if self.dnd_enabled { "\u{E708}" } else { "\u{EA8F}" };
        if let Some(gm) = self.text_cache.get_fluent_icon(dnd_glyph, (12.0 * dpi).round() as u32) {
            self.notify_gpu.push_text_ct(
                &gm,
                pad + dnd_r.x + (dnd_r.w - gm.w as f32) * 0.5,
                pad + dnd_r.y + (dnd_r.h - gm.h as f32) * 0.5,
                if self.dnd_enabled { ink } else { muted },
                1.0,
            );
        }

        if self.notices.is_empty() {
            if let Some(m) = self.text_cache.get_or_rasterize("没有新通知", (11.5 * dpi).round() as u32, 400) {
                self.notify_gpu.push_text_ct(
                    &m,
                    pad + tx0 + (tw - m.w as f32) * 0.5,
                    pad + ty0 + (38.0 * dpi).round() + ((top_r.h - 42.0 * dpi - m.h as f32) * 0.5).max(0.0),
                    muted,
                    0.85,
                );
            }
        } else {
            let max_scroll = self.notices.len().saturating_sub(3);
            if self.notice_scroll > max_scroll {
                self.notice_scroll = max_scroll;
            }
            let has_scroll = self.notices.len() > 3;
            let card_w = tw - px * 2.0 - if has_scroll { 6.0 * dpi } else { 0.0 };
            let card_h = (66.0 * dpi).round();
            let card_gap = (5.0 * dpi).round();
            let list_y0 = ty0 + (40.0 * dpi).round();
            let close_sz = (18.0 * dpi).round();

            let visible_count = (self.notices.len() - self.notice_scroll).min(3);
            for slot in 0..visible_count {
                let nidx = self.notice_scroll + slot;
                let Some(item) = self.notices.get(nidx).cloned() else {
                    break;
                };
                let cy = list_y0 + slot as f32 * (card_h + card_gap);
                let cr = RectF { x: tx0 + px, y: cy, w: card_w, h: card_h };
                let close_r = RectF {
                    x: cr.x + cr.w - close_sz - (5.0 * dpi).round(),
                    y: cr.y + (5.0 * dpi).round(),
                    w: close_sz,
                    h: close_sz,
                };
                let card_id = 100 + slot as u16;
                let close_id = 200 + slot as u16;
                self.notify_hit_spots.push((card_id, cr));
                self.notify_hit_spots.push((close_id, close_r));

                let card_hov = self.notify_hover_id == Some(card_id) || self.notify_hover_id == Some(close_id);
                let close_hov = self.notify_hover_id == Some(close_id);
                let cbg = if dark {
                    [1.0, 1.0, 1.0, if card_hov { 0.14 } else { 0.08 }]
                } else {
                    [0.06, 0.08, 0.14, if card_hov { 0.10 } else { 0.05 }]
                };
                self.notify_gpu.push_rrect(
                    pad + cr.x,
                    pad + cr.y,
                    cr.w,
                    cr.h,
                    10.0 * dpi,
                    cbg,
                    1.0,
                    if dark { 0.16 } else { 0.14 },
                );

                // Meta line: App icon + App name · HH:MM
                let icon_px = (14.0 * dpi).round() as u32;
                let mut meta_x = pad + cr.x + (9.0 * dpi).round();
                if let Some(app_target) = notice_launch_target(&item.aumid) {
                    if let Some(ic_pm) = self.cached_real_icon(&app_target, icon_px) {
                        let ic_key = draw::hash_key("notic", &[str_hash(&app_target), icon_px as u64]);
                        self.notify_gpu.push_crisp_pixmap(
                            ic_key,
                            &ic_pm,
                            meta_x,
                            pad + cr.y + (6.0 * dpi).round(),
                            1.0,
                        );
                        meta_x += icon_px as f32 + (5.0 * dpi).round();
                    }
                }
                let meta = if item.time_label.is_empty() {
                    truncate_visual(&item.app_name, 20)
                } else {
                    format!("{} · {}", truncate_visual(&item.app_name, 14), item.time_label)
                };
                if let Some(m) = self.text_cache.get_or_rasterize(&meta, (10.5 * dpi).round() as u32, 500) {
                    self.notify_gpu
                        .push_text_ct(&m, meta_x, pad + cr.y + (6.0 * dpi).round(), muted, 0.95);
                }

                // Dismiss `×` button
                if close_hov {
                    self.notify_gpu.push_rrect(
                        pad + close_r.x,
                        pad + close_r.y,
                        close_r.w,
                        close_r.h,
                        5.0 * dpi,
                        [0.86, 0.20, 0.24, 0.78],
                        0.0,
                        0.0,
                    );
                }
                if let Some(xm) = self.text_cache.get_fluent_icon("\u{E711}", (9.0 * dpi).round() as u32) {
                    let xcol = if close_hov { [255, 255, 255] } else { muted };
                    self.notify_gpu.push_text_ct(
                        &xm,
                        pad + close_r.x + (close_r.w - xm.w as f32) * 0.5,
                        pad + close_r.y + (close_r.h - xm.h as f32) * 0.5,
                        xcol,
                        if card_hov { 1.0 } else { 0.55 },
                    );
                }

                // Title
                let title_str = truncate_visual(&item.title, 30);
                if let Some(m) = self.text_cache.get_or_rasterize(&title_str, (11.5 * dpi).round() as u32, 600) {
                    self.notify_gpu
                        .push_text_ct(&m, pad + cr.x + (9.0 * dpi).round(), pad + cr.y + (23.0 * dpi).round(), ink, 1.0);
                }

                // Body
                if !item.body.is_empty() {
                    let body_str = truncate_visual(&item.body, 36);
                    if let Some(m) = self.text_cache.get_or_rasterize(&body_str, (10.5 * dpi).round() as u32, 400) {
                        self.notify_gpu.push_text_ct(
                            &m,
                            pad + cr.x + (9.0 * dpi).round(),
                            pad + cr.y + (42.0 * dpi).round(),
                            muted,
                            0.95,
                        );
                    }
                }
            }

            // Thin scrollbar thumb when > 3 notifications
            if has_scroll {
                let track_x = tx0 + tw - px - 3.0 * dpi;
                let track_h = 3.0 * card_h + 2.0 * card_gap;
                let thumb_h = (track_h * (3.0 / self.notices.len() as f32)).max(24.0 * dpi);
                let frac = self.notice_scroll as f32 / max_scroll.max(1) as f32;
                let thumb_y = list_y0 + (track_h - thumb_h) * frac;
                let scol = if dark { [1.0, 1.0, 1.0, 0.30] } else { [0.10, 0.12, 0.18, 0.28] };
                self.notify_gpu
                    .push_rrect(pad + track_x, pad + thumb_y, 3.0 * dpi, thumb_h, 1.5 * dpi, scol, 0.0, 0.0);
            }
        }

        // ====================================================================
        // BOTTOM CARD: Compact Gregorian + Lunar Header, Month Grid, Focus Bar
        // ====================================================================
        let bx0 = bot_r.x;
        let by0 = bot_r.y;
        let bw = bot_r.w;
        let st: SYSTEMTIME = unsafe { GetLocalTime() };
        let today_y = st.wYear as i32;
        let today_m = st.wMonth as u32;
        let today_d = st.wDay as u32;

        let date_hdr = format!("{}月{}日，{}", today_m, today_d, notify_cal::weekday_zh(st.wDayOfWeek));
        if let Some(m) = self.text_cache.get_or_rasterize(&date_hdr, (12.5 * dpi).round() as u32, 600) {
            self.notify_gpu
                .push_text_ct(&m, pad + bx0 + px, pad + by0 + (7.0 * dpi).round(), ink, 1.0);
        }
        let lunar = notify_cal::lunar_label(today_y, today_m, today_d);
        if let Some(m) = self.text_cache.get_or_rasterize(&lunar, (10.5 * dpi).round() as u32, 400) {
            self.notify_gpu
                .push_text_ct(&m, pad + bx0 + px, pad + by0 + (24.0 * dpi).round(), muted, 0.95);
        }

        // Expand/collapse calendar chevron button (ID 3)
        let ch_sz = (24.0 * dpi).round();
        let ch_r = RectF {
            x: bx0 + bw - px - ch_sz,
            y: by0 + (10.0 * dpi).round(),
            w: ch_sz,
            h: ch_sz,
        };
        self.notify_hit_spots.push((3, ch_r));
        self.notify_gpu.push_rrect(
            pad + ch_r.x,
            pad + ch_r.y,
            ch_r.w,
            ch_r.h,
            7.0 * dpi,
            btn_bg(self.notify_hover_id == Some(3), false),
            1.0,
            btn_border(false),
        );
        let cal_chev = if self.cal_expanded { "\u{E70D}" } else { "\u{E70E}" };
        if let Some(gm) = self.text_cache.get_fluent_icon(cal_chev, (10.5 * dpi).round() as u32) {
            self.notify_gpu.push_text_ct(
                &gm,
                pad + ch_r.x + (ch_r.w - gm.w as f32) * 0.5,
                pad + ch_r.y + (ch_r.h - gm.h as f32) * 0.5,
                ink,
                1.0,
            );
        }

        let mut footer_y = by0 + (44.0 * dpi).round();
        self.notify_gpu
            .push_rrect(pad + bx0 + px, pad + footer_y, bw - px * 2.0, 1.0, 0.5, sep_col, 0.0, 0.0);

        // Optional Compact Expanded Month Calendar Grid
        if self.cal_expanded {
            let nav_y = footer_y + (4.0 * dpi).round();
            let nav_h = (22.0 * dpi).round();
            let ym_lbl = format!("{}年{}月", self.cal_view_year, self.cal_view_month);
            if let Some(m) = self.text_cache.get_or_rasterize(&ym_lbl, (11.5 * dpi).round() as u32, 600) {
                self.notify_gpu.push_text_ct(
                    &m,
                    pad + bx0 + px,
                    pad + nav_y + (nav_h - m.h as f32) * 0.5,
                    ink,
                    1.0,
                );
            }

            // Month nav buttons: Prev (4), Today (5), Next (6)
            let nb_sz = (20.0 * dpi).round();
            let next_r = RectF {
                x: bx0 + bw - px - nb_sz,
                y: nav_y + (nav_h - nb_sz) * 0.5,
                w: nb_sz,
                h: nb_sz,
            };
            let today_w = (36.0 * dpi).round();
            let today_r = RectF {
                x: next_r.x - (4.0 * dpi).round() - today_w,
                y: next_r.y,
                w: today_w,
                h: nb_sz,
            };
            let prev_r = RectF {
                x: today_r.x - (4.0 * dpi).round() - nb_sz,
                y: next_r.y,
                w: nb_sz,
                h: nb_sz,
            };
            self.notify_hit_spots.push((4, prev_r));
            self.notify_hit_spots.push((5, today_r));
            self.notify_hit_spots.push((6, next_r));

            for &(id, rr, glyph) in &[(4u16, prev_r, "\u{E76B}"), (6u16, next_r, "\u{E76C}")] {
                self.notify_gpu.push_rrect(
                    pad + rr.x,
                    pad + rr.y,
                    rr.w,
                    rr.h,
                    6.0 * dpi,
                    btn_bg(self.notify_hover_id == Some(id), false),
                    1.0,
                    btn_border(false),
                );
                if let Some(gm) = self.text_cache.get_fluent_icon(glyph, (9.5 * dpi).round() as u32) {
                    self.notify_gpu.push_text_ct(
                        &gm,
                        pad + rr.x + (rr.w - gm.w as f32) * 0.5,
                        pad + rr.y + (rr.h - gm.h as f32) * 0.5,
                        ink,
                        1.0,
                    );
                }
            }
            self.notify_gpu.push_rrect(
                pad + today_r.x,
                pad + today_r.y,
                today_r.w,
                today_r.h,
                6.0 * dpi,
                btn_bg(self.notify_hover_id == Some(5), false),
                1.0,
                btn_border(false),
            );
            if let Some(tm) = self.text_cache.get_or_rasterize("今天", (10.0 * dpi).round() as u32, 500) {
                self.notify_gpu.push_text_ct(
                    &tm,
                    pad + today_r.x + (today_r.w - tm.w as f32) * 0.5,
                    pad + today_r.y + (today_r.h - tm.h as f32) * 0.5,
                    ink,
                    1.0,
                );
            }

            // Weekday header row
            let grid_x0 = bx0 + px;
            let grid_w = bw - px * 2.0;
            let col_w = grid_w / 7.0;
            let wk_y = nav_y + nav_h + (3.0 * dpi).round();
            let wk_h = (16.0 * dpi).round();
            let wk_px = (10.0 * dpi).round() as u32;
            for (c, lbl) in ["一", "二", "三", "四", "五", "六", "日"].iter().enumerate() {
                if let Some(m) = self.text_cache.get_or_rasterize(lbl, wk_px, 500) {
                    let cx = grid_x0 + c as f32 * col_w + (col_w - m.w as f32) * 0.5;
                    self.notify_gpu
                        .push_text_ct(&m, pad + cx, pad + wk_y + (wk_h - m.h as f32) * 0.5, muted, 0.9);
                }
            }

            // 6x7 day cells
            let cells = notify_cal::build_month_grid(self.cal_view_year, self.cal_view_month, today_y, today_m, today_d);
            let cells_y0 = wk_y + wk_h;
            let row_h = (20.0 * dpi).round();
            let day_px = (10.5 * dpi).round() as u32;
            let pill_d = (19.0 * dpi).round();
            for (idx, cell) in cells.iter().enumerate() {
                let col = (idx % 7) as f32;
                let row = (idx / 7) as f32;
                let cx = grid_x0 + col * col_w;
                let cy = cells_y0 + row * row_h;
                if cell.is_today {
                    self.notify_gpu.push_rrect(
                        pad + cx + (col_w - pill_d) * 0.5,
                        pad + cy + (row_h - pill_d) * 0.5,
                        pill_d,
                        pill_d,
                        pill_d * 0.5,
                        accent,
                        0.0,
                        0.0,
                    );
                }
                let d_str = cell.day.to_string();
                let weight = if cell.is_today { 600 } else { 400 };
                if let Some(m) = self.text_cache.get_or_rasterize(&d_str, day_px, weight) {
                    let (col_rgb, alpha) = if cell.is_today {
                        ([255, 255, 255], 1.0)
                    } else if cell.in_month {
                        (ink, 1.0)
                    } else {
                        (muted, 0.42)
                    };
                    self.notify_gpu.push_text_ct(
                        &m,
                        pad + cx + (col_w - m.w as f32) * 0.5,
                        pad + cy + (row_h - m.h as f32) * 0.5,
                        col_rgb,
                        alpha,
                    );
                }
            }

            footer_y = by0 + bot_r.h - (38.0 * dpi).round();
            self.notify_gpu
                .push_rrect(pad + bx0 + px, pad + footer_y, bw - px * 2.0, 1.0, 0.5, sep_col, 0.0, 0.0);
        }

        // ====================================================================
        // COMPACT FOCUS SESSION FOOTER BAR
        // ====================================================================
        let foot_h = (38.0 * dpi).round();
        let ctrl_h = (24.0 * dpi).round();
        let ctrl_y = footer_y + (foot_h - ctrl_h) * 0.5;

        if !self.focus_timer.running {
            let step_sz = (22.0 * dpi).round();
            let minus_r = RectF {
                x: bx0 + px,
                y: footer_y + (foot_h - step_sz) * 0.5,
                w: step_sz,
                h: step_sz,
            };
            let lbl_w = (58.0 * dpi).round();
            let plus_r = RectF {
                x: minus_r.x + step_sz + lbl_w,
                y: minus_r.y,
                w: step_sz,
                h: step_sz,
            };
            let start_w = (84.0 * dpi).round();
            let start_r = RectF {
                x: bx0 + bw - px - start_w,
                y: ctrl_y,
                w: start_w,
                h: ctrl_h,
            };
            self.notify_hit_spots.push((7, minus_r));
            self.notify_hit_spots.push((8, plus_r));
            self.notify_hit_spots.push((9, start_r));

            for &(id, rr, glyph) in &[(7u16, minus_r, "\u{E738}"), (8u16, plus_r, "\u{E710}")] {
                self.notify_gpu.push_rrect(
                    pad + rr.x,
                    pad + rr.y,
                    rr.w,
                    rr.h,
                    6.0 * dpi,
                    btn_bg(self.notify_hover_id == Some(id), false),
                    1.0,
                    btn_border(false),
                );
                if let Some(gm) = self.text_cache.get_fluent_icon(glyph, (10.0 * dpi).round() as u32) {
                    self.notify_gpu.push_text_ct(
                        &gm,
                        pad + rr.x + (rr.w - gm.w as f32) * 0.5,
                        pad + rr.y + (rr.h - gm.h as f32) * 0.5,
                        ink,
                        1.0,
                    );
                }
            }

            let min_lbl = format!("{} 分钟", self.focus_timer.minutes);
            if let Some(m) = self.text_cache.get_or_rasterize(&min_lbl, (11.0 * dpi).round() as u32, 600) {
                self.notify_gpu.push_text_ct(
                    &m,
                    pad + minus_r.x + step_sz + (lbl_w - m.w as f32) * 0.5,
                    pad + footer_y + (foot_h - m.h as f32) * 0.5,
                    ink,
                    1.0,
                );
            }

            // "▶ 开始专注" button
            self.notify_gpu.push_rrect(
                pad + start_r.x,
                pad + start_r.y,
                start_r.w,
                start_r.h,
                7.0 * dpi,
                btn_bg(self.notify_hover_id == Some(9), true),
                1.0,
                btn_border(true),
            );
            let play_m = self.text_cache.get_fluent_icon("\u{E768}", (9.5 * dpi).round() as u32);
            let txt_m = self.text_cache.get_or_rasterize("开始专注", (11.0 * dpi).round() as u32, 500);
            if let (Some(pm), Some(tm)) = (play_m, txt_m) {
                let g = (4.0 * dpi).round();
                let tot = pm.w as f32 + g + tm.w as f32;
                let sx = pad + start_r.x + (start_r.w - tot) * 0.5;
                self.notify_gpu
                    .push_text_ct(&pm, sx, pad + start_r.y + (start_r.h - pm.h as f32) * 0.5, ink, 1.0);
                self.notify_gpu
                    .push_text_ct(&tm, sx + pm.w as f32 + g, pad + start_r.y + (start_r.h - tm.h as f32) * 0.5, ink, 1.0);
            }
        } else {
            // Running Focus Countdown + Thin Progress Track
            let prog = self.focus_timer.progress();
            let bar_w = bw - px * 2.0;
            let bar_h = (3.0 * dpi).round();
            self.notify_gpu.push_rrect(
                pad + bx0 + px,
                pad + footer_y + (2.0 * dpi).round(),
                (bar_w * prog).max(bar_h),
                bar_h,
                bar_h * 0.5,
                accent,
                0.0,
                0.0,
            );

            let dot_sz = (7.0 * dpi).round();
            let dot_c = if self.focus_timer.paused {
                [0.95, 0.65, 0.12, 1.0]
            } else {
                [0.086, 0.639, 0.290, 1.0]
            };
            self.notify_gpu.push_rrect(
                pad + bx0 + px,
                pad + footer_y + (foot_h - dot_sz) * 0.5,
                dot_sz,
                dot_sz,
                dot_sz * 0.5,
                dot_c,
                0.0,
                0.0,
            );

            let rem = self.focus_timer.remaining_label();
            let mut cur_x = pad + bx0 + px + dot_sz + (7.0 * dpi).round();
            if let Some(m) = self.text_cache.get_or_rasterize(&rem, (14.0 * dpi).round() as u32, 600) {
                self.notify_gpu
                    .push_text_ct(&m, cur_x, pad + footer_y + (foot_h - m.h as f32) * 0.5, ink, 1.0);
                cur_x += m.w as f32 + (7.0 * dpi).round();
            }
            let st_lbl = if self.focus_timer.paused { "已暂停" } else { "专注中" };
            if let Some(m) = self.text_cache.get_or_rasterize(st_lbl, (11.0 * dpi).round() as u32, 400) {
                self.notify_gpu
                    .push_text_ct(&m, cur_x, pad + footer_y + (foot_h - m.h as f32) * 0.5, muted, 0.95);
            }

            let stop_w = (50.0 * dpi).round();
            let pause_w = (54.0 * dpi).round();
            let stop_r = RectF {
                x: bx0 + bw - px - stop_w,
                y: ctrl_y,
                w: stop_w,
                h: ctrl_h,
            };
            let pause_r = RectF {
                x: stop_r.x - (6.0 * dpi).round() - pause_w,
                y: ctrl_y,
                w: pause_w,
                h: ctrl_h,
            };
            self.notify_hit_spots.push((9, pause_r));
            self.notify_hit_spots.push((10, stop_r));

            self.notify_gpu.push_rrect(
                pad + pause_r.x,
                pad + pause_r.y,
                pause_r.w,
                pause_r.h,
                8.0 * dpi,
                btn_bg(self.notify_hover_id == Some(9), !self.focus_timer.paused),
                1.0,
                btn_border(!self.focus_timer.paused),
            );
            let p_lbl = if self.focus_timer.paused { "继续" } else { "暂停" };
            if let Some(m) = self.text_cache.get_or_rasterize(p_lbl, (11.5 * dpi).round() as u32, 500) {
                self.notify_gpu.push_text_ct(
                    &m,
                    pad + pause_r.x + (pause_r.w - m.w as f32) * 0.5,
                    pad + pause_r.y + (pause_r.h - m.h as f32) * 0.5,
                    ink,
                    1.0,
                );
            }

            let stop_hov = self.notify_hover_id == Some(10);
            let stop_bg = if stop_hov {
                [0.86, 0.22, 0.24, 0.34]
            } else {
                btn_bg(false, false)
            };
            self.notify_gpu.push_rrect(
                pad + stop_r.x,
                pad + stop_r.y,
                stop_r.w,
                stop_r.h,
                8.0 * dpi,
                stop_bg,
                1.0,
                btn_border(false),
            );
            if let Some(m) = self.text_cache.get_or_rasterize("结束", (11.5 * dpi).round() as u32, 500) {
                self.notify_gpu.push_text_ct(
                    &m,
                    pad + stop_r.x + (stop_r.w - m.w as f32) * 0.5,
                    pad + stop_r.y + (stop_r.h - m.h as f32) * 0.5,
                    ink,
                    1.0,
                );
            }
        }

        let bd = self.flyout_backdrop.as_ref().or(self.backdrop.as_ref());
        let _ = self.notify_gpu.present(&[plate_top, plate_bot], bd);
    }

    fn refresh_trash_state(&mut self) {
        let (items, bytes) = shell::query_recycle_bin();
        if items != self.trash_items || bytes != self.trash_bytes {
            self.trash_items = items;
            self.trash_bytes = bytes;
            self.dock_dirty = true;
        }
    }

    // ------------------------------------------------------------------------
    // Mouse, Drag-Reorder & Drop-Pin Handlers
    // ------------------------------------------------------------------------
    fn dock_hit_index(&self, lx: f32) -> isize {
        let hit = dock_hit_index_for_geom(&self.geom, self.display.scale, self.items.len(), lx);
        if hit < 0 { hit } else { hit + self.first_dock_app as isize }
    }

    fn change_dock_page(&mut self, forward: bool) {
        let visible = self.geom.visible_apps;
        if visible >= self.items.len() || self.dock_pressed_idx.is_some() {
            return;
        }
        self.close_winlist();
        self.hide_dock_tooltip();
        let last = self.items.len() - visible;
        self.first_dock_app = match (forward, self.first_dock_app) {
            (true, start) if start == last => 0,
            (true, start) => (start + visible).min(last),
            (false, 0) => last,
            (false, start) => start.saturating_sub(visible),
        };
        self.dock_hover_idx = self.dock_cursor.map(|(x, _)| self.dock_hit_index(x));
        self.dock_hover_since = Instant::now();
        self.dock_dirty = true;
        self.ensure_anim_timer();
    }

    fn dock_app_insert_index(&self, lx: f32) -> usize {
        if self.items.is_empty() {
            return 0;
        }
        let dpi = self.display.scale;
        let apps_x0 = (self.geom.pad_x_dip + self.geom.slot_dip + self.geom.gap_dip) * dpi;
        let stride = (self.geom.slot_dip + self.geom.gap_dip) * dpi;
        let raw = ((lx - apps_x0) / stride).floor() as isize;
        self.first_dock_app + raw.clamp(0, self.geom.visible_apps as isize - 1) as usize
    }

    fn on_dock_mouse_move(&mut self, x: f32, y: f32) {
        if !self.dock_tracking && !self.dock_dragging {
            track_mouse_leave(self.dock_hit.hwnd);
            self.dock_tracking = true;
        }
        self.dock_cursor = Some((x, y));

        // Check if user is dragging an app icon to reorder (never drag when <= 1 item)
        if let Some(pidx) = self.dock_pressed_idx {
            if self.items.len() > 1 && pidx >= 0 && (pidx as usize) < self.items.len() {
                if !self.dock_dragging && (x - self.dock_press_x).abs() >= DRAG_THRESHOLD_DIP * self.display.scale {
                    self.dock_dragging = true;
                    self.drag_from_idx = pidx as usize;
                    self.drag_target_idx = pidx as usize;
                    self.drag_cursor_x = x;
                    self.close_winlist();
                    self.close_flyout();
                }
                if self.dock_dragging {
                    self.drag_cursor_x = x;
                    self.drag_target_idx = self.dock_app_insert_index(x);
                    self.dock_dirty = true;
                    self.render_dirty(false);
                    return;
                }
            }
        }

        let idx = Some(self.dock_hit_index(x));
        if idx != self.dock_hover_idx {
            self.dock_hover_idx = idx;
            self.dock_hover_since = Instant::now();
            self.dock_tooltip_suppressed = false;
            if let Some(widx) = self.winlist_item_idx {
                if idx != Some(widx as isize) {
                    self.close_winlist();
                }
            }
        }
        self.dock_dirty = true;
        self.ensure_anim_timer();
    }

    fn on_dock_mouse_leave(&mut self) {
        if self.dock_dragging {
            return;
        }
        self.dock_tracking = false;
        self.dock_cursor = None;
        // If mouse moved straight up into the open window-list popover, keep winlist open
        let mut pt = POINT::default();
        if self.winlist_item_idx.is_some() && unsafe { GetCursorPos(&mut pt) }.is_ok() {
            let wr = self.winlist_hit.rect;
            if pt.x >= wr.left - 8 && pt.x <= wr.right + 8 && pt.y >= wr.top - 8 && pt.y <= self.dock_hit.rect.top + 4 {
                self.dock_dirty = true;
                self.ensure_anim_timer();
                return;
            }
        }
        self.dock_hover_idx = None;
        self.dock_tooltip_suppressed = false;
        self.close_winlist();
        self.dock_dirty = true;
        self.ensure_anim_timer();
    }

    fn on_dock_left_down(&mut self, x: f32) {
        self.dock_pressed_idx = Some(self.dock_hit_index(x));
        self.dock_press_x = x;
        self.dock_dragging = false;
        unsafe {
            SetCapture(self.dock_hit.hwnd);
        }
    }

    fn on_dock_capture_lost(&mut self) {
        let was_active = self.dock_dragging || self.dock_pressed_idx.is_some();
        self.dock_pressed_idx = None;
        self.dock_dragging = false;
        self.dock_tracking = false;
        self.enforce_cursor_leave_guard();
        if was_active {
            self.dock_dirty = true;
            self.render_dirty(false);
        }
    }

    fn on_dock_left_up(&mut self, x: f32, y: f32) {
        let pressed = self.dock_pressed_idx.take();
        let was_dragging = self.dock_dragging;
        self.dock_dragging = false;
        unsafe {
            let _ = ReleaseCapture();
        }
        // ReleaseCapture cancels Win32 TrackMouseEvent: immediately reset tracking & verify cursor position!
        self.dock_tracking = false;
        self.dock_tooltip_suppressed = true;

        if was_dragging {
            let from = self.drag_from_idx;
            let to = self.drag_target_idx;
            if from < self.items.len() && to < self.items.len() {
                // Dragging an unpinned running app automatically pins it at the new position
                if let Some(it) = self.items.get_mut(from) {
                    it.pinned = true;
                }
                reorder_vec(&mut self.items, from, to);
                self.persist_pinned_order();
            }
            self.enforce_cursor_leave_guard();
            self.dock_dirty = true;
            self.render_dirty(true);
            return;
        }

        let dh = (self.dock_hit.rect.bottom - self.dock_hit.rect.top) as f32;
        let dw = (self.dock_hit.rect.right - self.dock_hit.rect.left) as f32;
        if y < -12.0 || y > dh + 12.0 || x < -12.0 || x > dw + 12.0 {
            self.enforce_cursor_leave_guard();
            return;
        }

        self.close_flyout();
        self.close_winlist();
        let target_idx = pressed.unwrap_or_else(|| self.dock_hit_index(x));
        match target_idx {
            DOCK_IDX_START => shell::open_native_start_menu(),
            DOCK_IDX_TRASH => launch_macexplorer_recycle_bin(),
            DOCK_IDX_MORE => self.change_dock_page(true),
            i => {
                if let Some(it) = usize::try_from(i).ok().and_then(|idx| self.items.get(idx)) {
                    if it.windows.len() >= 2 {
                        if let Some(h) = pick_cycle_window(&it.windows) {
                            shell::focus_window_reliable(h);
                        }
                    } else if let Some(h) = it.primary_hwnd() {
                        shell::focus_or_toggle_minimize(h);
                    } else {
                        launch_dock_target(&it.target);
                    }
                }
            }
        }

        // Immediately check if cursor has already left or re-arm hover guard so nothing can ever stick
        self.enforce_cursor_leave_guard();
        self.dock_dirty = true;
        self.ensure_anim_timer();
    }

    fn persist_pinned_order(&mut self) {
        self.cfg.pinned = self
            .items
            .iter()
            .filter(|it| it.pinned)
            .map(|it| it.target.clone())
            .collect();
        self.cfg.save();
    }

    fn on_dock_drop_files(&mut self, hdrop: HDROP) {
        let mut pt = POINT::default();
        let has_pt = unsafe { DragQueryPoint(hdrop, &mut pt).as_bool() };
        let count = unsafe { DragQueryFileW(hdrop, u32::MAX, None) };
        let mut dropped_paths = Vec::with_capacity((count as usize).min(4096));
        for i in 0..count {
            let len = unsafe { DragQueryFileW(hdrop, i, None) };
            if len == 0 {
                continue;
            }
            let mut buf = vec![0u16; len as usize + 1];
            let got = unsafe { DragQueryFileW(hdrop, i, Some(&mut buf)) };
            if got == 0 {
                continue;
            }
            dropped_paths.push(String::from_utf16_lossy(&buf[..got as usize]));
        }
        unsafe {
            DragFinish(hdrop);
        }
        if dropped_paths.is_empty() {
            return;
        }

        // Dropped directly onto the rightmost Recycle Bin icon -> move files/folders to Recycle Bin.
        if has_pt && self.dock_hit_index(pt.x as f32) == DOCK_IDX_TRASH {
            if let Err(message) = shell::move_paths_to_recycle_bin(self.ctrl_hwnd, &dropped_paths) {
                takeover::show_error_dialog("回收站", &message);
            }
            // A partial transfer can still have changed the item count.
            self.refresh_trash_state();
            self.render_dirty(false);
            return;
        }

        let mut added = Vec::new();
        for path in dropped_paths {
            if !config::is_safe_pinned_target(&path) {
                continue;
            }
            let lower = path.to_ascii_lowercase();
            if !(lower.ends_with(".exe") || lower.ends_with(".lnk")) {
                continue;
            }
            if lower.ends_with(".lnk") && shell::has_unsafe_shortcut_reference(&path) {
                continue;
            }
            let target = if lower.ends_with(".lnk") {
                shell::normalize_shortcut_target(&path)
            } else {
                path
            };
            if !config::is_safe_pinned_target(&target) {
                continue;
            }
            let id = shell::resolve_target_identity(&target);
            if !self.cfg.pinned.iter().any(|p| shell::resolve_target_identity(p).key == id.key) {
                added.push(target);
            }
        }
        if added.is_empty() {
            return;
        }
        let insert_at = if has_pt {
            self.dock_app_insert_index(pt.x as f32).min(self.cfg.pinned.len())
        } else {
            self.cfg.pinned.len()
        };
        for (offset, target) in added.into_iter().enumerate() {
            self.cfg.pinned.insert(insert_at + offset, target);
        }
        self.cfg.save();
        self.refresh_dock_items();
        self.render_dirty(true);
    }

    fn on_dock_right_click(&mut self, x: f32) {
        self.close_winlist();
        let idx = Some(self.dock_hit_index(x));
        // Right-click on Start button -> open matching Liquid Glass Start Menu!
        if idx == Some(DOCK_IDX_START) {
            self.toggle_flyout(OpenFlyout::StartMenu);
            return;
        }

        self.close_flyout();
        if idx == Some(DOCK_IDX_TRASH) {
            self.refresh_trash_state();
        }
        let mut pt = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut pt);
            let Ok(menu) = CreatePopupMenu() else { return };
            if idx == Some(DOCK_IDX_TRASH) {
                let _ = AppendMenuW(menu, MF_STRING, CMD_TRASH_OPEN as usize, w!("打开回收站"));
                let empty_flags = MF_STRING | if self.trash_items > 0 { MF_UNCHECKED } else { MF_GRAYED };
                let _ = AppendMenuW(menu, empty_flags, CMD_TRASH_EMPTY as usize, w!("清空回收站"));
                let _ = AppendMenuW(menu, MF_STRING, CMD_TRASH_NATIVE as usize, w!("打开原生回收站"));
                let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
            } else if let Some(it) = idx.and_then(|i| usize::try_from(i).ok()).and_then(|i| self.items.get(i)) {
                let _ = AppendMenuW(menu, MF_STRING, CMD_LAUNCH_NEW as usize, w!("打开新窗口"));
                let pin_lbl = if it.pinned { w!("从 Dock 取消固定") } else { w!("固定到 Dock") };
                let _ = AppendMenuW(menu, MF_STRING, CMD_TOGGLE_PIN as usize, pin_lbl);
                if it.is_running() {
                    let close_lbl = if it.windows.len() > 1 {
                        w!("关闭所有窗口")
                    } else {
                        w!("关闭窗口")
                    };
                    let _ = AppendMenuW(menu, MF_STRING, CMD_CLOSE_WIN as usize, close_lbl);
                }
                let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
            }
            let _ = AppendMenuW(menu, MF_STRING, CMD_RESYNC_TASKBAR as usize, w!("重新同步 Win11 任务栏固定项"));
            let _ = AppendMenuW(menu, MF_STRING, CMD_REFRESH as usize, w!("刷新壁纸与图标"));
            takeover::append_takeover_submenu(menu);
            let auto_flags = MF_STRING | if config::is_autostart_enabled() { MF_CHECKED } else { MF_UNCHECKED };
            let _ = AppendMenuW(menu, auto_flags, CMD_TOGGLE_AUTOSTART as usize, w!("开机自动启动"));
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
            let _ = AppendMenuW(menu, MF_STRING, CMD_EXIT_RESTORE as usize, w!("退出并恢复原生任务栏"));

            let _ = windows::Win32::UI::WindowsAndMessaging::SetForegroundWindow(self.ctrl_hwnd);
            let cmd = TrackPopupMenu(
                menu,
                TPM_RETURNCMD | TPM_NONOTIFY | TPM_LEFTALIGN | TPM_BOTTOMALIGN,
                pt.x,
                pt.y,
                0,
                self.ctrl_hwnd,
                None,
            )
            .0 as u32;
            let _ = DestroyMenu(menu);

            match cmd {
                CMD_LAUNCH_NEW => {
                    if let Some(it) = idx.and_then(|i| usize::try_from(i).ok()).and_then(|i| self.items.get(i)) {
                        launch_dock_target(&it.target);
                    }
                }
                CMD_TOGGLE_PIN => {
                    if let Some(it) = idx.and_then(|i| usize::try_from(i).ok()).and_then(|i| self.items.get(i)) {
                        let key = it.key.clone();
                        let target = it.target.clone();
                        let was_pinned = it.pinned;
                        if was_pinned {
                            self.cfg.pinned.retain(|p| shell::app_identity_key(p) != key);
                        } else {
                            self.cfg.pinned.push(target);
                        }
                        self.cfg.save();
                        self.refresh_dock_items();
                        self.render_dirty(true);
                    }
                }
                CMD_CLOSE_WIN => {
                    if let Some(it) = idx.and_then(|i| usize::try_from(i).ok()).and_then(|i| self.items.get(i)) {
                        let hwnds: Vec<HWND> = it.windows.iter().map(|w| w.hwnd).collect();
                        for h in hwnds {
                            shell::close_window(h);
                        }
                    }
                }
                CMD_TRASH_OPEN => launch_macexplorer_recycle_bin(),
                CMD_TRASH_EMPTY => {
                    spawn_empty_recycle_bin();
                    self.last_trash_poll = past_instant_safe(Instant::now(), Duration::from_secs(2), self.started_at);
                }
                CMD_TRASH_NATIVE => shell::open_native_recycle_bin(),
                CMD_RESYNC_TASKBAR => self.resync_pinned_from_windows(),
                CMD_REFRESH => {
                    self.wallpaper_sig = 0;
                    self.icon_cache.clear();
                    self.running_name_cache.clear();
                    self.poll_tick();
                }
                CMD_TOGGLE_AUTOSTART => {
                    let _ = config::set_autostart_enabled(!config::is_autostart_enabled());
                }
                CMD_EXIT_RESTORE => {
                    self.shutdown();
                    PostQuitMessage(0);
                }
                other => {
                    let _ = takeover::handle_menu_cmd(other);
                }
            }
        }
        self.enforce_cursor_leave_guard();
    }

    // ---- Start Glass Menu events
    fn on_startmenu_mouse_move(&mut self, x: f32, y: f32) {
        if !self.startmenu_tracking {
            track_mouse_leave(self.startmenu_hit.hwnd);
            self.startmenu_tracking = true;
        }
        self.startmenu_cursor = Some((x, y));
        self.startmenu_hover = self
            .startmenu_row_rects
            .iter()
            .find(|(_, r)| r.contains(x, y))
            .map(|(id, _)| *id);
        self.fly_dirty = true;
        self.render_dirty(false);
    }

    fn on_startmenu_mouse_leave(&mut self) {
        self.startmenu_tracking = false;
        self.startmenu_cursor = None;
        self.startmenu_hover = None;
        self.fly_dirty = true;
        self.render_dirty(false);
    }

    fn on_startmenu_click(&mut self, x: f32, y: f32) {
        let Some(id) = self
            .startmenu_row_rects
            .iter()
            .find(|(_, r)| r.contains(x, y))
            .map(|(id, _)| *id)
        else {
            return;
        };
        match id {
            0 => {
                self.close_flyout();
                shell::launch(&resolve_wt_exe());
            }
            1 => {
                self.close_flyout();
                shell::launch_elevated(&resolve_wt_exe());
            }
            2 => {
                self.close_flyout();
                launch_mactaskmgr_or_stock();
            }
            3 => {
                self.close_flyout();
                shell::launch("ms-settings:");
            }
            4 => {
                self.close_flyout();
                launch_macexplorer_or_stock(None);
            }
            5 => {
                self.close_flyout();
                shell::launch(&resolve_system_binary("devmgmt.msc", false));
            }
            6 => {
                self.close_flyout();
                shell::launch(&resolve_system_binary("diskmgmt.msc", false));
            }
            7 => {
                self.close_flyout();
                shell::open_run_dialog();
            }
            10 => {
                self.close_flyout();
                shell::lock_workstation();
            }
            11 => {
                self.close_flyout();
                shell::sleep_pc();
            }
            12 => {
                if self.power_confirm == PowerConfirm::Restart {
                    self.close_flyout();
                    shell::restart_pc();
                } else {
                    self.power_confirm = PowerConfirm::Restart;
                    self.power_confirm_at = Instant::now();
                    self.fly_dirty = true;
                    self.render_dirty(true);
                }
            }
            13 => {
                if self.power_confirm == PowerConfirm::Shutdown {
                    self.close_flyout();
                    shell::shutdown_pc();
                } else {
                    self.power_confirm = PowerConfirm::Shutdown;
                    self.power_confirm_at = Instant::now();
                    self.fly_dirty = true;
                    self.render_dirty(true);
                }
            }
            20 => {
                self.close_flyout();
                self.resync_pinned_from_windows();
            }
            21 => {
                self.shutdown();
                unsafe { PostQuitMessage(0) };
            }
            _ => {}
        }
    }

    // ---- Multi-Window Hover List events
    fn on_winlist_mouse_move(&mut self, x: f32, y: f32) {
        if !self.winlist_tracking {
            track_mouse_leave(self.winlist_hit.hwnd);
            self.winlist_tracking = true;
        }
        self.winlist_cursor = Some((x, y));
        let mut hrow = None;
        let mut hclose = None;
        for (i, (rr, cr, _)) in self.winlist_row_rects.iter().enumerate() {
            if rr.contains(x, y) {
                hrow = Some(i);
                if cr.contains(x, y) {
                    hclose = Some(i);
                }
                break;
            }
        }
        self.winlist_hover_row = hrow;
        self.winlist_hover_close = hclose;
        self.winlist_dirty = true;
        self.render_dirty(false);
    }

    fn on_winlist_mouse_leave(&mut self) {
        self.winlist_tracking = false;
        self.winlist_cursor = None;
        self.winlist_hover_row = None;
        self.winlist_hover_close = None;
        self.enforce_cursor_leave_guard();
    }

    fn on_winlist_click(&mut self, x: f32, y: f32) {
        let clicked = self
            .winlist_row_rects
            .iter()
            .find(|(rr, _, _)| rr.contains(x, y))
            .map(|(_, cr, h)| (cr.contains(x, y), *h));
        let Some((is_close, hwnd)) = clicked else { return };
        if is_close {
            shell::close_window(hwnd);
            // Optimistically remove from current list so feedback feels instant
            if let Some(idx) = self.winlist_item_idx {
                if let Some(it) = self.items.get_mut(idx) {
                    it.windows.retain(|w| w.hwnd != hwnd);
                }
            }
            self.layout_winlist(!self.fullscreen_hidden);
            self.winlist_dirty = true;
            self.dock_dirty = true;
            self.render_dirty(true);
        } else {
            self.close_winlist();
            shell::focus_window_reliable(hwnd);
            self.enforce_cursor_leave_guard();
        }
    }

    // ---- Liquid Glass Notification + Lunar Calendar + Focus events
    fn notify_hit_at(&self, x: f32, y: f32) -> Option<u16> {
        self.notify_hit_spots
            .iter()
            .rev()
            .find(|(_, r)| r.contains(x, y))
            .map(|(id, _)| *id)
    }

    fn on_notify_mouse_move(&mut self, x: f32, y: f32) {
        if !self.notify_tracking {
            track_mouse_leave(self.notify_hit.hwnd);
            self.notify_tracking = true;
        }
        self.notify_cursor = Some((x, y));
        self.notify_hover_id = self.notify_hit_at(x, y);
        self.fly_dirty = true;
        self.render_dirty(false);
    }

    fn on_notify_mouse_leave(&mut self) {
        self.notify_tracking = false;
        self.notify_cursor = None;
        self.notify_hover_id = None;
        self.fly_dirty = true;
        self.render_dirty(false);
    }

    fn on_notify_wheel(&mut self, delta: i16) {
        if self.notices.len() <= 3 {
            return;
        }
        let max_scroll = self.notices.len().saturating_sub(3);
        let next = if delta < 0 {
            (self.notice_scroll + 1).min(max_scroll)
        } else {
            self.notice_scroll.saturating_sub(1)
        };
        if next != self.notice_scroll {
            self.notice_scroll = next;
            self.fly_dirty = true;
            self.render_dirty(true);
        }
    }

    fn on_notify_click(&mut self, x: f32, y: f32) {
        let Some(id) = self.notify_hit_at(x, y) else { return };
        match id {
            1 => {
                self.dnd_enabled = !self.dnd_enabled;
                notify_cal::set_dnd(self.dnd_enabled);
                self.fly_dirty = true;
                self.render_dirty(true);
            }
            2 => {
                if !self.notices.is_empty() {
                    let latest = self.notices.iter().map(|n| n.arrival_ft).max().unwrap_or(0);
                    notify_cal::clear_all_notices(latest);
                    self.notices.clear();
                    self.notice_scroll = 0;
                    self.notify_hover_id = None;
                    self.layout_flyouts(!self.fullscreen_hidden);
                    self.fly_dirty = true;
                    self.render_dirty(true);
                }
            }
            3 => {
                self.cal_expanded = !self.cal_expanded;
                self.notify_hover_id = None;
                self.layout_flyouts(!self.fullscreen_hidden);
                self.fly_dirty = true;
                self.render_dirty(true);
            }
            4 => {
                if self.cal_view_month == 1 {
                    self.cal_view_year = (self.cal_view_year - 1).max(1900);
                    self.cal_view_month = 12;
                } else {
                    self.cal_view_month -= 1;
                }
                self.fly_dirty = true;
                self.render_dirty(true);
            }
            5 => {
                let st: SYSTEMTIME = unsafe { GetLocalTime() };
                self.cal_view_year = st.wYear as i32;
                self.cal_view_month = st.wMonth as u32;
                self.fly_dirty = true;
                self.render_dirty(true);
            }
            6 => {
                if self.cal_view_month == 12 {
                    self.cal_view_year = (self.cal_view_year + 1).min(2100);
                    self.cal_view_month = 1;
                } else {
                    self.cal_view_month += 1;
                }
                self.fly_dirty = true;
                self.render_dirty(true);
            }
            7 => {
                self.focus_timer.adjust_minutes(-5);
                self.fly_dirty = true;
                self.render_dirty(true);
            }
            8 => {
                self.focus_timer.adjust_minutes(5);
                self.fly_dirty = true;
                self.render_dirty(true);
            }
            9 => {
                if !self.focus_timer.running {
                    self.focus_timer.start();
                    self.dnd_enabled = notify_cal::read_dnd();
                } else {
                    self.focus_timer.toggle_pause();
                }
                self.fly_dirty = true;
                self.render_dirty(true);
            }
            10 => {
                self.focus_timer.stop();
                self.dnd_enabled = notify_cal::read_dnd();
                self.fly_dirty = true;
                self.render_dirty(true);
            }
            id if (100..200).contains(&id) => {
                let slot = (id - 100) as usize;
                let nidx = self.notice_scroll + slot;
                if let Some(item) = self.notices.get(nidx).cloned() {
                    self.close_flyout();
                    if let Some(target) = notice_launch_target(&item.aumid) {
                        shell::launch(&target);
                    }
                }
            }
            id if id >= 200 => {
                let slot = (id - 200) as usize;
                let nidx = self.notice_scroll + slot;
                if nidx < self.notices.len() {
                    let removed = self.notices.remove(nidx);
                    notify_cal::dismiss_notice(removed.id, removed.arrival_ft);
                    let max_scroll = self.notices.len().saturating_sub(3);
                    if self.notice_scroll > max_scroll {
                        self.notice_scroll = max_scroll;
                    }
                    self.notify_hover_id = None;
                    self.layout_flyouts(!self.fullscreen_hidden);
                    self.fly_dirty = true;
                    self.render_dirty(true);
                }
            }
            _ => {}
        }
    }

    // ---- Right-corner Status Capsule events
    fn tray_zone_at(&self, lx: f32, ly: f32) -> Option<TrayZone> {
        self.tray_zones.iter().find(|(_, r)| r.contains(lx, ly)).map(|(z, _)| *z)
    }

    fn on_tray_mouse_move(&mut self, x: f32, y: f32) {
        if !self.tray_tracking {
            track_mouse_leave(self.tray_hit.hwnd);
            self.tray_tracking = true;
        }
        self.tray_cursor = Some((x, y));
        self.tray_hover_zone = self.tray_zone_at(x, y);
        self.tray_dirty = true;
        self.ensure_anim_timer();
    }

    fn on_tray_mouse_leave(&mut self) {
        self.tray_tracking = false;
        self.tray_cursor = None;
        self.tray_hover_zone = None;
        self.tray_dirty = true;
        self.ensure_anim_timer();
    }

    fn on_tray_left_click(&mut self, x: f32, y: f32) {
        match self.tray_zone_at(x, y) {
            Some(TrayZone::Chevron) => self.toggle_flyout(OpenFlyout::TrayOverflow),
            Some(TrayZone::Ime) => {
                self.close_flyout();
                self.refresh_ime();
                if ime::toggle(self.ime_state) {
                    self.ime_state.is_chinese = !self.ime_state.is_chinese;
                    self.tray_dirty = true;
                    self.render_dirty(true);
                }
            }
            Some(TrayZone::Quick) => self.toggle_flyout(OpenFlyout::QuickControl),
            Some(TrayZone::Clock) => self.toggle_flyout(OpenFlyout::NotifyCalendar),
            None => {}
        }
    }

    fn on_tray_wheel(&mut self, delta: i16) {
        let step = if delta > 0 { 0.04 } else { -0.04 };
        let next = (self.sys_state.volume + step).clamp(0.0, 1.0);
        sysctl::set_volume(next);
        self.sys_state.volume = next;
        self.sys_state.muted = next <= 0.001;
        self.tray_dirty = true;
        if self.open_flyout == OpenFlyout::QuickControl {
            self.fly_dirty = true;
        }
        self.render_dirty(true);
    }

    fn on_tray_right_click(&mut self) {
        self.close_flyout();
        let mut pt = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut pt);
            let Ok(menu) = CreatePopupMenu() else { return };
            let _ = AppendMenuW(menu, MF_STRING, CMD_NATIVE_WIN_N as usize, w!("打开原生通知中心 (Win+N)"));
            let _ = AppendMenuW(menu, MF_STRING, CMD_SETTINGS as usize, w!("打开 Windows 设置"));
            let _ = AppendMenuW(menu, MF_STRING, CMD_RESYNC_TASKBAR as usize, w!("重新同步 Win11 任务栏固定项"));
            let _ = AppendMenuW(menu, MF_STRING, CMD_REFRESH as usize, w!("刷新壁纸与系统状态"));
            takeover::append_takeover_submenu(menu);
            let auto_flags = MF_STRING | if config::is_autostart_enabled() { MF_CHECKED } else { MF_UNCHECKED };
            let _ = AppendMenuW(menu, auto_flags, CMD_TOGGLE_AUTOSTART as usize, w!("开机自动启动"));
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, None);
            let _ = AppendMenuW(menu, MF_STRING, CMD_EXIT_RESTORE as usize, w!("退出并恢复原生任务栏"));
            let _ = windows::Win32::UI::WindowsAndMessaging::SetForegroundWindow(self.ctrl_hwnd);
            let cmd = TrackPopupMenu(
                menu,
                TPM_RETURNCMD | TPM_NONOTIFY | TPM_LEFTALIGN | TPM_BOTTOMALIGN,
                pt.x,
                pt.y,
                0,
                self.ctrl_hwnd,
                None,
            )
            .0 as u32;
            let _ = DestroyMenu(menu);
            match cmd {
                CMD_NATIVE_WIN_N => shell::open_native_calendar_notifications(),
                CMD_SETTINGS => shell::launch("ms-settings:"),
                CMD_TRASH_OPEN => launch_macexplorer_recycle_bin(),
                CMD_TRASH_EMPTY => {
                    spawn_empty_recycle_bin();
                    self.last_trash_poll = past_instant_safe(Instant::now(), Duration::from_secs(2), self.started_at);
                }
                CMD_TRASH_NATIVE => shell::open_native_recycle_bin(),
                CMD_RESYNC_TASKBAR => self.resync_pinned_from_windows(),
                CMD_REFRESH => {
                    self.wallpaper_sig = 0;
                    self.running_name_cache.clear();
                    sysctl::spawn_full_refresh(self.sys_slot.clone());
                    self.poll_tick();
                }
                CMD_TOGGLE_AUTOSTART => {
                    let _ = config::set_autostart_enabled(!config::is_autostart_enabled());
                }
                CMD_EXIT_RESTORE => {
                    self.shutdown();
                    PostQuitMessage(0);
                }
                other => {
                    let _ = takeover::handle_menu_cmd(other);
                }
            }
        }
        self.enforce_cursor_leave_guard();
    }

    fn on_overflow_mouse_move(&mut self, x: f32, y: f32) {
        if !self.overflow_tracking {
            track_mouse_leave(self.overflow_hit.hwnd);
            self.overflow_tracking = true;
        }
        self.overflow_cursor = Some((x, y));
        let hit = self.overflow_cells.iter().position(|(_, r)| r.contains(x, y));
        if hit != self.overflow_hover {
            self.overflow_hover = hit;
        }
        self.fly_dirty = true;
        self.render_dirty(false);
    }

    fn on_overflow_mouse_leave(&mut self) {
        self.overflow_tracking = false;
        self.overflow_cursor = None;
        self.overflow_hover = None;
        self.fly_dirty = true;
        self.render_dirty(false);
    }

    fn on_overflow_capture_lost(&mut self) {
        self.overflow_pressed = None;
        self.overflow_tracking = false;
        self.fly_dirty = true;
        self.render_dirty(false);
    }

    fn on_overflow_left_down(&mut self, x: f32, y: f32) {
        let Some(slot) = self.overflow_cells.iter().position(|(_, r)| r.contains(x, y)) else {
            self.overflow_pressed = None;
            return;
        };
        let Some(&(raw_idx, _)) = self.overflow_cells.get(slot) else {
            self.overflow_pressed = None;
            return;
        };
        self.overflow_pressed = Some(slot);
        tray::with_icons(|icons| {
            if let Some(ic) = icons.and_then(|v| v.get(raw_idx)) {
                tray::send_mouse(ic, WM_MOUSEMOVE);
                tray::send_mouse(ic, WM_LBUTTONDOWN);
            }
        });
    }

    fn on_overflow_click(&mut self, x: f32, y: f32, right: bool, dbl: bool) {
        let pressed = self.overflow_pressed.take();
        let Some(raw_idx) = resolve_overflow_click_raw_idx(&self.overflow_cells, x, y, right, pressed) else {
            return;
        };
        tray::with_icons(|icons| {
            if let Some(ic) = icons.and_then(|v| v.get(raw_idx)) {
                if right {
                    tray::send_mouse(ic, WM_MOUSEMOVE);
                    tray::send_mouse(ic, WM_RBUTTONDOWN);
                    tray::send_mouse(ic, WM_RBUTTONUP);
                    if ic.version >= 3 {
                        tray::send_mouse(ic, windows::Win32::UI::WindowsAndMessaging::WM_CONTEXTMENU);
                    }
                } else if dbl {
                    tray::send_mouse(ic, WM_LBUTTONDBLCLK);
                    tray::send_mouse(ic, WM_LBUTTONUP);
                    if ic.version >= 3 {
                        tray::send_mouse(ic, tray::NIN_SELECT);
                    }
                } else {
                    if pressed.is_none() {
                        tray::send_mouse(ic, WM_MOUSEMOVE);
                        tray::send_mouse(ic, WM_LBUTTONDOWN);
                    }
                    tray::send_mouse(ic, WM_LBUTTONUP);
                    if ic.version >= 3 {
                        tray::send_mouse(ic, tray::NIN_SELECT);
                    }
                }
            }
        });
        if !right {
            self.close_flyout_ex(true);
        }
    }

    fn spawn_quick_wifi_scan(&mut self, trigger_scan: bool) {
        let Some(guard) = InFlightGuard::try_acquire(&WIFI_SCAN_IN_FLIGHT) else {
            return;
        };
        self.last_wifi_scan_at = Some(Instant::now());
        if let Ok(mut g) = self.quick_wifi_slot.lock() {
            g.0 = true;
        }
        let slot = self.quick_wifi_slot.clone();
        let notify = self.ctrl_hwnd.0 as isize;
        if std::thread::Builder::new()
            .name("winbar-wifi-scan".into())
            .spawn(move || {
                let _guard = guard;
                if !trigger_scan {
                    let nets = sysctl::scan_wifi_networks(false);
                    if let Ok(mut g) = slot.lock() {
                        g.0 = false;
                        g.1 = nets;
                    }
                    unsafe {
                        let _ = PostMessageW(HWND(notify as *mut _), WM_QUICK_DATA, WPARAM(0), LPARAM(0));
                    }
                    return;
                }
                // Progressive event-driven scan: instant cache (<10ms) -> live updates -> fast completion
                let slot_cb = slot.clone();
                let final_nets = sysctl::scan_wifi_networks_progressive(2200, move |nets| {
                    if let Ok(mut g) = slot_cb.lock() {
                        g.1 = nets;
                    }
                    unsafe {
                        let _ = PostMessageW(HWND(notify as *mut _), WM_QUICK_DATA, WPARAM(0), LPARAM(0));
                    }
                });
                if let Ok(mut g) = slot.lock() {
                    g.0 = false;
                    if !final_nets.is_empty() {
                        g.1 = final_nets;
                    }
                }
                unsafe {
                    let _ = PostMessageW(HWND(notify as *mut _), WM_QUICK_DATA, WPARAM(0), LPARAM(0));
                }
            })
            .is_err()
        {
            if let Ok(mut g) = self.quick_wifi_slot.lock() {
                g.0 = false;
            }
        }
    }

    fn spawn_quick_bt_scan(&mut self) {
        let Some(guard) = InFlightGuard::try_acquire(&BT_SCAN_IN_FLIGHT) else {
            return;
        };
        self.last_bt_scan_at = Some(Instant::now());
        if let Ok(mut g) = self.quick_bt_slot.lock() {
            g.0 = true;
        }
        let slot = self.quick_bt_slot.clone();
        let notify = self.ctrl_hwnd.0 as isize;
        if std::thread::Builder::new()
            .name("winbar-bt-scan".into())
            .spawn(move || {
                let _guard = guard;
                let _com = sysctl::ComGuard::init_mta();
                let devs = sysctl::list_bluetooth_devices();
                drop(_com);
                if let Ok(mut g) = slot.lock() {
                    g.0 = false;
                    g.1 = devs;
                }
                unsafe {
                    let _ = PostMessageW(HWND(notify as *mut _), WM_QUICK_DATA, WPARAM(0), LPARAM(0));
                }
            })
            .is_err()
        {
            if let Ok(mut g) = self.quick_bt_slot.lock() {
                g.0 = false;
            }
        }
    }

    fn open_quick_subpage(&mut self, page: QuickPage) {
        self.quick_page = page;
        self.quick_list_scroll = 0;
        self.quick_cursor = None;
        self.quick_hover_id = None;
        self.quick_tracking = false;
        self.quick_drag = QuickDrag::None;
        self.quick_status_msg = None;
        self.prev_mouse_down = true;
        match page {
            QuickPage::Wifi => {
                // Skip redundant WlanScan if Quick Control pre-warm already ran within 12 seconds
                let fresh = self
                    .last_wifi_scan_at
                    .is_some_and(|t| t.elapsed() < Duration::from_secs(12));
                if !fresh {
                    self.spawn_quick_wifi_scan(true);
                }
            }
            QuickPage::Bluetooth => {
                let fresh = self
                    .last_bt_scan_at
                    .is_some_and(|t| t.elapsed() < Duration::from_secs(4));
                if !fresh {
                    self.spawn_quick_bt_scan();
                }
            }
            QuickPage::Main => {}
        }
        self.layout_flyouts(!self.fullscreen_hidden);
        self.fly_dirty = true;
        self.render_dirty(true);
    }

    fn on_quick_mouse_move(&mut self, x: f32, y: f32) {
        if !self.quick_tracking {
            track_mouse_leave(self.quick_hit.hwnd);
            self.quick_tracking = true;
        }
        self.quick_cursor = Some((x, y));
        match self.quick_drag {
            QuickDrag::Brightness => {
                self.apply_brightness_from_x(x, false);
                return;
            }
            QuickDrag::Volume => {
                self.apply_volume_from_x(x);
                return;
            }
            QuickDrag::None => {}
        }
        let mut hov: Option<u16> = None;
        match self.quick_page {
            QuickPage::Main => {
                for (i, r) in self.quick_split_rects.iter().enumerate() {
                    if r.contains(x, y) {
                        hov = Some(20 + i as u16);
                        break;
                    }
                }
                if hov.is_none() {
                    for (i, r) in self.quick_tile_rects.iter().enumerate() {
                        if r.contains(x, y) {
                            hov = Some(i as u16);
                            break;
                        }
                    }
                }
                if hov.is_none() {
                    if self.quick_mute_rect.contains(x, y) {
                        hov = Some(10);
                    } else if self.quick_bright_rect.contains(x, y) {
                        hov = Some(11);
                    } else if self.quick_vol_rect.contains(x, y) {
                        hov = Some(12);
                    }
                }
            }
            QuickPage::Wifi | QuickPage::Bluetooth => {
                for &(id, r) in &self.quick_sub_spots {
                    if r.contains(x, y) {
                        hov = Some(id);
                        break;
                    }
                }
            }
        }
        self.quick_hover_id = hov;
        self.fly_dirty = true;
        self.render_dirty(false);
    }

    fn on_quick_mouse_leave(&mut self) {
        self.quick_tracking = false;
        self.quick_cursor = None;
        self.quick_hover_id = None;
        self.fly_dirty = true;
        self.render_dirty(false);
    }

    fn on_quick_wheel(&mut self, delta: i16) {
        if delta == 0 {
            return;
        }
        match self.quick_page {
            QuickPage::Main => {
                let step = if delta > 0 { 1 } else { -1 };
                if let Some((cx, cy)) = self.quick_cursor {
                    if self.quick_bright_rect.contains(cx, cy) {
                        let cur = self.sys_state.brightness.unwrap_or(50) as i32;
                        let next = (cur + step * 5).clamp(5, 100) as u8;
                        self.commit_brightness(next);
                        return;
                    }
                    if self.quick_vol_rect.contains(cx, cy) || self.quick_mute_rect.contains(cx, cy) {
                        let next = (self.sys_state.volume + step as f32 * 0.05).clamp(0.0, 1.0);
                        self.commit_volume(next);
                    }
                }
            }
            QuickPage::Wifi => {
                let len = self.quick_wifi_slot.lock().map(|g| g.1.len()).unwrap_or(0);
                let max_s = len.saturating_sub(4);
                if delta > 0 {
                    self.quick_list_scroll = self.quick_list_scroll.saturating_sub(1);
                } else if self.quick_list_scroll < max_s {
                    self.quick_list_scroll += 1;
                }
                self.fly_dirty = true;
                self.render_dirty(true);
            }
            QuickPage::Bluetooth => {
                let len = self.quick_bt_slot.lock().map(|g| g.1.len()).unwrap_or(0);
                let max_s = len.saturating_sub(4);
                if delta > 0 {
                    self.quick_list_scroll = self.quick_list_scroll.saturating_sub(1);
                } else if self.quick_list_scroll < max_s {
                    self.quick_list_scroll += 1;
                }
                self.fly_dirty = true;
                self.render_dirty(true);
            }
        }
    }

    fn on_quick_left_down(&mut self, x: f32, y: f32) {
        // Mark mouse-down consumed inside Quick Control so click-outside auto-dismiss never misfires
        self.prev_mouse_down = true;
        if self.quick_page == QuickPage::Main {
            if self.quick_bright_rect.contains(x, y) {
                self.quick_drag = QuickDrag::Brightness;
                unsafe {
                    SetCapture(self.quick_hit.hwnd);
                }
                self.apply_brightness_from_x(x, true);
                return;
            }
            if self.quick_vol_rect.contains(x, y) {
                self.quick_drag = QuickDrag::Volume;
                unsafe {
                    SetCapture(self.quick_hit.hwnd);
                }
                self.apply_volume_from_x(x);
            }
        }
    }

    fn on_quick_capture_lost(&mut self) {
        let was_dragging = self.quick_drag != QuickDrag::None;
        self.quick_drag = QuickDrag::None;
        self.quick_tracking = false;
        if was_dragging {
            self.fly_dirty = true;
            self.render_dirty(false);
        }
    }

    fn on_quick_left_up(&mut self, x: f32, y: f32) {
        if self.quick_drag != QuickDrag::None {
            let was = self.quick_drag;
            self.quick_drag = QuickDrag::None;
            unsafe {
                let _ = ReleaseCapture();
            }
            if was == QuickDrag::Brightness {
                if let Some(pct) = self.sys_state.brightness {
                    self.commit_brightness(pct);
                }
            } else if was == QuickDrag::Volume {
                self.commit_volume(self.sys_state.volume);
            }
            self.quick_tracking = false;
            self.fly_dirty = true;
            self.render_dirty(true);
            return;
        }
        self.on_quick_click(x, y);
    }

    fn on_quick_click(&mut self, x: f32, y: f32) {
        if self.quick_page != QuickPage::Main {
            let hit = self
                .quick_sub_spots
                .iter()
                .rev()
                .find(|(_, r)| r.contains(x, y))
                .map(|(id, _)| *id);
            let Some(id) = hit else { return };
            match id {
                1 => self.open_quick_subpage(QuickPage::Main),
                2 => match self.quick_page {
                    QuickPage::Wifi => {
                        self.quick_status_msg = Some(("正在扫描附近 Wi-Fi...".to_string(), Instant::now()));
                        self.spawn_quick_wifi_scan(true);
                        self.fly_dirty = true;
                        self.render_dirty(true);
                    }
                    QuickPage::Bluetooth => {
                        self.quick_status_msg = Some(("正在刷新蓝牙设备...".to_string(), Instant::now()));
                        self.spawn_quick_bt_scan();
                        self.fly_dirty = true;
                        self.render_dirty(true);
                    }
                    QuickPage::Main => {}
                },
                3 => {
                    if self.quick_page == QuickPage::Wifi {
                        if let Some(guard) = InFlightGuard::try_acquire(&WIFI_TOGGLE_IN_FLIGHT) {
                            let prev = self.sys_state.wifi_on;
                            let next = !prev;
                            self.sys_state.wifi_on = next;
                            if let Ok(mut g) = self.sys_slot.lock() {
                                g.wifi_on = next;
                            }
                            let slot = self.sys_slot.clone();
                            let wslot = self.quick_wifi_slot.clone();
                            let notify = self.ctrl_hwnd.0 as isize;
                            if std::thread::Builder::new()
                                .name("winbar-wifi-toggle".into())
                                .spawn(move || {
                                    let _guard = guard;
                                    sysctl::set_radio_on(RadioKind::WiFi, next);
                                    std::thread::sleep(Duration::from_millis(450));
                                    sysctl::spawn_full_refresh(slot);
                                    if next {
                                        let nets = sysctl::scan_wifi_networks_wait(1800);
                                        if let Ok(mut g) = wslot.lock() {
                                            g.0 = false;
                                            g.1 = nets;
                                        }
                                    }
                                    unsafe {
                                        let _ = PostMessageW(HWND(notify as *mut _), WM_QUICK_DATA, WPARAM(0), LPARAM(0));
                                    }
                                })
                                .is_err()
                            {
                                self.sys_state.wifi_on = prev;
                                if let Ok(mut g) = self.sys_slot.lock() {
                                    g.wifi_on = prev;
                                }
                            }
                        }
                    } else if self.sys_state.bt_available {
                        if let Some(guard) = InFlightGuard::try_acquire(&BT_TOGGLE_IN_FLIGHT) {
                            let prev = self.sys_state.bt_on;
                            let next = !prev;
                            self.sys_state.bt_on = next;
                            if let Ok(mut g) = self.sys_slot.lock() {
                                g.bt_on = next;
                            }
                            let slot = self.sys_slot.clone();
                            let bslot = self.quick_bt_slot.clone();
                            let notify = self.ctrl_hwnd.0 as isize;
                            if std::thread::Builder::new()
                                .name("winbar-bt-toggle".into())
                                .spawn(move || {
                                    let _guard = guard;
                                    sysctl::set_radio_on(RadioKind::Bluetooth, next);
                                    std::thread::sleep(Duration::from_millis(450));
                                    sysctl::spawn_full_refresh(slot);
                                    if next {
                                        let _com = sysctl::ComGuard::init_mta();
                                        let devs = sysctl::list_bluetooth_devices();
                                        drop(_com);
                                        if let Ok(mut g) = bslot.lock() {
                                            g.0 = false;
                                            g.1 = devs;
                                        }
                                    }
                                    unsafe {
                                        let _ = PostMessageW(HWND(notify as *mut _), WM_QUICK_DATA, WPARAM(0), LPARAM(0));
                                    }
                                })
                                .is_err()
                            {
                                self.sys_state.bt_on = prev;
                                if let Ok(mut g) = self.sys_slot.lock() {
                                    g.bt_on = prev;
                                }
                            }
                        }
                    }
                    self.tray_dirty = true;
                    self.fly_dirty = true;
                    self.render_dirty(true);
                }
                4 => {
                    let uri = if self.quick_page == QuickPage::Wifi {
                        "ms-settings:network-wifi"
                    } else {
                        "ms-settings:bluetooth"
                    };
                    self.close_flyout();
                    shell::launch(uri);
                }
                100..=199 => {
                    let idx = self.quick_list_scroll + (id - 100) as usize;
                    if self.quick_page == QuickPage::Wifi {
                        let net_opt = self.quick_wifi_slot.lock().ok().and_then(|g| g.1.get(idx).cloned());
                        if let Some(net) = net_opt {
                            if net.connected {
                                if let Some(guard) = InFlightGuard::try_acquire(&WIFI_CONNECT_IN_FLIGHT) {
                                    self.quick_status_msg = Some((format!("正在断开 {}...", net.ssid), Instant::now()));
                                    let slot = self.sys_slot.clone();
                                    let wslot = self.quick_wifi_slot.clone();
                                    let notify = self.ctrl_hwnd.0 as isize;
                                    let _ = std::thread::Builder::new()
                                        .name("winbar-wifi-disconnect".into())
                                        .spawn(move || {
                                            let _guard = guard;
                                            let _ = sysctl::disconnect_wifi();
                                            std::thread::sleep(Duration::from_millis(500));
                                            sysctl::spawn_full_refresh(slot);
                                            let nets = sysctl::scan_wifi_networks(false);
                                            if let Ok(mut g) = wslot.lock() {
                                                g.0 = false;
                                                g.1 = nets;
                                            }
                                            unsafe {
                                                let _ = PostMessageW(
                                                    HWND(notify as *mut _),
                                                    WM_QUICK_DATA,
                                                    WPARAM(0),
                                                    LPARAM(0),
                                                );
                                            }
                                        });
                                }
                            } else if net.has_profile {
                                if let Some(guard) = InFlightGuard::try_acquire(&WIFI_CONNECT_IN_FLIGHT) {
                                    let prof = if net.profile_name.is_empty() {
                                        net.ssid.clone()
                                    } else {
                                        net.profile_name.clone()
                                    };
                                    self.quick_status_msg = Some((format!("正在连接 {}...", net.ssid), Instant::now()));
                                    let slot = self.sys_slot.clone();
                                    let wslot = self.quick_wifi_slot.clone();
                                    let notify = self.ctrl_hwnd.0 as isize;
                                    let _ = std::thread::Builder::new()
                                        .name("winbar-wifi-connect".into())
                                        .spawn(move || {
                                            let _guard = guard;
                                            let _ = sysctl::connect_wifi_profile(&prof);
                                            std::thread::sleep(Duration::from_millis(1200));
                                            sysctl::spawn_full_refresh(slot);
                                            let nets = sysctl::scan_wifi_networks(false);
                                            if let Ok(mut g) = wslot.lock() {
                                                g.0 = false;
                                                g.1 = nets;
                                            }
                                            unsafe {
                                                let _ = PostMessageW(
                                                    HWND(notify as *mut _),
                                                    WM_QUICK_DATA,
                                                    WPARAM(0),
                                                    LPARAM(0),
                                                );
                                            }
                                        });
                                }
                            } else {
                                self.close_flyout();
                                shell::launch("ms-settings:network-wifi");
                                return;
                            }
                            self.fly_dirty = true;
                            self.render_dirty(true);
                        }
                    } else {
                        self.close_flyout();
                        shell::launch("ms-settings:bluetooth");
                    }
                }
                _ => {}
            }
            return;
        }

        if self.quick_mute_rect.contains(x, y) {
            let (vol, muted) = sysctl::toggle_mute();
            self.sys_state.volume = vol;
            self.sys_state.muted = muted;
            self.vol_user_until = Instant::now() + Duration::from_millis(700);
            if let Ok(mut g) = self.sys_slot.lock() {
                g.volume = vol;
                g.muted = muted;
            }
            self.tray_dirty = true;
            self.fly_dirty = true;
            self.render_dirty(true);
            return;
        }
        // Check split chevron buttons for Wi-Fi (0) & Bluetooth (1) first
        if self.quick_split_rects[0].contains(x, y) {
            self.open_quick_subpage(QuickPage::Wifi);
            return;
        }
        if self.quick_split_rects[1].contains(x, y) {
            self.open_quick_subpage(QuickPage::Bluetooth);
            return;
        }
        for (i, r) in self.quick_tile_rects.iter().enumerate() {
            if r.contains(x, y) {
                match i {
                    0 => {
                        if let Some(guard) = InFlightGuard::try_acquire(&WIFI_TOGGLE_IN_FLIGHT) {
                            let prev = self.sys_state.wifi_on;
                            let next = !prev;
                            self.sys_state.wifi_on = next;
                            if let Ok(mut g) = self.sys_slot.lock() {
                                g.wifi_on = next;
                            }
                            let slot = self.sys_slot.clone();
                            if std::thread::Builder::new()
                                .name("winbar-wifi-toggle".into())
                                .spawn(move || {
                                    let _guard = guard;
                                    sysctl::set_radio_on(RadioKind::WiFi, next);
                                    sysctl::spawn_full_refresh(slot);
                                })
                                .is_err()
                            {
                                self.sys_state.wifi_on = prev;
                                if let Ok(mut g) = self.sys_slot.lock() {
                                    g.wifi_on = prev;
                                }
                            }
                        }
                    }
                    1 => {
                        if self.sys_state.bt_available {
                            if let Some(guard) = InFlightGuard::try_acquire(&BT_TOGGLE_IN_FLIGHT) {
                                let prev = self.sys_state.bt_on;
                                let next = !prev;
                                self.sys_state.bt_on = next;
                                if let Ok(mut g) = self.sys_slot.lock() {
                                    g.bt_on = next;
                                }
                                let slot = self.sys_slot.clone();
                                if std::thread::Builder::new()
                                    .name("winbar-bt-toggle".into())
                                    .spawn(move || {
                                        let _guard = guard;
                                        sysctl::set_radio_on(RadioKind::Bluetooth, next);
                                        sysctl::spawn_full_refresh(slot);
                                    })
                                    .is_err()
                                {
                                    self.sys_state.bt_on = prev;
                                    if let Ok(mut g) = self.sys_slot.lock() {
                                        g.bt_on = prev;
                                    }
                                }
                            }
                        }
                    }
                    2 => {
                        let next = !self.sys_state.power_saver;
                        self.sys_state.power_saver = next;
                        if let Ok(mut g) = self.sys_slot.lock() {
                            g.power_saver = next;
                        }
                        sysctl::set_power_saver(next);
                    }
                    3 => {
                        let next = !self.sys_state.dark_mode;
                        self.sys_state.dark_mode = next;
                        if let Ok(mut g) = self.sys_slot.lock() {
                            g.dark_mode = next;
                        }
                        sysctl::set_dark_mode(next);
                    }
                    _ => {}
                }
                self.tray_dirty = true;
                self.fly_dirty = true;
                self.render_dirty(true);
                return;
            }
        }
    }

    fn commit_brightness(&mut self, pct: u8) {
        let pct = pct.clamp(5, 100);
        self.sys_state.brightness = Some(pct);
        self.bright_user_until = Instant::now() + Duration::from_millis(2500);
        if let Ok(mut g) = self.sys_slot.lock() {
            g.brightness = Some(pct);
        }
        self.last_bright_apply = Instant::now();
        sysctl::enqueue_brightness(pct);
        self.fly_dirty = true;
        self.render_dirty(true);
    }

    fn commit_volume(&mut self, frac: f32) {
        let frac = frac.clamp(0.0, 1.0);
        sysctl::set_volume(frac);
        self.sys_state.volume = frac;
        self.sys_state.muted = frac <= 0.001;
        self.vol_user_until = Instant::now() + Duration::from_millis(800);
        if let Ok(mut g) = self.sys_slot.lock() {
            g.volume = frac;
            g.muted = frac <= 0.001;
        }
        self.tray_dirty = true;
        self.fly_dirty = true;
        self.render_dirty(true);
    }

    fn apply_brightness_from_x(&mut self, x: f32, force: bool) {
        let r = self.quick_bright_rect;
        let frac = slider_frac_from_x(x, r, self.display.scale).clamp(0.05, 1.0);
        let pct = (frac * 100.0).round() as u8;
        self.sys_state.brightness = Some(pct);
        self.bright_user_until = Instant::now() + Duration::from_millis(2500);
        if let Ok(mut g) = self.sys_slot.lock() {
            g.brightness = Some(pct);
        }
        if force || self.last_bright_apply.elapsed() >= Duration::from_millis(32) {
            self.last_bright_apply = Instant::now();
            sysctl::enqueue_brightness(pct);
        }
        self.fly_dirty = true;
        self.render_dirty(true);
    }

    fn apply_volume_from_x(&mut self, x: f32) {
        let r = self.quick_vol_rect;
        let frac = slider_frac_from_x(x, r, self.display.scale);
        self.commit_volume(frac);
    }
}

fn overflow_grid_metrics(count: usize) -> (f32, f32, usize, usize) {
    if count == 0 {
        return (104.0, 44.0, 1, 1);
    }
    let cols = count.min(4);
    let rows = count.div_ceil(cols).clamp(1, 5);
    let cell = 34.0;
    let gap = 4.0;
    let pad = 8.0;
    let w = pad * 2.0 + cols as f32 * cell + (cols.saturating_sub(1)) as f32 * gap;
    let h = pad * 2.0 + rows as f32 * cell + (rows.saturating_sub(1)) as f32 * gap;
    (w, h, cols, rows)
}

fn slider_frac_from_x(x: f32, r: RectF, dpi: f32) -> f32 {
    let thumb_r = 9.0 * dpi;
    let usable = (r.w - thumb_r * 2.0).max(1.0);
    ((x - (r.x + thumb_r)) / usable).clamp(0.0, 1.0)
}

/// Tactile Windows 11 Fluent slider with high-contrast 3-layer thumb visible on both light & dark glass.
#[allow(clippy::too_many_arguments)]
fn draw_glass_slider(
    gpu: &mut gpu::GlassSurface,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    val: f32,
    dpi: f32,
    dark: bool,
    hovered: bool,
    dragging: bool,
) {
    let v = val.clamp(0.0, 1.0);
    let track_h = (4.5 * dpi).round().max(4.0);
    let ty = (y + (h - track_h) * 0.5).round();
    let track_bg = if dark {
        [1.0, 1.0, 1.0, 0.22]
    } else {
        [0.06, 0.08, 0.14, 0.18]
    };
    gpu.push_rrect(x, ty, w, track_h, track_h * 0.5, track_bg, 0.0, 0.0);

    let thumb_d = (18.0 * dpi).round();
    let thumb_r = thumb_d * 0.5;
    let usable = (w - thumb_d).max(1.0);
    let cx = (x + thumb_r + usable * v).round();
    let cy = (y + h * 0.5).round();

    let accent = if dark {
        [0.24, 0.74, 0.98, 0.98]
    } else {
        [0.00, 0.48, 0.86, 0.96]
    };
    let fill_w = (cx - x).max(track_h);
    gpu.push_rrect(x, ty, fill_w, track_h, track_h * 0.5, accent, 0.0, 0.0);

    // Layer 1: Subtle dark contact ring so the thumb always pops crisply on light/white glass
    let halo_d = thumb_d + (2.0 * dpi).round().max(2.0);
    let halo_col = if dark {
        [0.0, 0.0, 0.0, if dragging || hovered { 0.58 } else { 0.46 }]
    } else {
        [0.04, 0.07, 0.14, if dragging || hovered { 0.34 } else { 0.24 }]
    };
    gpu.push_rrect(cx - halo_d * 0.5, cy - halo_d * 0.5, halo_d, halo_d, halo_d * 0.5, halo_col, 0.0, 0.0);

    // Layer 2: Crisp outer disc
    let shell_col = if dark { [0.22, 0.25, 0.32, 1.0] } else { [1.0, 1.0, 1.0, 1.0] };
    gpu.push_rrect(cx - thumb_r, cy - thumb_r, thumb_d, thumb_d, thumb_r, shell_col, 0.0, 0.0);

    // Layer 3: Interactive Fluent accent core dot (expands on hover, tightens while dragging)
    let core_dip = if dragging {
        7.5
    } else if hovered {
        11.0
    } else {
        9.0
    };
    let core_d = (core_dip * dpi).round().max(6.0);
    gpu.push_rrect(cx - core_d * 0.5, cy - core_d * 0.5, core_d, core_d, core_d * 0.5, accent, 0.0, 0.0);
}

fn str_hash(s: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (i, ch) in s.chars().enumerate() {
        if i >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

fn truncate_visual(s: &str, max_units: usize) -> String {
    let mut out = String::new();
    let mut units = 0usize;
    for ch in s.chars() {
        let w = if ch.is_ascii() { 1 } else { 2 };
        if units + w > max_units {
            out.push('…');
            break;
        }
        out.push(ch);
        units += w;
    }
    out
}

/// Quote a single Windows command-line argument according to `CommandLineToArgvW` rules.
/// Rejects control characters (`\0`, `\r`, `\n`) and UNC/device paths to prevent argument
/// injection and outbound SMB/NTLM hash leaks.
fn quote_windows_arg(arg: &str) -> Option<String> {
    if arg.is_empty() || arg.chars().any(|c| c.is_control()) || config::is_unc_or_device_path(arg) {
        return None;
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        match ch {
            '\\' => backslashes += 1,
            '"' => {
                for _ in 0..(backslashes * 2 + 1) {
                    out.push('\\');
                }
                out.push('"');
                backslashes = 0;
            }
            _ => {
                for _ in 0..backslashes {
                    out.push('\\');
                }
                backslashes = 0;
                out.push(ch);
            }
        }
    }
    // Double any trailing backslashes so they do not escape the closing quote.
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
    Some(out)
}

/// Resolve a trusted Windows system binary from `%SystemRoot%` or `%SystemRoot%\System32`
/// instead of passing a bare filename to `ShellExecuteW` (which searches CWD first).
fn resolve_system_binary(name: &str, in_windows_dir: bool) -> String {
    if let Ok(root) = std::env::var("SystemRoot").or_else(|_| std::env::var("WINDIR")) {
        let base = std::path::PathBuf::from(root);
        let full = if in_windows_dir {
            base.join(name)
        } else {
            base.join("System32").join(name)
        };
        if full.is_file() {
            return full.to_string_lossy().into_owned();
        }
    }
    name.to_string()
}

/// Safely clamp a dragged icon's center X coordinate without panicking if fractional DPI
/// rounding makes `hi < lo` (e.g. custom 105%/115%/130% scales or single-item docks).
fn clamp_drag_center_x(x: f32, lo: f32, hi: f32) -> f32 {
    let hi = hi.max(lo);
    if x.is_finite() {
        x.clamp(lo, hi)
    } else {
        lo
    }
}

fn resolve_wt_exe_with(
    local_appdata: Option<&std::path::Path>,
    system_root: Option<&std::path::Path>,
) -> String {
    if let Some(local) = local_appdata {
        let candidate = local
            .join("Microsoft")
            .join("WindowsApps")
            .join("wt.exe");
        if candidate.is_file() {
            return candidate.to_string_lossy().into_owned();
        }
    }
    let root = system_root
        .map(|p| p.to_string_lossy().into_owned())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| r"C:\Windows".to_string());
    format!("{}\\System32\\cmd.exe", root.trim_end_matches(['\\', '/']))
}

fn resolve_wt_exe() -> String {
    let local = std::env::var_os("LOCALAPPDATA").map(std::path::PathBuf::from);
    let sysroot = std::env::var_os("SystemRoot")
        .or_else(|| std::env::var_os("WINDIR"))
        .map(std::path::PathBuf::from);
    resolve_wt_exe_with(local.as_deref(), sysroot.as_deref())
}

/// Safely validate a notification's `PrimaryId` / AUMID before launching or probing the filesystem.
/// Blocks UNC/NTLM paths (never calls `.exists()` on UNC paths), non-executable local files,
/// control characters, quotes, and `explorer.exe` switch injection.
fn notice_launch_target(aumid: &str) -> Option<String> {
    let trimmed = aumid.trim();
    if trimmed.is_empty()
        || trimmed.len() > 1024
        || trimmed.chars().any(|c| c.is_control() || c == '"')
        || config::is_unc_or_device_path(trimmed)
    {
        return None;
    }
    let bytes = trimmed.as_bytes();
    let is_local_drive_path = bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && (bytes[2] == b'\\' || bytes[2] == b'/');
    if is_local_drive_path {
        let lower = trimmed.to_ascii_lowercase();
        if (lower.ends_with(".exe") || lower.ends_with(".lnk")) && std::path::Path::new(trimmed).is_file() {
            return Some(trimmed.to_string());
        }
        return None;
    }
    let candidate = format!(r"shell:AppsFolder\{trimmed}");
    if config::is_safe_pinned_target(&candidate) {
        Some(candidate)
    } else {
        None
    }
}

fn format_local_clock() -> (String, String) {
    let st: SYSTEMTIME = unsafe { GetLocalTime() };
    (
        format!("{:02}:{:02}", st.wHour, st.wMinute),
        format!("{}/{}/{}", st.wYear, st.wMonth, st.wDay),
    )
}

fn pt_in_rect(pt: POINT, r: RECT) -> bool {
    pt.x >= r.left && pt.x <= r.right && pt.y >= r.top && pt.y <= r.bottom
}

fn track_mouse_leave(hwnd: HWND) {
    let mut tme = TRACKMOUSEEVENT {
        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
        dwFlags: TME_LEAVE,
        hwndTrack: hwnd,
        dwHoverTime: 0,
    };
    unsafe {
        let _ = TrackMouseEvent(&mut tme);
    }
}

fn create_ctrl_window() -> windows::core::Result<HWND> {
    unsafe {
        let hinst = GetModuleHandleW(None)?;
        let cls = w!("WinBarACtrl");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(hit_wndproc),
            hInstance: hinst.into(),
            lpszClassName: cls,
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);
        CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            cls,
            w!("WinBarA Controller"),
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
    }
}

fn lparam_xy(lp: LPARAM) -> (f32, f32) {
    let x = (lp.0 & 0xFFFF) as i16 as f32;
    let y = ((lp.0 >> 16) & 0xFFFF) as i16 as f32;
    (x, y)
}

fn resolve_overflow_click_raw_idx(
    cells: &[(usize, RectF)],
    x: f32,
    y: f32,
    right: bool,
    pressed: Option<usize>,
) -> Option<usize> {
    let slot = cells
        .iter()
        .position(|(_, r)| r.contains(x, y))
        .or(if !right { pressed } else { None })?;
    cells.get(slot).map(|&(raw_idx, _)| raw_idx)
}

fn should_queue_during_reentrancy(msg: u32, taskbar_created_msg: u32) -> bool {
    if taskbar_created_msg != 0 && msg == taskbar_created_msg {
        return true;
    }
    matches!(
        msg,
        WM_LBUTTONDOWN
            | WM_LBUTTONUP
            | WM_LBUTTONDBLCLK
            | WM_RBUTTONDOWN
            | WM_RBUTTONUP
            | WM_CAPTURECHANGED
            | WM_CANCELMODE
            | WM_MOUSEWHEEL
            | WM_DROPFILES
            | WM_CLOSE
            | WM_HOTKEY
            | WM_DISPLAYCHANGE
            | WM_DPICHANGED
            | hotkeys::WM_GLOBAL_HOTKEY
    )
}

fn controller_is_ending(msg: u32, wp: WPARAM) -> bool {
    msg == WM_DESTROY || (msg == WM_ENDSESSION && wp.0 != 0)
}

fn dispatch_app_event(app: &mut App, role: usize, msg: u32, wp: WPARAM, lp: LPARAM) {
    if msg == app.taskbar_created_msg && role == ROLE_CTRL {
        taskbar::hide();
        taskbar::reset_appbar_registration();
        if !app.fullscreen_hidden {
            let _ = taskbar::reserve_bottom(app.ctrl_hwnd, app.display.rect, app.geom.reserve_px, CB_APPBAR);
            taskbar::clamp_overhanging_maximized_windows(app.display.rect, app.own_pid);
        }
        return;
    }
    if msg == hotkeys::WM_GLOBAL_HOTKEY && role == ROLE_CTRL {
        match wp.0 {
            hotkeys::HOTKEY_WIN_X => app.toggle_flyout(OpenFlyout::StartMenu),
            hotkeys::HOTKEY_WIN_A => app.toggle_flyout(OpenFlyout::QuickControl),
            hotkeys::HOTKEY_WIN_N => app.toggle_flyout(OpenFlyout::NotifyCalendar),
            hotkeys::HOTKEY_TASKMGR => launch_mactaskmgr_or_stock(),
            hotkeys::HOTKEY_WIN_E => launch_macexplorer_or_stock(None),
            _ => {}
        }
        return;
    }
    if msg == tray::WM_TRAY_DATA && role == ROLE_CTRL {
        if app.open_flyout == OpenFlyout::TrayOverflow {
            app.layout_flyouts(!app.fullscreen_hidden);
            app.fly_dirty = true;
            app.render_dirty(true);
        }
        return;
    }
    if msg == WM_QUICK_DATA && role == ROLE_CTRL {
        if app.open_flyout == OpenFlyout::QuickControl {
            let still_scanning = match app.quick_page {
                QuickPage::Wifi => app.quick_wifi_slot.lock().map(|g| g.0).unwrap_or(false),
                QuickPage::Bluetooth => app.quick_bt_slot.lock().map(|g| g.0).unwrap_or(false),
                QuickPage::Main => false,
            };
            if !still_scanning
                && app
                    .quick_status_msg
                    .as_ref()
                    .is_some_and(|(m, _)| m.starts_with("正在"))
            {
                app.quick_status_msg = None;
            }
            app.fly_dirty = true;
            app.render_dirty(true);
        }
        return;
    }

    match (role, msg) {
        (ROLE_CTRL, WM_TIMER) => match wp.0 {
            TIMER_ANIM => app.anim_tick(),
            TIMER_POLL => app.poll_tick(),
            TIMER_TRAY_STOP => {
                unsafe {
                    let _ = windows::Win32::UI::WindowsAndMessaging::KillTimer(app.ctrl_hwnd, TIMER_TRAY_STOP);
                }
                if app.open_flyout != OpenFlyout::TrayOverflow {
                    tray::stop();
                }
            }
            TIMER_PREWARM => {
                unsafe {
                    let _ = windows::Win32::UI::WindowsAndMessaging::KillTimer(app.ctrl_hwnd, TIMER_PREWARM);
                }
                if !SHUTTING_DOWN.load(Ordering::Acquire) {
                    let _ = std::thread::Builder::new()
                        .name("winbar-prewarm".into())
                        .spawn(prewarm_companions_standby);
                }
            }
            _ => {}
        },
        (ROLE_CTRL, WM_HOTKEY) if wp.0 as i32 == HOTKEY_EXIT_ID => {
            app.shutdown();
            takeover::emergency_disable_all_l2(true, true);
            unsafe { PostQuitMessage(0) };
        }
        (ROLE_CTRL, WM_CLOSE) => {
            app.shutdown();
            unsafe { PostQuitMessage(0) };
        }
        (ROLE_CTRL, WM_DISPLAYCHANGE | WM_DPICHANGED) => {
            app.display = display::Display::primary();
            let band_h = ((BACKDROP_BAND_DIP * app.display.scale).round() as u32)
                .min(app.display.height_px() as u32);
            let strip = wallpaper::capture_bottom_band(app.display.rect, band_h);
            app.backdrop = gpu::SharedBackdrop::upload(&strip).ok();
            app.dock_gpu.clear_texture_cache();
            app.tray_gpu.clear_texture_cache();
            app.relayout(true);
            if !app.fullscreen_hidden {
                taskbar::unreserve_bottom();
                let _ = taskbar::reserve_bottom(app.ctrl_hwnd, app.display.rect, app.geom.reserve_px, CB_APPBAR);
                taskbar::clamp_overhanging_maximized_windows(app.display.rect, app.own_pid);
            }
            app.render_dirty(true);
        }
        (ROLE_CTRL, WM_POWERBROADCAST | WM_SETTINGCHANGE) => {
            if msg == WM_POWERBROADCAST {
                hotkeys::refresh_hook();
            }
            app.sys_force_poll = true;
            app.last_wallpaper_poll = past_instant_safe(Instant::now(), Duration::from_secs(10), app.started_at);
        }
        (ROLE_CTRL, WM_DEVICECHANGE) => {
            sysctl::invalidate_audio_cache();
            app.sys_force_poll = true;
        }
        (ROLE_CTRL, _) if controller_is_ending(msg, wp) => {
            app.shutdown();
        }

        // Dock events
        (ROLE_DOCK, WM_MOUSEMOVE) => {
            let (x, y) = lparam_xy(lp);
            app.on_dock_mouse_move(x, y);
        }
        (ROLE_DOCK, WM_MOUSELEAVE) => app.on_dock_mouse_leave(),
        (ROLE_DOCK, WM_MOUSEWHEEL) => app.change_dock_page(((wp.0 >> 16) as i16) < 0),
        (ROLE_DOCK, WM_LBUTTONDOWN) => {
            let (x, _) = lparam_xy(lp);
            app.on_dock_left_down(x);
        }
        (ROLE_DOCK, WM_LBUTTONUP) => {
            let (x, y) = lparam_xy(lp);
            app.on_dock_left_up(x, y);
        }
        (ROLE_DOCK, WM_CAPTURECHANGED | WM_CANCELMODE) => app.on_dock_capture_lost(),
        (ROLE_DOCK, WM_RBUTTONUP) => {
            let (x, _) = lparam_xy(lp);
            app.on_dock_right_click(x);
        }
        (ROLE_DOCK, WM_DROPFILES) => {
            app.on_dock_drop_files(HDROP(wp.0 as *mut _));
        }

        // Right-corner Status Capsule events
        (ROLE_TRAY, WM_MOUSEMOVE) => {
            let (x, y) = lparam_xy(lp);
            app.on_tray_mouse_move(x, y);
        }
        (ROLE_TRAY, WM_MOUSELEAVE) => app.on_tray_mouse_leave(),
        (ROLE_TRAY, WM_LBUTTONUP) => {
            let (x, y) = lparam_xy(lp);
            app.on_tray_left_click(x, y);
        }
        (ROLE_TRAY, WM_RBUTTONUP) => app.on_tray_right_click(),
        (ROLE_TRAY, WM_MOUSEWHEEL) => {
            let delta = ((wp.0 >> 16) & 0xFFFF) as i16;
            app.on_tray_wheel(delta);
        }

        // Tray Overflow Flyout events
        (ROLE_OVERFLOW, WM_MOUSEMOVE) => {
            let (x, y) = lparam_xy(lp);
            app.on_overflow_mouse_move(x, y);
        }
        (ROLE_OVERFLOW, WM_MOUSELEAVE) => app.on_overflow_mouse_leave(),
        (ROLE_OVERFLOW, WM_LBUTTONDOWN) => {
            let (x, y) = lparam_xy(lp);
            app.on_overflow_left_down(x, y);
        }
        (ROLE_OVERFLOW, WM_LBUTTONUP) => {
            let (x, y) = lparam_xy(lp);
            app.on_overflow_click(x, y, false, false);
        }
        (ROLE_OVERFLOW, WM_LBUTTONDBLCLK) => {
            let (x, y) = lparam_xy(lp);
            app.on_overflow_click(x, y, false, true);
        }
        (ROLE_OVERFLOW, WM_RBUTTONUP) => {
            let (x, y) = lparam_xy(lp);
            app.on_overflow_click(x, y, true, false);
        }
        (ROLE_OVERFLOW, WM_CAPTURECHANGED | WM_CANCELMODE) => app.on_overflow_capture_lost(),

        // Quick Control Flyout events
        (ROLE_QUICK, WM_MOUSEMOVE) => {
            let (x, y) = lparam_xy(lp);
            app.on_quick_mouse_move(x, y);
        }
        (ROLE_QUICK, WM_MOUSELEAVE) => app.on_quick_mouse_leave(),
        (ROLE_QUICK, WM_LBUTTONDOWN) => {
            let (x, y) = lparam_xy(lp);
            app.on_quick_left_down(x, y);
        }
        (ROLE_QUICK, WM_LBUTTONUP) => {
            let (x, y) = lparam_xy(lp);
            app.on_quick_left_up(x, y);
        }
        (ROLE_QUICK, WM_CAPTURECHANGED | WM_CANCELMODE) => app.on_quick_capture_lost(),
        (ROLE_QUICK, WM_RBUTTONUP) => {
            if app.quick_page != QuickPage::Main {
                app.open_quick_subpage(QuickPage::Main);
            }
        }
        (ROLE_QUICK, WM_MOUSEWHEEL) => {
            let delta = ((wp.0 >> 16) & 0xFFFF) as i16;
            app.on_quick_wheel(delta);
        }

        // Liquid Glass Start Menu events
        (ROLE_START_MENU, WM_MOUSEMOVE) => {
            let (x, y) = lparam_xy(lp);
            app.on_startmenu_mouse_move(x, y);
        }
        (ROLE_START_MENU, WM_MOUSELEAVE) => app.on_startmenu_mouse_leave(),
        (ROLE_START_MENU, WM_LBUTTONUP) => {
            let (x, y) = lparam_xy(lp);
            app.on_startmenu_click(x, y);
        }

        // Multi-Window Title List events
        (ROLE_WINLIST, WM_MOUSEMOVE) => {
            let (x, y) = lparam_xy(lp);
            app.on_winlist_mouse_move(x, y);
        }
        (ROLE_WINLIST, WM_MOUSELEAVE) => app.on_winlist_mouse_leave(),
        (ROLE_WINLIST, WM_LBUTTONUP) => {
            let (x, y) = lparam_xy(lp);
            app.on_winlist_click(x, y);
        }

        // Liquid Glass Notification + Lunar Calendar + Focus events
        (ROLE_NOTIFY_CAL, WM_MOUSEMOVE) => {
            let (x, y) = lparam_xy(lp);
            app.on_notify_mouse_move(x, y);
        }
        (ROLE_NOTIFY_CAL, WM_MOUSELEAVE) => app.on_notify_mouse_leave(),
        (ROLE_NOTIFY_CAL, WM_LBUTTONUP) => {
            let (x, y) = lparam_xy(lp);
            app.on_notify_click(x, y);
        }
        (ROLE_NOTIFY_CAL, WM_MOUSEWHEEL) => {
            let delta = ((wp.0 >> 16) & 0xFFFF) as i16;
            app.on_notify_wheel(delta);
        }
        (ROLE_TRAY | ROLE_START_MENU | ROLE_WINLIST | ROLE_NOTIFY_CAL, WM_CANCELMODE) => {
            app.enforce_cursor_leave_guard();
        }
        _ => {}
    }
}

unsafe extern "system" fn hit_wndproc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let handled = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Option<LRESULT> {
        if msg == WM_MOUSEACTIVATE {
            return Some(LRESULT(MA_NOACTIVATE as isize));
        }
        if msg == WM_QUERYENDSESSION {
            // The session can still be cancelled by the user or another application.
            return Some(LRESULT(1));
        }
        let role = ROLES.with(|r| {
            r.try_borrow()
                .ok()
                .and_then(|map| map.get(&(h.0 as isize)).copied())
                .unwrap_or(ROLE_CTRL)
        });

        APP.with(|cell| {
            let Ok(mut guard) = cell.try_borrow_mut() else {
                // Emergency teardown if Windows is logging off/shutting down while a nested modal
                // loop (e.g. TrackPopupMenu) currently holds APP borrowed.
                if role == ROLE_CTRL && controller_is_ending(msg, wp) {
                    hotkeys::stop();
                    notify_cal::restore_dnd_on_exit();
                    taskbar::restore(false);
                    return;
                }
                let tb_msg = TASKBAR_CREATED_MSG.load(std::sync::atomic::Ordering::Acquire);
                if should_queue_during_reentrancy(msg, tb_msg) {
                    let queued = PENDING_INPUT.with(|q| {
                        if let Ok(mut v) = q.try_borrow_mut() {
                            if v.len() < 64 {
                                v.push((role, msg, wp, lp));
                                return true;
                            }
                        }
                        false
                    });
                    if queued {
                        let _ = windows::Win32::UI::WindowsAndMessaging::PostMessageW(h, WM_DRAIN_INPUT, WPARAM(0), LPARAM(0));
                    } else if msg == WM_DROPFILES {
                        DragFinish(HDROP(wp.0 as *mut _));
                    }
                }
                return;
            };
            let Some(app) = guard.as_mut() else { return };

            if msg != WM_DRAIN_INPUT {
                dispatch_app_event(app, role, msg, wp, lp);
            }
            loop {
                let next = PENDING_INPUT.with(|q| {
                    q.try_borrow_mut()
                        .ok()
                        .and_then(|mut v| if v.is_empty() { None } else { Some(v.remove(0)) })
                });
                let Some((pr, pm, pw, pl)) = next else { break };
                dispatch_app_event(app, pr, pm, pw, pl);
            }
        });

        None
    }));
    if let Ok(Some(res)) = handled {
        return res;
    }
    DefWindowProcW(h, msg, wp, lp)
}

fn run_smoke_test() -> i32 {
    let _com = sysctl::ComGuard::init_sta();
    let result = (|| -> Result<(), String> {
        let mut app = App::new(true).map_err(|e| format!("App::new failed: {e}"))?;
        let mon = app.display.rect;
        let dpi = app.display.scale;
        let exp_right = mon.right - (RIGHT_GAP_DIP * dpi).round() as i32;
        let exp_bottom = mon.bottom - (BOTTOM_GAP_DIP * dpi).round() as i32;
        if app.geom.tray_rect.right != exp_right || app.geom.tray_rect.bottom != exp_bottom {
            return Err("Right-corner capsule anchor mismatch".into());
        }
        app.render_dock();
        app.update_dock_tooltip(Some((app.geom.dock_rect.right as f32, "DeepSeek Harness".to_string())));
        app.hide_dock_tooltip();
        app.render_tray_capsule();
        // Smoke-test Quick Control Main + Wi-Fi + Bluetooth sub-pages
        app.open_flyout = OpenFlyout::QuickControl;
        app.quick_page = QuickPage::Main;
        app.layout_flyouts(true);
        app.render_quick_flyout();
        app.quick_page = QuickPage::Wifi;
        app.layout_flyouts(true);
        app.render_quick_flyout();
        app.quick_page = QuickPage::Bluetooth;
        app.layout_flyouts(true);
        app.render_quick_flyout();
        // Also smoke-test live wpndatabase.db + compact dual-card notification/calendar + 2-col Win+X
        app.open_flyout = OpenFlyout::NotifyCalendar;
        app.notices = notify_cal::load_notifications();
        app.cal_expanded = true;
        app.layout_flyouts(true);
        app.render_notify_calendar();
        app.open_flyout = OpenFlyout::StartMenu;
        app.layout_flyouts(true);
        app.render_start_menu();
        app.close_flyout();
        let st_now: SYSTEMTIME = unsafe { GetLocalTime() };
        let lunar_now = notify_cal::lunar_label(st_now.wYear as i32, st_now.wMonth as u32, st_now.wDay as u32);
        let live_bright = sysctl::read_brightness();
        let wifi_nets = sysctl::scan_wifi_networks(false);
        let bt_devs = sysctl::list_bluetooth_devices();
        let names: Vec<String> = app
            .items
            .iter()
            .map(|i| format!("{}({}{})", i.name, if i.pinned { "P" } else { "R" }, i.windows.len()))
            .collect();
        println!(
            "SMOKE_OK variant=A dpi={:.2} mon={}x{} dock_items={} icon_dip={:.1} items=[{}] tray_rect=({},{},{},{}) ime={} vol={:.0}% bright={:?} wifi_nets={} bt_devs={} notices={} lunar={}",
            dpi,
            app.display.width_px(),
            app.display.height_px(),
            app.items.len(),
            app.geom.icon_dip,
            names.join(", "),
            app.geom.tray_rect.left,
            app.geom.tray_rect.top,
            app.geom.tray_rect.right,
            app.geom.tray_rect.bottom,
            app.ime_state.label(),
            app.sys_state.volume * 100.0,
            live_bright,
            wifi_nets.len(),
            bt_devs.len(),
            app.notices.len(),
            lunar_now,
        );
        Ok(())
    })();
    // All App COM resources (GlassSurface, SharedBackdrop, DirectWriteCache) were dropped at the
    // end of the closure above; release the shared D3D11/DComp core before ComGuard calls CoUninitialize().
    gpu::release_shared_gpu();
    drop(_com);
    match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("SMOKE_FAIL: {e}");
            1
        }
    }
}

fn find_companion_exe_in(
    dock_dir: &std::path::Path,
    env_override: Option<&str>,
    standalone_folder: &str,
    exe_names: &[&str],
) -> Option<std::path::PathBuf> {
    // 1. Optional explicit override (must be an existing non-UNC local file)
    if let Some(raw) = env_override.map(str::trim).filter(|s| !s.is_empty()) {
        if !config::is_unc_or_device_path(raw) {
            let p = std::path::PathBuf::from(raw);
            if p.is_absolute() && p.is_file() {
                return Some(p);
            }
        }
    }
    // 2. Decoupled standalone sibling directory (e.g. `dist\MacExplorer\MacExplorer.exe`)
    if let Some(parent) = dock_dir.parent() {
        let sibling_dir = parent.join(standalone_folder);
        for name in exe_names {
            let p = sibling_dir.join(name);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    // 3. Isolated per-app subfolder under dock dir (`<dock_dir>\apps\MacExplorer\MacExplorer.exe`)
    let app_subdir = dock_dir.join("apps").join(standalone_folder);
    for name in exe_names {
        let p = app_subdir.join(name);
        if p.is_file() {
            return Some(p);
        }
    }
    // 4. Legacy co-located fallback (`<dock_dir>\MacExplorer.exe`)
    for name in exe_names {
        let p = dock_dir.join(name);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

fn find_mactaskmgr_exe() -> Option<std::path::PathBuf> {
    let dir = std::env::current_exe().ok()?.parent()?.to_path_buf();
    let env_ov = std::env::var("MACDOCK_TASKMGR_EXE").ok();
    find_companion_exe_in(
        &dir,
        env_ov.as_deref(),
        "MacTaskMgr",
        &["MacTaskMgr.exe", "mactaskmgr.exe"],
    )
}

fn prewarm_companions_standby() {
    if SHUTTING_DOWN.load(Ordering::Acquire) {
        return;
    }
    if let Some(exe) = find_macexplorer_exe() {
        let pipe = macdock_ipc::pipe::pipe_path("MacExplorer");
        if !SHUTTING_DOWN.load(Ordering::Acquire)
            && macdock_ipc::pipe::try_send(&pipe, &macdock_ipc::pipe::IpcCommand::Ping, 10).is_err()
            && !SHUTTING_DOWN.load(Ordering::Acquire)
        {
            shell::spawn_exe_direct(&exe.to_string_lossy(), Some("--standby"));
        }
    }
    if SHUTTING_DOWN.load(Ordering::Acquire) {
        return;
    }
    if let Some(exe) = find_mactaskmgr_exe() {
        let pipe = macdock_ipc::pipe::pipe_path("MacTaskMgr");
        if !SHUTTING_DOWN.load(Ordering::Acquire)
            && macdock_ipc::pipe::try_send(&pipe, &macdock_ipc::pipe::IpcCommand::Ping, 10).is_err()
            && !SHUTTING_DOWN.load(Ordering::Acquire)
        {
            shell::spawn_exe_direct(&exe.to_string_lossy(), Some("--standby"));
        }
    }
}

fn launch_mactaskmgr_or_stock() {
    unsafe {
        let _ = AllowSetForegroundWindow(ASFW_ANY);
    }
    let pipe = macdock_ipc::pipe::pipe_path("MacTaskMgr");
    if macdock_ipc::pipe::try_send(&pipe, &macdock_ipc::pipe::IpcCommand::Activate, 80).is_ok() {
        return;
    }
    if let Some(exe) = find_mactaskmgr_exe() {
        shell::spawn_exe_direct(&exe.to_string_lossy(), None);
    } else {
        shell::launch(&resolve_system_binary("taskmgr.exe", false));
    }
}

fn find_macexplorer_exe() -> Option<std::path::PathBuf> {
    let dir = std::env::current_exe().ok()?.parent()?.to_path_buf();
    let env_ov = std::env::var("MACDOCK_EXPLORER_EXE").ok();
    find_companion_exe_in(
        &dir,
        env_ov.as_deref(),
        "MacExplorer",
        &["MacExplorer.exe", "macexplorer.exe"],
    )
}

fn dock_hit_index_for_geom(geom: &BarGeometry, dpi: f32, item_count: usize, lx: f32) -> isize {
    let pad_x = geom.pad_x_dip * dpi;
    let stride = (geom.slot_dip + geom.gap_dip) * dpi;
    if !stride.is_finite() || stride <= 0.0 || !lx.is_finite() {
        return DOCK_IDX_START;
    }
    let has_more = item_count > geom.visible_apps;
    let total = 2 + geom.visible_apps + usize::from(has_more);
    let raw = ((lx - pad_x + geom.gap_dip * dpi * 0.5) / stride).floor() as isize;
    let slot = raw.clamp(0, total as isize - 1);
    if slot == 0 {
        DOCK_IDX_START
    } else if slot == total as isize - 1 {
        DOCK_IDX_TRASH
    } else if has_more && slot == total as isize - 2 {
        DOCK_IDX_MORE
    } else {
        slot - 1
    }
}

fn explorer_image_supports_recycle_bin(exe: &std::path::Path) -> bool {
    use std::os::windows::ffi::OsStrExt;
    use std::sync::LazyLock;
    use std::time::SystemTime;
    use windows::core::{Owned, PCWSTR};
    use windows::Win32::System::LibraryLoader::{
        FindResourceW, LoadLibraryExW, LOAD_LIBRARY_AS_DATAFILE, LOAD_LIBRARY_AS_IMAGE_RESOURCE,
    };

    let Some(exe_str) = exe.to_str() else {
        return false;
    };
    if exe_str.is_empty()
        || config::is_unc_or_device_path(exe_str)
        || exe_str.chars().any(|c| c.is_control())
    {
        return false;
    }

    type CacheKey = (std::path::PathBuf, u64, Option<SystemTime>);
    static CACHE: LazyLock<Mutex<Option<(CacheKey, bool)>>> = LazyLock::new(|| Mutex::new(None));

    let stamp = std::fs::metadata(exe).ok().map(|m| (exe.to_path_buf(), m.len(), m.modified().ok()));
    if let Some(ref key) = stamp {
        if let Ok(guard) = CACHE.lock() {
            if let Some((ref cached_key, supported)) = *guard {
                if cached_key == key {
                    return supported;
                }
            }
        }
    }

    let path: Vec<_> = exe.as_os_str().encode_wide().chain(Some(0)).collect();
    let probe = unsafe {
        // LOAD_LIBRARY_AS_DATAFILE | LOAD_LIBRARY_AS_IMAGE_RESOURCE maps the PE image purely for
        // resource inspection (no DllMain execution, no DLL import resolution, proper section alignment).
        // `Owned<HMODULE>` guarantees `FreeLibrary` runs on every return or unwind path.
        match LoadLibraryExW(
            PCWSTR(path.as_ptr()),
            None,
            LOAD_LIBRARY_AS_DATAFILE | LOAD_LIBRARY_AS_IMAGE_RESOURCE,
        ) {
            Ok(module) => {
                let module = Owned::new(module);
                Some(!FindResourceW(*module, macdock_ipc::pipe::EXPLORER_RECYCLE_BIN, w!("MACDOCK_FEATURE")).is_invalid())
            }
            // Do not permanently cache transient LoadLibraryExW failures (e.g. AV scan / sharing violation).
            Err(_) => None,
        }
    };
    if let (Some(key), Some(supported)) = (stamp, probe) {
        if let Ok(mut guard) = CACHE.lock() {
            *guard = Some((key, supported));
        }
    }
    probe.unwrap_or(false)
}

fn should_spawn_macexplorer_recycle_bin(running_probe: Option<bool>, ipc_sent: bool) -> bool {
    if ipc_sent {
        return false;
    }
    // Only suppress spawning when an older running MacExplorer explicitly reported no recycle-bin support.
    // If no instance was running (None) OR a supported instance exited before IPC completed (Some(true)),
    // fall through to launching MacExplorer.exe --recycle-bin.
    running_probe != Some(false)
}

fn launch_macexplorer_recycle_bin() {
    unsafe {
        let _ = AllowSetForegroundWindow(ASFW_ANY);
    }
    let running_probe = macdock_ipc::pipe::running_explorer_supports_recycle_bin();
    let ipc_sent = if running_probe == Some(true) {
        let cmd = macdock_ipc::pipe::IpcCommand::OpenRecycleBin { new_tab: true };
        macdock_ipc::pipe::try_send(&macdock_ipc::pipe::pipe_path("MacExplorer"), &cmd, 80).is_ok()
    } else {
        false
    };
    if ipc_sent {
        return;
    }
    if should_spawn_macexplorer_recycle_bin(running_probe, ipc_sent) {
        if let Some(exe) = find_macexplorer_exe().filter(|p| explorer_image_supports_recycle_bin(p)) {
            shell::spawn_exe_direct(&exe.to_string_lossy(), Some("--recycle-bin"));
            return;
        }
    }
    shell::open_native_recycle_bin();
}

fn launch_dock_target(target: &str) {
    if shell::is_windows_explorer_target(target) {
        launch_macexplorer_or_stock(None);
    } else if config::is_safe_pinned_target(target) {
        shell::launch(target);
    }
}

fn launch_macexplorer_or_stock(path: Option<&str>) {
    unsafe {
        let _ = AllowSetForegroundWindow(ASFW_ANY);
    }
    let safe_path = path.filter(|s| !s.is_empty() && !s.chars().any(|c| c.is_control()) && !config::is_unc_or_device_path(s));
    let pipe = macdock_ipc::pipe::pipe_path("MacExplorer");
    let cmd = macdock_ipc::pipe::IpcCommand::OpenPath {
        path: safe_path.unwrap_or("").to_string(),
        new_tab: true,
    };
    if macdock_ipc::pipe::try_send(&pipe, &cmd, 80).is_ok() {
        return;
    }
    if let Some(exe) = find_macexplorer_exe() {
        let exe_s = exe.to_string_lossy();
        let quoted = safe_path.and_then(quote_windows_arg);
        shell::spawn_exe_direct(&exe_s, quoted.as_deref());
    } else {
        let explorer = resolve_system_binary("explorer.exe", true);
        let quoted = safe_path.and_then(quote_windows_arg);
        shell::spawn_exe_direct(&explorer, quoted.as_deref());
    }
}

fn quit_running_instance() -> bool {
    unsafe {
        let Ok(hwnd) = FindWindowW(w!("WinBarACtrl"), None) else {
            return false;
        };
        if hwnd.0.is_null() {
            return false;
        }
        let _ = PostMessageW(hwnd, WM_CLOSE, WPARAM(0), LPARAM(0));
        let deadline = Instant::now() + Duration::from_millis(2500);
        while Instant::now() < deadline {
            if !IsWindow(hwnd).as_bool() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(40));
        }
        !IsWindow(hwnd).as_bool()
    }
}

fn acquire_instance(name: windows::core::PCWSTR) -> windows::core::Result<Option<OwnedHandle>> {
    let mutex = unsafe { CreateMutexW(None, false, name) }?;
    let status = unsafe { windows::Win32::Foundation::GetLastError() };
    let handle = unsafe { OwnedHandle::from_raw_handle(mutex.0) };
    Ok((status != windows::Win32::Foundation::ERROR_ALREADY_EXISTS).then_some(handle))
}

/// Restrict process-wide DLL resolution to `%SystemRoot%\System32` and remove CWD from the legacy
/// DLL search order. `MacDock.exe` ships with zero sibling DLLs, so this prevents DLL sideloading
/// from the launch directory or inherited working directory when Shell/COM/DirectWrite/SQLite/WMI
/// delay-load system libraries.
fn harden_dll_search_order() {
    use windows::Win32::System::LibraryLoader::{
        SetDefaultDllDirectories, SetDllDirectoryW, LOAD_LIBRARY_SEARCH_SYSTEM32,
    };
    unsafe {
        let _ = SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32);
        let _ = SetDllDirectoryW(w!(""));
    }
}

fn main() {
    harden_dll_search_order();
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--portable") {
        config::enable_portable_mode();
    }
    if args.iter().any(|a| a == "--quit") {
        let stopped = quit_running_instance();
        println!("WinBarA: quit signal sent (stopped={stopped}).");
        return;
    }
    if args.iter().any(|a| a == "--autostart-on") {
        let ok = config::set_autostart_enabled(true);
        println!("WinBarA: autostart enabled={ok}.");
        return;
    }
    if args.iter().any(|a| a == "--autostart-off") {
        let ok = config::set_autostart_enabled(false);
        println!("WinBarA: autostart disabled={ok}.");
        return;
    }
    if let Some(code) = takeover::handle_cli_args(&args) {
        if code != 0 {
            std::process::exit(code);
        }
        return;
    }
    if args.iter().any(|a| a == "--restore") {
        let no_elevate = args.iter().any(|a| a == "--no-elevate");
        let stopped = quit_running_instance();
        tray::restore_on_panic();
        let taskbar_restored = taskbar::restore(true);
        // Each owner must validate and consume its own snapshots. Generic replay could
        // remove half of an Explorer association before its other value was restored.
        let restored = takeover::emergency_disable_all_l2(!no_elevate, false);
        let still_running = !stopped && unsafe { FindWindowW(w!("WinBarACtrl"), None) }.is_ok();
        if still_running {
            eprintln!("WinBarA: running instance did not exit; retry --restore.");
        }
        if !taskbar_restored {
            eprintln!("WinBarA: Windows taskbar restore failed; retry after Explorer is ready.");
        }
        if still_running || !taskbar_restored || !restored {
            std::process::exit(1);
        }
        println!("WinBarA: native Windows taskbar restored.");
        return;
    }
    if let Some(pos) = args
        .iter()
        .position(|a| a == "--generate-ifeo-recovery" || a.starts_with("--generate-ifeo-recovery="))
    {
        let custom_out = args
            .get(pos)
            .and_then(|a| a.strip_prefix("--generate-ifeo-recovery="))
            .map(std::path::PathBuf::from)
            .or_else(|| {
                args.get(pos + 1)
                    .filter(|next| !next.starts_with('-'))
                    .map(std::path::PathBuf::from)
            });
        let out_path = custom_out.unwrap_or_else(|| {
            std::env::current_exe()
                .ok()
                .and_then(|p| p.parent().map(|d| d.join(macdock_ipc::ifeo::OFFLINE_RECOVERY_REG_FILENAME)))
                .unwrap_or_else(|| std::path::PathBuf::from(macdock_ipc::ifeo::OFFLINE_RECOVERY_REG_FILENAME))
        });
        match macdock_ipc::ifeo::write_offline_recovery_reg(&out_path) {
            Ok(()) => {
                println!(
                    "WinBarA: offline IFEO recovery script written to {}",
                    out_path.display()
                );
            }
            Err(e) => {
                eprintln!(
                    "WinBarA: failed to write offline IFEO recovery script to {}: {e}",
                    out_path.display()
                );
                std::process::exit(1);
            }
        }
        return;
    }
    if args.iter().any(|a| a == "--smoke-test") {
        std::process::exit(run_smoke_test());
    }

    // Safe-Mode bypass (SM_CLEANBOOT != 0): never hide taskbar or hook keyboard in Windows Safe Mode.
    if macdock_ipc::safety::is_safe_mode() {
        tray::restore_on_panic();
        taskbar::restore(true);
        eprintln!("WinBarA: Windows Safe Mode detected; skipping shell hooks and restoring native taskbar.");
        return;
    }

    // Duplicate launches must never register as crashes or restore a running Dock's taskbar.
    let _instance = match acquire_instance(w!("Local\\WinBarA_BalancedLiquidGlass_Mutex")) {
        Ok(Some(handle)) => handle,
        Ok(None) => return,
        Err(e) => {
            eprintln!("WinBarA: could not acquire instance mutex: {e}");
            return;
        }
    };

    // Persistent crash-loop watchdog (boot_guard.json): auto-rollback if >=3 unclean starts in 60s.
    let mut boot_guard = config::data_dir().map(|d| macdock_ipc::safety::BootGuard::new(&d));
    if let Some(ref mut g) = boot_guard {
        if let macdock_ipc::safety::BootDecision::CrashLoopRollback { recent_failures } = g.record_startup() {
            tray::restore_on_panic();
            taskbar::restore(true);
            eprintln!(
                "WinBarA: detected {recent_failures} consecutive unclean startups in 60s; restored native taskbar."
            );
            return;
        }
    }

    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        notify_cal::restore_dnd_on_exit();
        tray::restore_on_panic();
        taskbar::restore(false);
        prev_hook(info);
    }));

    let _com = sysctl::ComGuard::init_sta();

    let mut app = match App::new(false) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("WinBarA init error: {e}");
            taskbar::restore(false);
            gpu::release_shared_gpu();
            return;
        }
    };
    app.boot_guard = boot_guard;

    APP.with(|slot| *slot.borrow_mut() = Some(app));
    APP.with(|slot| {
        if let Some(a) = slot.borrow_mut().as_mut() {
            a.start_live();
        }
    });

    let mut msg = MSG::default();
    unsafe {
        while GetMessageW(&mut msg, HWND::default(), 0, 0).0 > 0 {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    // Drop App (and all GlassSurface / SharedBackdrop / DirectWriteCache COM interfaces)
    // and the shared D3D11/DComp device BEFORE `_com` calls `clear_audio_cache()` + `CoUninitialize()`.
    APP.with(|slot| {
        if let Some(mut a) = slot.borrow_mut().take() {
            a.shutdown();
        }
    });
    gpu::release_shared_gpu();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn in_flight_guard_throttles_rapid_clicks_and_releases_on_drop() {
        static FLAG_A: AtomicBool = AtomicBool::new(false);
        static FLAG_B: AtomicBool = AtomicBool::new(false);

        let g1 = InFlightGuard::try_acquire(&FLAG_A).expect("first click must acquire guard");
        assert!(
            InFlightGuard::try_acquire(&FLAG_A).is_none(),
            "rapid overlapping click on same flag must be throttled"
        );
        // Independent operation flag must not be blocked.
        let gb = InFlightGuard::try_acquire(&FLAG_B).expect("independent flag must acquire");
        drop(gb);
        assert!(InFlightGuard::try_acquire(&FLAG_B).is_some());

        // Simulating a failed thread spawn that drops the closure owning the guard releases the flag.
        let release_on_closure_drop = move || {
            let _owned = g1;
        };
        drop(release_on_closure_drop);
        assert!(
            InFlightGuard::try_acquire(&FLAG_A).is_some(),
            "dropping guard must release flag for subsequent clicks"
        );
    }

    #[test]
    fn session_query_and_cancel_keep_the_controller_running() {
        assert!(!controller_is_ending(WM_QUERYENDSESSION, WPARAM(0)));
        assert!(!controller_is_ending(WM_ENDSESSION, WPARAM(0)));
        assert!(controller_is_ending(WM_ENDSESSION, WPARAM(1)));
        assert!(controller_is_ending(WM_DESTROY, WPARAM(0)));
    }

    #[test]
    fn overflow_click_resolution_bounds_checks_stale_pressed_indices() {
        let cells = vec![
            (10usize, RectF { x: 0.0, y: 0.0, w: 32.0, h: 32.0 }),
            (20usize, RectF { x: 36.0, y: 0.0, w: 32.0, h: 32.0 }),
        ];
        // Direct hit resolves the matching raw icon index
        assert_eq!(resolve_overflow_click_raw_idx(&cells, 10.0, 10.0, false, None), Some(10));
        // Valid pressed fallback when cursor drifted outside rect
        assert_eq!(resolve_overflow_click_raw_idx(&cells, 999.0, 999.0, false, Some(1)), Some(20));
        // Stale out-of-bounds pressed index after icons vanished must return None instead of panicking
        assert_eq!(resolve_overflow_click_raw_idx(&cells, 999.0, 999.0, false, Some(5)), None);
        assert_eq!(resolve_overflow_click_raw_idx(&[], 10.0, 10.0, false, Some(0)), None);
        // Right-click never falls back to stale left-pressed index
        assert_eq!(resolve_overflow_click_raw_idx(&cells, 999.0, 999.0, true, Some(0)), None);
    }

    #[test]
    fn capture_loss_messages_are_queued_during_reentrancy() {
        assert!(should_queue_during_reentrancy(WM_CAPTURECHANGED, 0));
        assert!(should_queue_during_reentrancy(WM_CANCELMODE, 0));
    }

    #[test]
    fn duplicate_instances_are_rejected_until_the_original_exits() {
        let name = shell::wide(&format!(r"Local\MacDock_Test_{}", std::process::id()));
        let name_ptr = windows::core::PCWSTR(name.as_ptr());
        let first = acquire_instance(name_ptr).unwrap().unwrap();
        for _ in 0..3 {
            assert!(acquire_instance(name_ptr).unwrap().is_none());
        }
        drop(first);
        assert!(acquire_instance(name_ptr).unwrap().is_some());
    }

    #[test]
    fn companion_exe_prefers_standalone_sibling_and_rejects_unc_override() {
        let root = std::env::temp_dir().join(format!("macdock_companion_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dock_dir = root.join("MacDock-v0.1.0-portable");
        let sibling_dir = root.join("MacExplorer");
        std::fs::create_dir_all(&dock_dir).unwrap();
        std::fs::create_dir_all(&sibling_dir).unwrap();

        let colocated = dock_dir.join("MacExplorer.exe");
        let standalone = sibling_dir.join("MacExplorer.exe");
        std::fs::write(&colocated, b"old").unwrap();
        assert_eq!(
            find_companion_exe_in(&dock_dir, None, "MacExplorer", &["MacExplorer.exe"]),
            Some(colocated)
        );

        // Standalone sibling dir takes precedence so Explorer can update independently of MacDock.
        std::fs::write(&standalone, b"new").unwrap();
        assert_eq!(
            find_companion_exe_in(&dock_dir, None, "MacExplorer", &["MacExplorer.exe"]),
            Some(standalone.clone())
        );

        // UNC env override is strictly rejected.
        assert_eq!(
            find_companion_exe_in(
                &dock_dir,
                Some(r"\\evil\share\MacExplorer.exe"),
                "MacExplorer",
                &["MacExplorer.exe"],
            ),
            Some(standalone)
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn compact_overflow_flyout_dimensions_stay_trim() {
        let (w8, h8, cols8, rows8) = overflow_grid_metrics(8);
        assert_eq!((cols8, rows8), (4, 2));
        assert_eq!((w8, h8), (164.0, 88.0));

        let (w3, h3, cols3, rows3) = overflow_grid_metrics(3);
        assert_eq!((cols3, rows3), (3, 1));
        assert_eq!((w3, h3), (126.0, 50.0));
    }

    #[test]
    fn dock_hit_index_maps_start_apps_and_rightmost_trash_without_divider() {
        let mon = RECT { left: 0, top: 0, right: 1920, bottom: 1080 };
        let g = compute_bar_geometry(mon, 1.0, 4, 204.0);
        let stride = g.slot_dip + g.gap_dip;
        assert_eq!(dock_hit_index_for_geom(&g, 1.0, 4, g.pad_x_dip + g.slot_dip * 0.5), DOCK_IDX_START);
        for i in 0..4isize {
            let cx = g.pad_x_dip + (i + 1) as f32 * stride + g.slot_dip * 0.5;
            assert_eq!(dock_hit_index_for_geom(&g, 1.0, 4, cx), i);
        }
        let trash_cx = g.pad_x_dip + 5.0 * stride + g.slot_dip * 0.5;
        assert_eq!(dock_hit_index_for_geom(&g, 1.0, 4, trash_cx), DOCK_IDX_TRASH);
    }

    #[test]
    fn variant_a_geometry_keeps_clock_capsule_anchored_bottom_right() {
        let mon = RECT { left: 0, top: 0, right: 1920, bottom: 1080 };
        let g = compute_bar_geometry(mon, 1.0, 6, 204.0);
        assert_eq!(g.tray_rect.right, 1920 - 16);
        assert_eq!(g.tray_rect.bottom, 1080 - 12);
        assert_eq!(g.tray_rect.bottom - g.tray_rect.top, 52);
        assert_eq!(g.dock_rect.bottom, g.tray_rect.bottom);
        assert!((g.icon_dip - 36.0).abs() < 0.01);
        assert!(g.dock_rect.right + 16 <= g.tray_rect.left);
    }

    #[test]
    fn many_apps_trigger_smooth_shrink_without_colliding_with_right_capsule() {
        let mon = RECT { left: 0, top: 0, right: 1920, bottom: 1080 };
        let g = compute_bar_geometry(mon, 1.0, 32, 204.0);
        assert!(g.icon_dip < 36.0 && g.icon_dip >= 24.0 - 0.1);
        assert!(g.dock_rect.right + 16 <= g.tray_rect.left);
        assert_eq!(g.tray_rect.right, 1920 - 16);
    }

    #[test]
    fn high_dpi_dock_keeps_more_and_trash_inside_the_reserved_width() {
        for (width, scale, count) in [(1920, 2.0, 36), (1280, 1.5, 30), (1920, 1.5, 50), (1366, 1.75, 80)] {
            let mon = RECT { left: -width, top: 0, right: 0, bottom: 1080 };
            let g = compute_bar_geometry(mon, scale, count, 204.0);
            assert!(g.dock_rect.left >= mon.left);
            assert!(g.dock_rect.right + (16.0 * scale).round() as i32 <= g.tray_rect.left);
            assert!(g.visible_apps > 0 && g.visible_apps < count);
            let center = |slot: usize| {
                (g.pad_x_dip + slot as f32 * (g.slot_dip + g.gap_dip) + g.slot_dip * 0.5) * scale
            };
            let more = center(g.visible_apps + 1);
            let trash = center(g.visible_apps + 2);
            assert!(trash < (g.dock_rect.right - g.dock_rect.left) as f32);
            assert_eq!(dock_hit_index_for_geom(&g, scale, count, more), DOCK_IDX_MORE);
            assert_eq!(dock_hit_index_for_geom(&g, scale, count, trash), DOCK_IDX_TRASH);
        }
    }

    #[test]
    fn drag_reorder_moves_items_cleanly() {
        let mut items = vec!["A", "B", "C", "D"];
        reorder_vec(&mut items, 0, 2);
        assert_eq!(items, vec!["B", "C", "A", "D"]);
        reorder_vec(&mut items, 3, 1);
        assert_eq!(items, vec!["B", "D", "C", "A"]);
    }

    #[test]
    fn tooltip_surface_reserves_full_shadow_padding_on_all_four_edges() {
        let mon = RECT { left: 0, top: 0, right: 2560, bottom: 1440 };
        for &dpi in &[1.0f32, 1.25, 1.5, 2.0] {
            let pill_w = (150.0 * dpi).round();
            let pill_h = (24.0 * dpi).round();
            let dock_top = mon.bottom - ((BOTTOM_GAP_DIP + PLATE_H_DIP) * dpi).round() as i32;
            // Hover rightmost icon on a small dock with a wide title ("DeepSeek Harness")
            let (wx, wy, ww, wh, tip_pad) =
                compute_tooltip_window_rect(mon, dock_top, 1450.0, pill_w, pill_h, dpi);
            let max_shadow_px = 30.0 * dpi * TOOLTIP_SHADOW_SCALE;
            assert!(
                tip_pad > max_shadow_px + 2.0 * dpi,
                "dpi={dpi}: tip_pad={tip_pad} must exceed max_shadow_px={max_shadow_px}"
            );
            assert_eq!(ww as f32, pill_w + tip_pad * 2.0);
            assert_eq!(wh as f32, pill_h + tip_pad * 2.0);
            // Centered horizontally over the hovered icon even near the dock right edge
            let pill_cx = wx as f32 + tip_pad + pill_w * 0.5;
            assert!((pill_cx - 1450.0).abs() <= 1.0);
            // Pill stays cleanly above dock_top with 10dp gap
            let pill_bottom = wy as f32 + tip_pad + pill_h;
            assert!((dock_top as f32 - pill_bottom - 10.0 * dpi).abs() <= 1.5);
            // Even when icon is at far right monitor edge, window still keeps symmetric padding
            let (rx, _, rww, _, rpad) =
                compute_tooltip_window_rect(mon, dock_top, mon.right as f32 - 12.0, pill_w, pill_h, dpi);
            assert_eq!(rww as f32, pill_w + rpad * 2.0);
            assert!(rx as f32 + rpad + pill_w <= mon.right as f32);
        }
    }

    #[test]
    fn slider_frac_aligns_thumb_travel_edges() {
        let r = RectF { x: 40.0, y: 100.0, w: 200.0, h: 28.0 };
        let dpi = 1.5;
        let thumb_r = 9.0 * dpi;
        assert!((slider_frac_from_x(r.x + thumb_r, r, dpi) - 0.0).abs() < 1e-4);
        assert!((slider_frac_from_x(r.x + r.w - thumb_r, r, dpi) - 1.0).abs() < 1e-4);
        assert!((slider_frac_from_x(r.x + r.w * 0.5, r, dpi) - 0.5).abs() < 1e-4);
    }

    #[test]
    fn multi_window_cycle_advances_round_robin() {
        let wins = vec![
            WindowEntry { hwnd: HWND(std::ptr::dangling_mut()), title: "W1".into(), active: false },
            WindowEntry { hwnd: HWND(2 as *mut _), title: "W2".into(), active: true },
            WindowEntry { hwnd: HWND(3 as *mut _), title: "W3".into(), active: false },
        ];
        assert_eq!(pick_cycle_window(&wins), Some(HWND(3 as *mut _)));
        let inactive = vec![
            WindowEntry { hwnd: HWND(std::ptr::dangling_mut()), title: "W1".into(), active: false },
            WindowEntry { hwnd: HWND(2 as *mut _), title: "W2".into(), active: false },
        ];
        assert_eq!(pick_cycle_window(&inactive), Some(HWND(std::ptr::dangling_mut())));
    }

    #[test]
    fn dock_items_diff_detects_active_and_title_changes() {
        let make = |title: &str, active: bool| {
            vec![DockItem {
                key: "exe_name:code.exe".into(),
                target: "code.exe".into(),
                name: "VS Code".into(),
                pinned: true,
                windows: vec![WindowEntry {
                    hwnd: HWND(42 as *mut _),
                    title: title.into(),
                    active,
                }],
                icon_crisp_hash: 1,
                icon_crisp: None,
                icon_hi_hash: 2,
                icon_hi: None,
                hover_t: 0.0,
            }]
        };
        let a = make("main.rs", true);
        let b = make("main.rs", true);
        let c = make("gpu.rs", true);
        let d = make("main.rs", false);
        assert!(dock_items_visually_equal(&a, &b));
        assert!(!dock_items_visually_equal(&a, &c));
        assert!(!dock_items_visually_equal(&a, &d));
    }

    #[test]
    fn windows_arg_quoting_prevents_quote_and_backslash_breakout_and_unc() {
        assert_eq!(quote_windows_arg(r"C:\Users\Demo\Docs").as_deref(), Some("\"C:\\Users\\Demo\\Docs\""));
        // Trailing backslash must be doubled so it doesn't escape the closing quote
        assert_eq!(quote_windows_arg(r"C:\Users\Demo\").as_deref(), Some("\"C:\\Users\\Demo\\\\\""));
        // Embedded quote must be escaped with backslash
        assert_eq!(
            quote_windows_arg(r#"C:\a"b\c"#).as_deref(),
            Some("\"C:\\a\\\"b\\c\"")
        );
        // UNC / control characters must be rejected
        assert!(quote_windows_arg(r"\\attacker\share\folder").is_none());
        assert!(quote_windows_arg("C:\\Users\\Demo\ncalc.exe").is_none());
        assert!(quote_windows_arg("").is_none());
    }

    #[test]
    fn notice_launch_target_blocks_unc_ntlm_and_explorer_switch_injection() {
        assert_eq!(
            notice_launch_target("Microsoft.WindowsStore_8wekyb3d8bbwe!App").as_deref(),
            Some(r"shell:AppsFolder\Microsoft.WindowsStore_8wekyb3d8bbwe!App")
        );
        assert!(notice_launch_target("").is_none());
        assert!(notice_launch_target(r"\\attacker\share\evil.exe").is_none());
        assert!(notice_launch_target("//attacker/share/evil.exe").is_none());
        assert!(notice_launch_target(r"foo /select,C:\Windows\win.ini").is_none());
        assert!(notice_launch_target("foo\" /c calc.exe").is_none());
        assert!(notice_launch_target(r"C:\Users\Demo\script.bat").is_none());
    }

    #[test]
    fn reentrancy_queue_retains_lifecycle_display_and_hotkey_messages() {
        let tb_msg = 0xC123;
        assert!(should_queue_during_reentrancy(WM_CLOSE, tb_msg));
        assert!(should_queue_during_reentrancy(WM_HOTKEY, tb_msg));
        assert!(should_queue_during_reentrancy(WM_DISPLAYCHANGE, tb_msg));
        assert!(should_queue_during_reentrancy(WM_DPICHANGED, tb_msg));
        assert!(should_queue_during_reentrancy(hotkeys::WM_GLOBAL_HOTKEY, tb_msg));
        assert!(should_queue_during_reentrancy(tb_msg, tb_msg));
        assert!(!should_queue_during_reentrancy(WM_MOUSEMOVE, tb_msg));
    }

    #[test]
    fn single_icon_drag_clamp_never_panics_on_fractional_dpi() {
        let mon = RECT { left: 0, top: 0, right: 1920, bottom: 1080 };
        for &dpi in &[1.0f32, 1.05, 1.15, 1.25, 1.30, 1.5, 2.0] {
            let geom = compute_bar_geometry(mon, dpi, 1, 204.0);
            let pad = (SHADOW_PAD_DIP * dpi).round();
            let pw = (geom.dock_rect.right - geom.dock_rect.left) as f32;
            let pad_x = geom.pad_x_dip * dpi;
            let slot_w = geom.slot_dip * dpi;
            let gap_w = geom.gap_dip * dpi;
            let stride = slot_w + gap_w;
            let apps_x0 = pad + pad_x + stride;
            let lo = apps_x0 + slot_w * 0.5;
            let hi = pad + pw - pad_x - slot_w * 0.5;
            // Even when fractional rounding produces hi < lo, clamp_drag_center_x must never panic.
            let c1 = clamp_drag_center_x(lo - 50.0, lo, hi);
            let c2 = clamp_drag_center_x(hi + 50.0, lo, hi);
            let c3 = clamp_drag_center_x(f32::NAN, lo, hi);
            assert!(c1.is_finite() && c2.is_finite() && c3.is_finite());
            assert!(c1 >= lo && c2 <= hi.max(lo));
        }
    }

    #[test]
    fn resolve_wt_exe_falls_back_to_system32_cmd_never_bare_wt() {
        let missing_local = std::env::temp_dir().join(format!("macdock_no_wt_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&missing_local);
        let resolved = resolve_wt_exe_with(
            Some(&missing_local),
            Some(std::path::Path::new(r"C:\Windows")),
        );
        assert_eq!(resolved, r"C:\Windows\System32\cmd.exe");
        assert_ne!(resolved.to_ascii_lowercase(), "wt.exe");

        // When wt.exe actually exists in %LOCALAPPDATA%\Microsoft\WindowsApps, return its full path.
        let wt_dir = missing_local.join("Microsoft").join("WindowsApps");
        std::fs::create_dir_all(&wt_dir).unwrap();
        let wt_file = wt_dir.join("wt.exe");
        std::fs::write(&wt_file, b"").unwrap();
        let found = resolve_wt_exe_with(
            Some(&missing_local),
            Some(std::path::Path::new(r"C:\Windows")),
        );
        assert_eq!(found, wt_file.to_string_lossy());
        let _ = std::fs::remove_dir_all(&missing_local);
    }

    #[test]
    fn past_instant_safe_never_panics_on_huge_delta() {
        let now = Instant::now();
        let fallback = now;
        let huge = Duration::from_secs(u64::MAX / 2);
        let res = past_instant_safe(now, huge, fallback);
        assert!(res <= now);
    }

    #[test]
    fn recycle_bin_launch_spawns_on_stale_ipc_but_not_on_legacy_running_explorer() {
        assert!(!should_spawn_macexplorer_recycle_bin(Some(true), true));
        assert!(should_spawn_macexplorer_recycle_bin(Some(true), false));
        assert!(should_spawn_macexplorer_recycle_bin(None, false));
        assert!(!should_spawn_macexplorer_recycle_bin(Some(false), false));
    }
}
