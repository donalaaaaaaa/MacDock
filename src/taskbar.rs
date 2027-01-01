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
    GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::Shell::{
    SHAppBarMessage, ABE_BOTTOM, ABM_GETSTATE, ABM_NEW, ABM_QUERYPOS, ABM_REMOVE, ABM_SETPOS, ABM_SETSTATE, APPBARDATA,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, FindWindowExW, GetClassNameW, GetForegroundWindow, GetShellWindow, GetWindowLongW, GetWindowRect,
    GetWindowThreadProcessId, IsIconic, IsWindowVisible, IsZoomed, SetWindowPos, ShowWindow, ShowWindowAsync,
    GWL_EXSTYLE, GWL_STYLE, SWP_ASYNCWINDOWPOS, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOZORDER, SW_HIDE, SW_SHOW,
    WS_CAPTION, WS_EX_TOOLWINDOW, WS_MAXIMIZE, WS_THICKFRAME,
};

const ABS_AUTOHIDE: isize = 1;
const EVENT_OBJECT_SHOW: u32 = 0x8002;
const WINEVENT_OUTOFCONTEXT: u32 = 0;

static HIDDEN: AtomicBool = AtomicBool::new(false);
static HAS_ORIGINAL: AtomicBool = AtomicBool::new(false);
static ORIGINAL_STATE: AtomicIsize = AtomicIsize::new(0);
static APPBAR_HWND: AtomicIsize = AtomicIsize::new(0);

thread_local! {
    static WATCH: Cell<(isize, u32)> = const { Cell::new((0, 0)) };
}

fn is_bar_class(name: &str) -> bool {
    name == "Shell_TrayWnd" || name == "Shell_SecondaryTrayWnd"
}

fn is_bar(h: HWND) -> bool {
    let mut buf = [0u16; 32];
    let n = unsafe { GetClassNameW(h, &mut buf) } as usize;
    is_bar_class(&String::from_utf16_lossy(&buf[..n]))
}

unsafe extern "system" fn on_show(_: HWINEVENTHOOK, _: u32, h: HWND, obj: i32, _: i32, _: u32, _: u32) {
    if obj == 0 && !h.0.is_null() && HIDDEN.load(Ordering::Acquire) && is_bar(h) {
        let _ = ShowWindowAsync(h, SW_HIDE);
    }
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
        loop {
            h = FindWindowExW(HWND::default(), h, w!("Shell_TrayWnd"), None).ok()?;
            if h.0.is_null() {
                return None;
            }
            let mut pid = 0u32;
            if GetWindowThreadProcessId(h, Some(&mut pid)) != 0 && pid == shell_pid {
                return Some((h, shell_pid));
            }
        }
    }
}

fn all_bars() -> Vec<HWND> {
    let Some((main, shell_pid)) = explorer_taskbar() else {
        return Vec::new();
    };
    let mut bars = vec![main];
    let mut h = HWND::default();
    while let Ok(next) = unsafe { FindWindowExW(HWND::default(), h, w!("Shell_SecondaryTrayWnd"), None) } {
        if next.0.is_null() {
            break;
        }
        let mut pid = 0u32;
        if unsafe { GetWindowThreadProcessId(next, Some(&mut pid)) } != 0 && pid == shell_pid {
            bars.push(next);
        }
        h = next;
    }
    bars
}

fn state_backup_path() -> Option<std::path::PathBuf> {
    Some(crate::config::data_dir()?.join("taskbar_state.txt"))
}

fn read_backup_from(path: &Path) -> Option<isize> {
    std::fs::read_to_string(path).ok()?.trim().parse::<isize>().ok()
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

fn clear_backup() {
    if let Some(p) = state_backup_path() {
        let _ = std::fs::remove_file(p);
    }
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
    APPBAR_HWND.store(0, Ordering::Release);
}

pub fn primary_work_area(mon: RECT) -> Option<RECT> {
    if mon.right <= mon.left || mon.bottom <= mon.top {
        return None;
    }
    let pt = POINT {
        x: mon.left + (mon.right - mon.left) / 2,
        y: mon.top + (mon.bottom - mon.top) / 2,
    };
    unsafe {
        let hmon = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        GetMonitorInfoW(hmon, &mut mi).as_bool().then_some(mi.rcWork)
    }
}

/// Self-healing guard: if Explorer restarted or silently dropped our bottom AppBar strip,
/// cleanly remove any stale registration first and re-register `ABM_NEW + ABM_SETPOS` so
/// maximized windows never slide behind the Dock and AppBar handles never leak.
pub fn ensure_bottom_reserved(owner: HWND, mon: RECT, reserve_px: i32, cb_msg: u32) {
    if reserve_px <= 0 {
        return;
    }
    let Some(work) = primary_work_area(mon) else {
        return;
    };
    if work.bottom > mon.bottom - reserve_px + 4 {
        unreserve_bottom();
        let _ = reserve_bottom(owner, mon, reserve_px, cb_msg);
    }
}

pub fn reserve_bottom(owner: HWND, mon: RECT, reserve_px: i32, cb_msg: u32) -> bool {
    if owner.0.is_null() || reserve_px <= 0 || mon.right <= mon.left || mon.bottom <= mon.top {
        return false;
    }
    let owner_raw = owner.0 as isize;
    let prev = APPBAR_HWND.load(Ordering::Acquire);
    if prev != 0 && prev != owner_raw {
        unreserve_bottom();
    }
    let mut abd = APPBARDATA {
        cbSize: std::mem::size_of::<APPBARDATA>() as u32,
        hWnd: owner,
        uCallbackMessage: cb_msg,
        uEdge: ABE_BOTTOM,
        rc: RECT {
            left: mon.left,
            top: mon.bottom - reserve_px,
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
        abd.rc.top = abd.rc.bottom - reserve_px;
        SHAppBarMessage(ABM_SETPOS, &mut abd);
    }
    true
}

pub fn unreserve_bottom() {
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

pub fn restore(force: bool) {
    unreserve_bottom();
    let hidden = HIDDEN.swap(false, Ordering::AcqRel);
    if !hidden && !force {
        return;
    }
    unwatch();
    // Resolve explorer_taskbar() BEFORE clearing the on-disk crash backup so a temporary
    // Explorer restart during shutdown/panic never permanently destroys taskbar_state.txt.
    let Some((main, _)) = explorer_taskbar() else {
        if hidden {
            HIDDEN.store(true, Ordering::Release);
        }
        return;
    };
    let restore_state = if HAS_ORIGINAL.swap(false, Ordering::AcqRel) {
        ORIGINAL_STATE.load(Ordering::Acquire)
    } else {
        peek_backup().unwrap_or(0)
    };
    unsafe {
        let mut d = appbar_data(main, restore_state);
        SHAppBarMessage(ABM_SETSTATE, &mut d);
        for b in all_bars() {
            let _ = ShowWindow(b, SW_SHOW);
        }
    }
    clear_backup();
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

/// Pure geometry/style classifier detecting maximized desktop windows (especially frameless
/// Electron/Chromium apps like Codex with `WS_MAXIMIZE | WS_THICKFRAME` and `WS_CAPTION == 0`)
/// whose bottom edge overhung behind MacDock's reserved AppBar strip (for example after an
/// AppBar re-registration, fullscreen exit, or Electron's `ABS_AUTOHIDE` maximize quirk).
/// Strictly rejects borderless fullscreen games (`WS_THICKFRAME == 0`), UWP fullscreen
/// (`ApplicationFrameWindow`), desktop/shell windows, and properly clamped maximized windows.
fn is_maximized_overhang_candidate(
    wr: RECT,
    mon: RECT,
    work: RECT,
    style: u32,
    ex_style: u32,
    cls_name: &str,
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
    // Must span this monitor and actually overhang past `work.bottom` beyond normal DWM border (<=16px).
    let spans_mon = wr.left <= mon.left + 16 && wr.right >= mon.right - 16 && wr.top <= mon.top + 16;
    spans_mon && wr.bottom > work.bottom + 16
}

fn compute_clamped_maximized_rect(wr: RECT, work: RECT, style: u32) -> RECT {
    if (style & WS_CAPTION.0) == 0 {
        // Frameless Electron/Chromium window (e.g. Codex `0x15070000`): align directly to rcWork.
        work
    } else {
        // Standard titled maximized window: preserve its invisible DWM frame overhang on each side.
        let bx = (work.left - wr.left).clamp(0, 16);
        let by = (work.top - wr.top).clamp(0, 16);
        RECT {
            left: work.left - bx,
            top: work.top - by,
            right: work.right + bx,
            bottom: work.bottom + by,
        }
    }
}

unsafe fn maybe_clamp_window(h: HWND, primary_mon: RECT, work: RECT, own_pid: u32, check_cooldown: bool) -> bool {
    if h.0.is_null()
        || !IsWindowVisible(h).as_bool()
        || IsIconic(h).as_bool()
        || !IsZoomed(h).as_bool()
    {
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
    let n = GetClassNameW(h, &mut cls) as usize;
    let cls_name = String::from_utf16_lossy(&cls[..n]);
    let mut wr = RECT::default();
    if GetWindowRect(h, &mut wr).is_err() {
        return false;
    }
    let style = GetWindowLongW(h, GWL_STYLE) as u32;
    let ex_style = GetWindowLongW(h, GWL_EXSTYLE) as u32;
    if !is_maximized_overhang_candidate(wr, primary_mon, work, style, ex_style, &cls_name) {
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
    let target = compute_clamped_maximized_rect(wr, work, style);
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
    let Some(work) = primary_work_area(primary_mon) else {
        return;
    };
    if work.bottom >= primary_mon.bottom - 16 {
        return;
    }
    struct Ctx {
        mon: RECT,
        work: RECT,
        own_pid: u32,
    }
    unsafe extern "system" fn enum_proc(h: HWND, lp: LPARAM) -> BOOL {
        let ctx = &*(lp.0 as *const Ctx);
        let _ = maybe_clamp_window(h, ctx.mon, ctx.work, ctx.own_pid, false);
        BOOL(1)
    }
    let ctx = Ctx {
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
    let Some(work) = primary_work_area(primary_mon) else {
        return false;
    };
    if work.bottom >= primary_mon.bottom - 16 {
        return false;
    }
    unsafe {
        let fg = GetForegroundWindow();
        maybe_clamp_window(fg, primary_mon, work, own_pid, true)
    }
}

/// Detect whether the foreground app is running fullscreen on the primary monitor (video / game / UWP).
pub fn is_foreground_fullscreen(primary_mon: RECT, own_pid: u32) -> bool {
    unsafe {
        let fg = GetForegroundWindow();
        if fg.0.is_null() || !IsWindowVisible(fg).as_bool() || IsIconic(fg).as_bool() {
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
        let n = GetClassNameW(fg, &mut cls) as usize;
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
        ));
        assert_eq!(compute_clamped_maximized_rect(mon, work, codex_style), work);

        // Properly clamped Codex (1499) -> must NOT touch!
        let ok_codex = RECT { left: 0, top: 0, right: 2560, bottom: 1499 };
        assert!(!is_maximized_overhang_candidate(
            ok_codex,
            mon,
            work,
            codex_style,
            0,
            "Chrome_WidgetWin_1",
        ));

        // Properly clamped titled window (8px DWM frame overhang -> 1509 <= 1501 + 16) -> must NOT touch!
        let titled_style = WS_CAPTION.0 | WS_THICKFRAME.0 | WS_MAXIMIZE.0;
        let ok_titled = RECT { left: -8, top: -8, right: 2568, bottom: 1509 };
        assert!(!is_maximized_overhang_candidate(
            ok_titled,
            mon,
            work,
            titled_style,
            0,
            "Chrome_WidgetWin_1",
        ));

        // Borderless fullscreen game (WS_THICKFRAME == 0) -> must NOT touch!
        assert!(!is_maximized_overhang_candidate(
            mon,
            mon,
            work,
            0,
            0,
            "GameWindow",
        ));

        // UWP ApplicationFrameWindow fullscreen -> must NOT touch!
        assert!(!is_maximized_overhang_candidate(
            mon,
            mon,
            work,
            titled_style,
            0,
            "ApplicationFrameWindow",
        ));
    }
}
