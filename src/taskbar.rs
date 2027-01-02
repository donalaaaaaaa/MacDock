//! Safe Windows 11 taskbar hide/restore + bottom AppBar work-area reservation + fullscreen check.

use std::cell::Cell;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use windows::core::w;
use windows::Win32::Foundation::{BOOL, HWND, LPARAM, POINT, RECT};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromPoint, MonitorFromWindow, HMONITOR, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    MONITOR_DEFAULTTONULL,
};
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Shell::{
    SHAppBarMessage, ABE_BOTTOM, ABM_GETSTATE, ABM_NEW, ABM_QUERYPOS, ABM_REMOVE, ABM_SETPOS, ABM_SETSTATE, APPBARDATA,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, FindWindowExW, GetClassNameW, GetForegroundWindow, GetShellWindow, GetWindowLongW, GetWindowRect,
    GetWindowThreadProcessId, IsIconic, IsWindow, IsWindowVisible, IsZoomed, SetWindowPos, ShowWindow,
    ShowWindowAsync, GWL_EXSTYLE, GWL_STYLE, SWP_ASYNCWINDOWPOS, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOZORDER,
    SW_HIDE, SW_SHOW, WS_CAPTION, WS_EX_LAYERED, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT, WS_MAXIMIZE, WS_THICKFRAME,
};

const ABS_AUTOHIDE: isize = 1;
const TASKBAR_STATE_MASK: isize = ABS_AUTOHIDE | windows::Win32::UI::Shell::ABS_ALWAYSONTOP as isize;
const EVENT_OBJECT_SHOW: u32 = 0x8002;
const WINEVENT_OUTOFCONTEXT: u32 = 0;

static HIDDEN: AtomicBool = AtomicBool::new(false);
static HAS_ORIGINAL: AtomicBool = AtomicBool::new(false);
static ORIGINAL_STATE: AtomicIsize = AtomicIsize::new(0);
static APPBAR_HWND: AtomicIsize = AtomicIsize::new(0);
static APPBAR_LOCK: Mutex<()> = Mutex::new(());

const MAX_TASKBAR_ENUM_STEPS: usize = 64;

thread_local! {
    static WATCH: Cell<(isize, u32)> = const { Cell::new((0, 0)) };
}

fn is_bar_class(name: &str) -> bool {
    name == "Shell_TrayWnd" || name == "Shell_SecondaryTrayWnd"
}

fn is_bar(h: HWND) -> bool {
    let mut buf = [0u16; 32];
    let n = (unsafe { GetClassNameW(h, &mut buf) } as usize).min(buf.len());
    is_bar_class(&String::from_utf16_lossy(&buf[..n]))
}

unsafe extern "system" fn on_show(_: HWINEVENTHOOK, _: u32, h: HWND, obj: i32, _: i32, _: u32, _: u32) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if obj == 0 && !h.0.is_null() && HIDDEN.load(Ordering::Acquire) && is_bar(h) {
            let _ = ShowWindowAsync(h, SW_HIDE);
        }
    }));
}

fn watch(main: HWND) {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(main, Some(&mut pid)) };
    let (hook, cur) = WATCH.get();
    if pid == 0 || (pid == cur && hook != 0) {
        return;
    }
    unwatch();
    let h = unsafe {
        SetWinEventHook(
            EVENT_OBJECT_SHOW,
            EVENT_OBJECT_SHOW,
            None,
            Some(on_show),
            pid,
            0,
            WINEVENT_OUTOFCONTEXT,
        )
    };
    WATCH.set((h.0 as isize, pid));
}

fn unwatch() {
    let (hook, _) = WATCH.get();
    if hook != 0 {
        unsafe {
            let _ = UnhookWinEvent(HWINEVENTHOOK(hook as *mut _));
        }
    }
    WATCH.set((0, 0));
}

fn shell_identity() -> Option<(HWND, u32)> {
    unsafe {
        let shell = GetShellWindow();
        if shell.0.is_null() {
            return None;
        }
        let mut pid = 0u32;
        if GetWindowThreadProcessId(shell, Some(&mut pid)) == 0 || pid == 0 {
            return None;
        }
        Some((shell, pid))
    }
}

pub fn explorer_taskbar() -> Option<(HWND, u32)> {
    let (_, shell_pid) = shell_identity()?;
    unsafe {
        let mut h = HWND::default();
        for _ in 0..MAX_TASKBAR_ENUM_STEPS {
            h = FindWindowExW(HWND::default(), h, w!("Shell_TrayWnd"), None).ok()?;
            if h.0.is_null() {
                return None;
            }
            if !IsWindow(h).as_bool() {
                continue;
            }
            let mut pid = 0u32;
            if GetWindowThreadProcessId(h, Some(&mut pid)) != 0 && pid == shell_pid {
                return Some((h, shell_pid));
            }
        }
        None
    }
}

fn all_bars() -> Vec<HWND> {
    let Some((main, shell_pid)) = explorer_taskbar() else {
        return Vec::new();
    };
    let mut bars = vec![main];
    let mut h = HWND::default();
    for _ in 0..MAX_TASKBAR_ENUM_STEPS {
        let Ok(next) = (unsafe { FindWindowExW(HWND::default(), h, w!("Shell_SecondaryTrayWnd"), None) }) else {
            break;
        };
        if next.0.is_null() || bars.contains(&next) {
            break;
        }
        if unsafe { IsWindow(next) }.as_bool() {
            let mut pid = 0u32;
            if unsafe { GetWindowThreadProcessId(next, Some(&mut pid)) } != 0 && pid == shell_pid {
                bars.push(next);
            }
        }
        h = next;
    }
    bars
}

fn state_backup_path() -> Option<std::path::PathBuf> {
    Some(crate::config::data_dir()?.join("taskbar_state.txt"))
}

fn read_backup_from(path: &Path) -> Option<isize> {
    crate::config::read_file_to_string_capped(path, 4096)
        .ok()?
        .trim()
        .parse::<isize>()
        .ok()
        .filter(|state| state & !TASKBAR_STATE_MASK == 0)
}

fn save_backup_once_at(path: &Path, state: isize) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().write(true).create_new(true).open(path) {
        let _ = write!(f, "{state}");
        let _ = f.sync_all();
    }
}

fn save_backup_once(state: isize) {
    if let Some(p) = state_backup_path() {
        save_backup_once_at(&p, state);
    }
}

fn peek_backup() -> Option<isize> {
    let p = state_backup_path()?;
    read_backup_from(&p)
}

fn restore_saved_state(
    original: Option<isize>,
    backup: Option<&Path>,
    set_state: impl FnOnce(isize) -> bool,
) -> bool {
    // A running instance may already have restored and removed its backup before --restore.
    let Some(state) = original.or_else(|| backup.and_then(read_backup_from)) else {
        return true;
    };
    if !set_state(state) {
        return false;
    }
    if let Some(path) = backup {
        let _ = std::fs::remove_file(path);
    }
    true
}

fn appbar_data(h: HWND, state: isize) -> APPBARDATA {
    APPBARDATA {
        cbSize: std::mem::size_of::<APPBARDATA>() as u32,
        hWnd: h,
        lParam: LPARAM(state),
        ..Default::default()
    }
}

pub fn hide() {
    let Some((main, _)) = explorer_taskbar() else {
        return;
    };
    unsafe {
        let mut d = appbar_data(main, 0);
        let state = SHAppBarMessage(ABM_GETSTATE, &mut d) as isize;
        if !HIDDEN.load(Ordering::Acquire) {
            // If a crash backup already exists on disk, preserve its original state instead of
            // overwriting ORIGINAL_STATE with the crash-leftover ABS_AUTOHIDE state.
            let preserved = peek_backup().unwrap_or(state);
            ORIGINAL_STATE.store(preserved, Ordering::Release);
            HAS_ORIGINAL.store(true, Ordering::Release);
            save_backup_once(preserved);
        }
        if state & ABS_AUTOHIDE == 0 {
            let mut set = appbar_data(main, state | ABS_AUTOHIDE);
            SHAppBarMessage(ABM_SETSTATE, &mut set);
        }
        for b in all_bars() {
            let _ = ShowWindowAsync(b, SW_HIDE);
        }
    }
    HIDDEN.store(true, Ordering::Release);
    watch(main);
}

pub fn keep_hidden() {
    if HIDDEN.load(Ordering::Acquire) && all_bars().into_iter().any(|b| unsafe { IsWindowVisible(b) }.as_bool()) {
        hide();
    }
}

pub fn reset_appbar_registration() {
    let _guard = APPBAR_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    APPBAR_HWND.store(0, Ordering::Release);
}

/// Clamp requested bottom AppBar reservation height against the monitor height so degenerate
/// monitor rectangles or extreme DPI scales can never produce an inverted or full-screen AppBar.
fn clamp_appbar_reserve_px(mon: RECT, reserve_px: i32) -> Option<i32> {
    let mon_w = mon.right.saturating_sub(mon.left);
    let mon_h = mon.bottom.saturating_sub(mon.top);
    if reserve_px <= 0 || mon_w <= 0 || mon_h <= 0 {
        return None;
    }
    let max_reserve = (mon_h / 2).max(1);
    Some(reserve_px.min(max_reserve))
}

fn primary_monitor_info(mon: RECT) -> Option<(HMONITOR, RECT)> {
    if mon.right <= mon.left || mon.bottom <= mon.top {
        return None;
    }
    let pt = POINT {
        x: mon.left.saturating_add(mon.right.saturating_sub(mon.left) / 2),
        y: mon.top.saturating_add(mon.bottom.saturating_sub(mon.top) / 2),
    };
    unsafe {
        let hmon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        if hmon.is_invalid() {
            return None;
        }
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        GetMonitorInfoW(hmon, &mut mi).as_bool().then_some((hmon, mi.rcWork))
    }
}

fn primary_work_area(mon: RECT) -> Option<RECT> {
    primary_monitor_info(mon).map(|(_, work)| work)
}

/// Self-healing guard: if Explorer restarted or silently dropped our bottom AppBar strip,
/// cleanly remove any stale registration first and re-register `ABM_NEW + ABM_SETPOS` so
/// maximized windows never slide behind the Dock and AppBar handles never leak.
pub fn ensure_bottom_reserved(owner: HWND, mon: RECT, reserve_px: i32, cb_msg: u32) {
    let Some(clamped_px) = clamp_appbar_reserve_px(mon, reserve_px) else {
        return;
    };
    let Some(work) = primary_work_area(mon) else {
        return;
    };
    if work.bottom > mon.bottom.saturating_sub(clamped_px).saturating_add(4) {
        unreserve_bottom();
        let _ = reserve_bottom(owner, mon, clamped_px, cb_msg);
    }
}

pub fn reserve_bottom(owner: HWND, mon: RECT, reserve_px: i32, cb_msg: u32) -> bool {
    if owner.0.is_null() {
        return false;
    }
    let Some(clamped_px) = clamp_appbar_reserve_px(mon, reserve_px) else {
        return false;
    };
    let _guard = APPBAR_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let owner_raw = owner.0 as isize;
    let prev = APPBAR_HWND.load(Ordering::Acquire);
    if prev != 0 && prev != owner_raw {
        unreserve_bottom_locked();
    }
    let mut abd = APPBARDATA {
        cbSize: std::mem::size_of::<APPBARDATA>() as u32,
        hWnd: owner,
        uCallbackMessage: cb_msg,
        uEdge: ABE_BOTTOM,
        rc: RECT {
            left: mon.left,
            top: mon.bottom.saturating_sub(clamped_px).max(mon.top),
            right: mon.right,
            bottom: mon.bottom,
        },
        ..Default::default()
    };
    unsafe {
        if APPBAR_HWND.load(Ordering::Acquire) == 0 {
            if SHAppBarMessage(ABM_NEW, &mut abd) == 0 {
                return false;
            }
            APPBAR_HWND.store(owner_raw, Ordering::Release);
        }
        SHAppBarMessage(ABM_QUERYPOS, &mut abd);
        abd.rc.top = abd.rc.bottom.saturating_sub(clamped_px).max(mon.top);
        SHAppBarMessage(ABM_SETPOS, &mut abd);
    }
    true
}

fn unreserve_bottom_locked() {
    let raw = APPBAR_HWND.swap(0, Ordering::AcqRel);
    if raw == 0 {
        return;
    }
    let mut abd = APPBARDATA {
        cbSize: std::mem::size_of::<APPBARDATA>() as u32,
        hWnd: HWND(raw as *mut _),
        ..Default::default()
    };
    unsafe {
        SHAppBarMessage(ABM_REMOVE, &mut abd);
    }
}

pub fn unreserve_bottom() {
    let _guard = APPBAR_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    unreserve_bottom_locked();
}

pub fn restore(force: bool) -> bool {
    unreserve_bottom();
    let hidden = HIDDEN.swap(false, Ordering::AcqRel);
    if !hidden && !force {
        return true;
    }
    unwatch();
    // Resolve explorer_taskbar() BEFORE clearing the on-disk crash backup so a temporary
    // Explorer restart during shutdown/panic never permanently destroys taskbar_state.txt.
    let Some((main, _)) = explorer_taskbar() else {
        if hidden {
            HIDDEN.store(true, Ordering::Release);
        }
        return false;
    };
    let original = HAS_ORIGINAL
        .load(Ordering::Acquire)
        .then(|| ORIGINAL_STATE.load(Ordering::Acquire));
    let restored = restore_saved_state(original, state_backup_path().as_deref(), |state| {
        let mut d = appbar_data(main, state);
        unsafe { SHAppBarMessage(ABM_SETSTATE, &mut d) != 0 }
    });
    if restored {
        HAS_ORIGINAL.store(false, Ordering::Release);
    } else if hidden {
        HIDDEN.store(true, Ordering::Release);
    }
    unsafe {
        for b in all_bars() {
            let _ = ShowWindow(b, SW_SHOW);
        }
    }
    restored
}

/// Pure fullscreen geometry & window-class classifier supporting borderless games,
/// multi-monitor spanning fullscreen windows, and UWP `ApplicationFrameWindow` / `CoreWindow`
/// while rejecting desktop/shell windows, tool overlays, and normal maximized windows.
fn is_fullscreen_candidate(
    wr: RECT,
    primary_mon: RECT,
    work_area: Option<RECT>,
    style: u32,
    ex_style: u32,
    cls_name: &str,
) -> bool {
    if primary_mon.right <= primary_mon.left || primary_mon.bottom <= primary_mon.top {
        return false;
    }
    if matches!(
        cls_name,
        "Progman"
            | "WorkerW"
            | "Shell_TrayWnd"
            | "Shell_SecondaryTrayWnd"
            | "NotifyIconOverflowWindow"
            | "TopLevelWindowForOverflowXamlIsland"
    ) {
        return false;
    }
    if (ex_style & WS_EX_TOOLWINDOW.0) != 0 {
        return false;
    }
    // Reject click-through layered full-screen overlays (e.g. HUDs, wallpaper/widget layers).
    let click_through_overlay = WS_EX_TRANSPARENT.0 | WS_EX_LAYERED.0;
    if (ex_style & click_through_overlay) == click_through_overlay {
        return false;
    }
    let covers_primary = wr.left <= primary_mon.left + 2
        && wr.top <= primary_mon.top + 2
        && wr.right >= primary_mon.right - 2
        && wr.bottom >= primary_mon.bottom - 2;
    if !covers_primary {
        return false;
    }
    let borderless = (style & (WS_CAPTION.0 | WS_THICKFRAME.0)) == 0;
    if borderless {
        return true;
    }
    // UWP fullscreen apps (`ApplicationFrameWindow`) retain WS_CAPTION | WS_THICKFRAME on Win11.
    if cls_name == "ApplicationFrameWindow" {
        let maximized = (style & WS_MAXIMIZE.0) != 0;
        let exact_monitor = wr.left == primary_mon.left
            && wr.top == primary_mon.top
            && wr.right == primary_mon.right
            && wr.bottom == primary_mon.bottom;
        let exceeds_work_area = work_area.is_some_and(|wa| wa.bottom < primary_mon.bottom - 16);
        return !maximized || exact_monitor || exceeds_work_area;
    }
    false
}

static LAST_CLAMP_GUARD: Mutex<Option<(isize, i32, Instant)>> = Mutex::new(None);

/// Scale the allowed invisible DWM maximized frame overhang dynamically with monitor DPI
/// so titled windows at 200%–300% DPI (16px–24px invisible borders) never clip or loop-resize.
fn maximized_border_tolerance(dpi_scale: f32) -> i32 {
    let scale = if dpi_scale.is_finite() {
        dpi_scale.clamp(1.0, 6.0)
    } else {
        1.0
    };
    ((10.0 * scale).ceil() as i32) + 6
}

/// Pure geometry/style classifier detecting maximized desktop windows (especially frameless
/// Electron/Chromium apps like Codex with `WS_MAXIMIZE | WS_THICKFRAME` and `WS_CAPTION == 0`)
/// whose bottom edge overhung behind MacDock's reserved AppBar strip (for example after an
/// AppBar re-registration, fullscreen exit, or Electron's `ABS_AUTOHIDE` maximize quirk).
/// Strictly rejects borderless fullscreen games (`WS_THICKFRAME == 0`), UWP fullscreen
/// (`ApplicationFrameWindow`), desktop/shell windows, secondary-monitor / multi-monitor
/// spanning windows, and properly clamped maximized windows (including at >200% HiDPI).
fn is_maximized_overhang_candidate(
    wr: RECT,
    mon: RECT,
    work: RECT,
    style: u32,
    ex_style: u32,
    cls_name: &str,
    dpi_scale: f32,
) -> bool {
    if mon.right <= mon.left || mon.bottom <= mon.top {
        return false;
    }
    // Only act when the monitor actually has a bottom reserved strip.
    if work.bottom >= mon.bottom - 16 || work.bottom <= work.top {
        return false;
    }
    if matches!(
        cls_name,
        "Progman"
            | "WorkerW"
            | "Shell_TrayWnd"
            | "Shell_SecondaryTrayWnd"
            | "NotifyIconOverflowWindow"
            | "TopLevelWindowForOverflowXamlIsland"
            | "ApplicationFrameWindow"
    ) {
        return false;
    }
    if (ex_style & WS_EX_TOOLWINDOW.0) != 0 {
        return false;
    }
    // Must be a maximized resizable window (excludes borderless fullscreen games).
    if (style & WS_MAXIMIZE.0) == 0 || (style & WS_THICKFRAME.0) == 0 {
        return false;
    }
    let tol = maximized_border_tolerance(dpi_scale);
    // Must align to this monitor's work/monitor bounds (never a secondary monitor or multi-monitor span)
    // while cleanly handling top/side-docked work areas (where work.top > mon.top or work.left > mon.left).
    let left_ok = wr.left >= mon.left.saturating_sub(tol) && wr.left <= work.left.saturating_add(tol);
    let right_ok = wr.right >= work.right.saturating_sub(tol) && wr.right <= mon.right.saturating_add(tol);
    let top_ok = wr.top >= mon.top.saturating_sub(tol) && wr.top <= work.top.saturating_add(tol);
    left_ok && right_ok && top_ok && wr.bottom > work.bottom.saturating_add(tol)
}

fn compute_clamped_maximized_rect(wr: RECT, work: RECT, style: u32, dpi_scale: f32) -> RECT {
    if (style & WS_CAPTION.0) == 0 {
        // Frameless Electron/Chromium window (e.g. Codex `0x15070000`): align directly to rcWork.
        work
    } else {
        // Standard titled maximized window: preserve its DPI-scaled invisible DWM frame overhang.
        let max_border = maximized_border_tolerance(dpi_scale);
        let bx = (work.left - wr.left).clamp(0, max_border);
        let by = (work.top - wr.top).clamp(0, max_border);
        RECT {
            left: work.left - bx,
            top: work.top - by,
            right: work.right + bx,
            bottom: work.bottom + by,
        }
    }
}

unsafe fn maybe_clamp_window(
    h: HWND,
    primary_hmon: HMONITOR,
    primary_mon: RECT,
    work: RECT,
    own_pid: u32,
    check_cooldown: bool,
) -> bool {
    if h.0.is_null()
        || !IsWindowVisible(h).as_bool()
        || IsIconic(h).as_bool()
        || !IsZoomed(h).as_bool()
    {
        return false;
    }
    let win_hmon = MonitorFromWindow(h, MONITOR_DEFAULTTONULL);
    if win_hmon.is_invalid() || win_hmon != primary_hmon {
        return false;
    }
    let mut pid = 0u32;
    GetWindowThreadProcessId(h, Some(&mut pid));
    if pid == 0 || pid == own_pid {
        return false;
    }
    let mut cloaked: u32 = 0;
    if DwmGetWindowAttribute(
        h,
        DWMWA_CLOAKED,
        &mut cloaked as *mut u32 as *mut _,
        std::mem::size_of::<u32>() as u32,
    )
    .is_ok()
        && cloaked != 0
    {
        return false;
    }
    let mut cls = [0u16; 64];
    let n = (GetClassNameW(h, &mut cls) as usize).min(cls.len());
    let cls_name = String::from_utf16_lossy(&cls[..n]);
    let mut wr = RECT::default();
    if GetWindowRect(h, &mut wr).is_err() {
        return false;
    }
    let style = GetWindowLongW(h, GWL_STYLE) as u32;
    let ex_style = GetWindowLongW(h, GWL_EXSTYLE) as u32;
    let raw_dpi = GetDpiForWindow(h);
    let dpi_scale = if raw_dpi > 0 {
        (raw_dpi as f32 / 96.0).clamp(1.0, 6.0)
    } else {
        1.0
    };
    if !is_maximized_overhang_candidate(wr, primary_mon, work, style, ex_style, &cls_name, dpi_scale) {
        return false;
    }
    if check_cooldown {
        let now = Instant::now();
        if let Ok(mut guard) = LAST_CLAMP_GUARD.lock() {
            if let Some((prev_h, prev_b, prev_t)) = *guard {
                if prev_h == h.0 as isize && prev_b == wr.bottom && now.duration_since(prev_t) < Duration::from_secs(3) {
                    return false;
                }
            }
            *guard = Some((h.0 as isize, wr.bottom, now));
        }
    }
    let target = compute_clamped_maximized_rect(wr, work, style, dpi_scale);
    let _ = SetWindowPos(
        h,
        HWND::default(),
        target.left,
        target.top,
        (target.right - target.left).max(1),
        (target.bottom - target.top).max(1),
        SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED | SWP_ASYNCWINDOWPOS,
    );
    true
}

/// Re-clamp any already-maximized desktop windows on `primary_mon` that are stuck overhanging
/// behind MacDock's bottom AppBar strip (e.g. after startup, restart, or fullscreen exit).
pub fn clamp_overhanging_maximized_windows(primary_mon: RECT, own_pid: u32) {
    let Some((primary_hmon, work)) = primary_monitor_info(primary_mon) else {
        return;
    };
    if work.bottom >= primary_mon.bottom - 16 {
        return;
    }
    struct Ctx {
        hmon: HMONITOR,
        mon: RECT,
        work: RECT,
        own_pid: u32,
    }
    unsafe extern "system" fn enum_proc(h: HWND, lp: LPARAM) -> BOOL {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if lp.0 == 0 {
                return;
            }
            let ctx = &*(lp.0 as *const Ctx);
            let _ = maybe_clamp_window(h, ctx.hmon, ctx.mon, ctx.work, ctx.own_pid, false);
        }));
        BOOL(1)
    }
    let ctx = Ctx {
        hmon: primary_hmon,
        mon: primary_mon,
        work,
        own_pid,
    };
    unsafe {
        let _ = EnumWindows(Some(enum_proc), LPARAM(&ctx as *const Ctx as isize));
    }
}

/// Lightweight per-tick guard for the active foreground window: if a frameless Electron/Chromium
/// window (like Codex) maximizes past MacDock's reserved bottom strip under `ABS_AUTOHIDE`,
/// automatically clamp it back to `rcWork` without stealing focus or requiring two Restore clicks.
pub fn clamp_foreground_if_overhanging(primary_mon: RECT, own_pid: u32) -> bool {
    let Some((primary_hmon, work)) = primary_monitor_info(primary_mon) else {
        return false;
    };
    if work.bottom >= primary_mon.bottom - 16 {
        return false;
    }
    unsafe {
        let fg = GetForegroundWindow();
        maybe_clamp_window(fg, primary_hmon, primary_mon, work, own_pid, true)
    }
}

/// Detect whether the foreground app is running fullscreen on the primary monitor (video / game / UWP).
pub fn is_foreground_fullscreen(primary_mon: RECT, own_pid: u32) -> bool {
    unsafe {
        let fg = GetForegroundWindow();
        if fg.0.is_null() || fg == GetShellWindow() || !IsWindowVisible(fg).as_bool() || IsIconic(fg).as_bool() {
            return false;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(fg, Some(&mut pid));
        if pid == 0 || pid == own_pid {
            return false;
        }
        let mut cloaked: u32 = 0;
        if DwmGetWindowAttribute(
            fg,
            DWMWA_CLOAKED,
            &mut cloaked as *mut u32 as *mut _,
            std::mem::size_of::<u32>() as u32,
        )
        .is_ok()
            && cloaked != 0
        {
            return false;
        }
        let mut cls = [0u16; 64];
        let n = (GetClassNameW(fg, &mut cls) as usize).min(cls.len());
        let cls_name = String::from_utf16_lossy(&cls[..n]);
        let mut wr = RECT::default();
        if GetWindowRect(fg, &mut wr).is_err() {
            return false;
        }
        let style = GetWindowLongW(fg, GWL_STYLE) as u32;
        let ex_style = GetWindowLongW(fg, GWL_EXSTYLE) as u32;
        let work_area = primary_work_area(primary_mon);
        is_fullscreen_candidate(wr, primary_mon, work_area, style, ex_style, &cls_name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn class_filter_matches_only_taskbars() {
        assert!(is_bar_class("Shell_TrayWnd"));
        assert!(is_bar_class("Shell_SecondaryTrayWnd"));
        assert!(!is_bar_class("Progman"));
        assert!(!is_bar_class("WinBarAGlassVisual"));
    }

    #[test]
    fn backup_file_preserves_first_original_state_across_crashes() {
        let dir = std::env::temp_dir().join(format!("macdock_tb_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("taskbar_state.txt");

        save_backup_once_at(&path, 0);
        // Second call after simulated crash with autohide=1 must NOT overwrite original 0.
        save_backup_once_at(&path, ABS_AUTOHIDE);
        assert_eq!(read_backup_from(&path), Some(0));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn repeated_restore_only_writes_a_known_taskbar_state_once() {
        let path = std::env::temp_dir().join(format!("macdock_restore_{}.txt", std::process::id()));
        for (state, has_backup) in [(0, true), (ABS_AUTOHIDE, true), (ABS_AUTOHIDE, false)] {
            if has_backup {
                save_backup_once_at(&path, state);
            }
            let mut writes = Vec::new();
            let mut set_state = |value| {
                writes.push(value);
                true
            };
            assert!(restore_saved_state(Some(state), Some(&path), &mut set_state));
            assert!(!path.exists());
            assert!(restore_saved_state(None, Some(&path), &mut set_state));
            assert_eq!(writes, [state]);
        }
    }

    #[test]
    fn crash_restore_retries_failed_writes_and_skips_invalid_backups() {
        let path = std::env::temp_dir().join(format!("macdock_crash_restore_{}.txt", std::process::id()));
        save_backup_once_at(&path, ABS_AUTOHIDE);
        assert!(!restore_saved_state(None, Some(&path), |_| false));
        assert_eq!(read_backup_from(&path), Some(ABS_AUTOHIDE));
        assert!(restore_saved_state(None, Some(&path), |state| state == ABS_AUTOHIDE));
        assert!(!path.exists());

        for invalid in ["invalid", "-1", "4"] {
            std::fs::write(&path, invalid).unwrap();
            restore_saved_state(None, Some(&path), |_| panic!("invalid taskbar state"));
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn fullscreen_classifier_handles_uwp_spanning_and_rejects_shell_and_maximized() {
        let mon = RECT { left: 0, top: 0, right: 1920, bottom: 1080 };
        let work = Some(RECT { left: 0, top: 0, right: 1920, bottom: 1014 });

        // Borderless fullscreen game on primary monitor
        assert!(is_fullscreen_candidate(mon, mon, work, 0, 0, "GameWindow"));
        // Multi-monitor spanning borderless fullscreen covering primary + secondary
        let spanning = RECT { left: -1920, top: 0, right: 1920, bottom: 1080 };
        assert!(is_fullscreen_candidate(spanning, mon, work, 0, 0, "SurroundGame"));
        // UWP fullscreen app (ApplicationFrameWindow keeps WS_CAPTION | WS_THICKFRAME)
        let uwp_style = WS_CAPTION.0 | WS_THICKFRAME.0;
        assert!(is_fullscreen_candidate(mon, mon, work, uwp_style, 0, "ApplicationFrameWindow"));
        // UWP CoreWindow fullscreen
        assert!(is_fullscreen_candidate(mon, mon, work, 0, 0, "Windows.UI.Core.CoreWindow"));
        // Desktop / shell classes are rejected
        assert!(!is_fullscreen_candidate(mon, mon, work, 0, 0, "Progman"));
        assert!(!is_fullscreen_candidate(mon, mon, work, 0, 0, "WorkerW"));
        // Toolwindow overlay is rejected
        assert!(!is_fullscreen_candidate(mon, mon, work, 0, WS_EX_TOOLWINDOW.0, "Windows.UI.Core.CoreWindow"));
        // Normal maximized Win32 window (even if work area was temporarily full height) is rejected
        let max_rect = RECT { left: -8, top: -8, right: 1928, bottom: 1088 };
        let max_style = WS_CAPTION.0 | WS_THICKFRAME.0 | WS_MAXIMIZE.0;
        assert!(!is_fullscreen_candidate(max_rect, mon, Some(mon), max_style, 0, "Chrome_WidgetWin_1"));
    }

    #[test]
    fn maximized_overhang_classifier_catches_stuck_codex_and_ignores_valid_or_fullscreen() {
        let mon = RECT { left: 0, top: 0, right: 2560, bottom: 1600 };
        let work = RECT { left: 0, top: 0, right: 2560, bottom: 1501 };
        let codex_style = WS_MAXIMIZE.0 | WS_THICKFRAME.0; // frameless Electron (WS_CAPTION == 0)

        // Stuck maximized Codex extending to 1600 behind MacDock -> must clamp!
        assert!(is_maximized_overhang_candidate(
            mon,
            mon,
            work,
            codex_style,
            0,
            "Chrome_WidgetWin_1",
            1.5,
        ));
        assert_eq!(compute_clamped_maximized_rect(mon, work, codex_style, 1.5), work);

        // Properly clamped Codex (1499) -> must NOT touch!
        let ok_codex = RECT { left: 0, top: 0, right: 2560, bottom: 1499 };
        assert!(!is_maximized_overhang_candidate(
            ok_codex,
            mon,
            work,
            codex_style,
            0,
            "Chrome_WidgetWin_1",
            1.5,
        ));

        // Properly clamped titled window (8px DWM frame overhang -> 1509 <= 1501 + tol) -> must NOT touch!
        let titled_style = WS_CAPTION.0 | WS_THICKFRAME.0 | WS_MAXIMIZE.0;
        let ok_titled = RECT { left: -8, top: -8, right: 2568, bottom: 1509 };
        assert!(!is_maximized_overhang_candidate(
            ok_titled,
            mon,
            work,
            titled_style,
            0,
            "Chrome_WidgetWin_1",
            1.0,
        ));

        // Borderless fullscreen game (WS_THICKFRAME == 0) -> must NOT touch!
        assert!(!is_maximized_overhang_candidate(
            mon,
            mon,
            work,
            0,
            0,
            "GameWindow",
            1.0,
        ));

        // UWP ApplicationFrameWindow fullscreen -> must NOT touch!
        assert!(!is_maximized_overhang_candidate(
            mon,
            mon,
            work,
            titled_style,
            0,
            "ApplicationFrameWindow",
            1.0,
        ));
    }

    #[test]
    fn maximized_overhang_handles_hidpi_above_200_top_docked_and_multimonitor() {
        let mon = RECT { left: 0, top: 0, right: 3840, bottom: 2160 };
        let work = RECT { left: 0, top: 0, right: 3840, bottom: 2000 };
        let titled_style = WS_CAPTION.0 | WS_THICKFRAME.0 | WS_MAXIMIZE.0;

        // 250% DPI (2.5x): titled window has ~20px invisible DWM border (work.bottom + 20 = 2020)
        // Old hardcoded 16px tolerance falsely clamped & loop-resized this; dynamic tolerance allows it.
        let ok_titled_250 = RECT { left: -20, top: -20, right: 3860, bottom: 2020 };
        assert!(!is_maximized_overhang_candidate(
            ok_titled_250,
            mon,
            work,
            titled_style,
            0,
            "Chrome_WidgetWin_1",
            2.5,
        ));

        // 300% DPI (3.0x): titled window with 24px invisible DWM border must NOT be mis-clamped.
        let ok_titled_300 = RECT { left: -24, top: -24, right: 3864, bottom: 2024 };
        assert!(!is_maximized_overhang_candidate(
            ok_titled_300,
            mon,
            work,
            titled_style,
            0,
            "Chrome_WidgetWin_1",
            3.0,
        ));

        // 250% DPI overhanging titled window (extends to mon.bottom + 20 = 2180) -> MUST clamp, preserving 20px border.
        let stuck_titled_250 = RECT { left: -20, top: -20, right: 3860, bottom: 2180 };
        assert!(is_maximized_overhang_candidate(
            stuck_titled_250,
            mon,
            work,
            titled_style,
            0,
            "Chrome_WidgetWin_1",
            2.5,
        ));
        assert_eq!(
            compute_clamped_maximized_rect(stuck_titled_250, work, titled_style, 2.5),
            RECT { left: -20, top: -20, right: 3860, bottom: 2020 }
        );

        // Secondary monitor window (to the right of primary) -> must NEVER be clamped!
        let secondary_win = RECT { left: 3840, top: 0, right: 7680, bottom: 2160 };
        assert!(!is_maximized_overhang_candidate(
            secondary_win,
            mon,
            work,
            titled_style,
            0,
            "Chrome_WidgetWin_1",
            2.0,
        ));

        // Multi-monitor spanning window covering primary + left secondary -> must NEVER be clamped!
        let spanning_win = RECT { left: -1920, top: 0, right: 3840, bottom: 2160 };
        assert!(!is_maximized_overhang_candidate(
            spanning_win,
            mon,
            work,
            titled_style,
            0,
            "Chrome_WidgetWin_1",
            2.0,
        ));

        // Top-docked work area (e.g. 48px top bar): maximized window starting at work.top is still recognized.
        let top_docked_work = RECT { left: 0, top: 48, right: 3840, bottom: 2000 };
        let frameless_style = WS_MAXIMIZE.0 | WS_THICKFRAME.0;
        let stuck_top_docked = RECT { left: 0, top: 48, right: 3840, bottom: 2160 };
        assert!(is_maximized_overhang_candidate(
            stuck_top_docked,
            mon,
            top_docked_work,
            frameless_style,
            0,
            "Chrome_WidgetWin_1",
            2.0,
        ));
    }

    #[test]
    fn appbar_reserve_clamp_and_click_through_overlay_edges() {
        let mon = RECT { left: 0, top: 0, right: 1920, bottom: 1080 };
        let work = Some(RECT { left: 0, top: 0, right: 1920, bottom: 1014 });

        // Degenerate or zero/negative reserve requests are rejected; oversized reserve clamps to half monitor.
        assert_eq!(clamp_appbar_reserve_px(mon, 0), None);
        assert_eq!(clamp_appbar_reserve_px(mon, -10), None);
        assert_eq!(clamp_appbar_reserve_px(RECT { left: 10, top: 0, right: 10, bottom: 100 }, 60), None);
        assert_eq!(clamp_appbar_reserve_px(mon, 66), Some(66));
        assert_eq!(clamp_appbar_reserve_px(mon, 5000), Some(540));

        // Transparent click-through layered overlay covering primary monitor must NOT trigger fullscreen hide.
        let overlay_ex = WS_EX_TRANSPARENT.0 | WS_EX_LAYERED.0;
        assert!(!is_fullscreen_candidate(mon, mon, work, 0, overlay_ex, "OverlayHud"));
        // Normal layered (non-click-through) borderless fullscreen app still qualifies.
        assert!(is_fullscreen_candidate(mon, mon, work, 0, WS_EX_LAYERED.0, "BorderlessPlayer"));
        // Degenerate primary monitor never triggers fullscreen.
        assert!(!is_fullscreen_candidate(mon, RECT { left: 0, top: 0, right: 0, bottom: 0 }, None, 0, 0, "Game"));
    }
}
