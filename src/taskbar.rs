//! Safe Windows 11 taskbar hide/restore + bottom AppBar work-area reservation + fullscreen check.

use std::cell::Cell;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};

use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST};
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::Shell::{
    SHAppBarMessage, ABE_BOTTOM, ABM_GETSTATE, ABM_NEW, ABM_QUERYPOS, ABM_REMOVE, ABM_SETPOS, ABM_SETSTATE, APPBARDATA,
};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowExW, GetClassNameW, GetForegroundWindow, GetShellWindow, GetWindowLongW, GetWindowRect,
    GetWindowThreadProcessId, IsIconic, IsWindowVisible, IsZoomed, ShowWindowAsync, GWL_STYLE, SW_HIDE, SW_SHOW,
    WS_CAPTION, WS_THICKFRAME,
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
            h = FindWindowExW(None, Some(h), w!("Shell_TrayWnd"), None).ok()?;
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
    while let Ok(next) = unsafe { FindWindowExW(None, Some(h), w!("Shell_SecondaryTrayWnd"), None) } {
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

fn save_backup_once(state: isize) {
    if let Some(p) = state_backup_path() {
        if !p.exists() {
            let _ = std::fs::write(p, state.to_string());
        }
    }
}

fn peek_backup() -> Option<isize> {
    let p = state_backup_path()?;
    let txt = std::fs::read_to_string(&p).ok()?;
    txt.trim().parse::<isize>().ok()
}

fn remove_backup() {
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
            ORIGINAL_STATE.store(state, Ordering::Release);
            HAS_ORIGINAL.store(true, Ordering::Release);
            save_backup_once(state);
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
    unreserve_bottom();
}

pub fn primary_work_area(mon: RECT) -> Option<RECT> {
    let pt = POINT {
        x: (mon.left + mon.right) / 2,
        y: (mon.top + mon.bottom) / 2,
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
/// remove any stale registration first and re-apply `ABM_NEW + ABM_SETPOS`.
pub fn ensure_bottom_reserved(owner: HWND, mon: RECT, reserve_px: i32, cb_msg: u32) {
    let Some(work) = primary_work_area(mon) else {
        return;
    };
    if work.bottom > mon.bottom - reserve_px + 4 {
        unreserve_bottom();
        let _ = reserve_bottom(owner, mon, reserve_px, cb_msg);
    }
}

pub fn reserve_bottom(owner: HWND, mon: RECT, reserve_px: i32, cb_msg: u32) -> bool {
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
        let prev = APPBAR_HWND.load(Ordering::Acquire);
        if prev != 0 && prev != owner.0 as isize {
            unreserve_bottom();
        }
        if APPBAR_HWND.load(Ordering::Acquire) == 0 {
            if SHAppBarMessage(ABM_NEW, &mut abd) == 0 {
                return false;
            }
            APPBAR_HWND.store(owner.0 as isize, Ordering::Release);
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
    let Some((main, _)) = explorer_taskbar() else {
        // Keep taskbar_state.txt intact until Explorer is actually running and restored
        return;
    };
    // Always prefer the persisted pre-crash backup over in-memory state if both exist
    let had_orig = HAS_ORIGINAL.swap(false, Ordering::AcqRel);
    let restore_state = peek_backup().unwrap_or_else(|| {
        if had_orig {
            ORIGINAL_STATE.load(Ordering::Acquire)
        } else {
            0
        }
    });
    unsafe {
        let mut d = appbar_data(main, restore_state);
        SHAppBarMessage(ABM_SETSTATE, &mut d);
        for b in all_bars() {
            let _ = ShowWindowAsync(b, SW_SHOW);
        }
    }
    remove_backup();
}

/// Detect whether the foreground app is running fullscreen over the primary monitor
/// (supports borderless Win32, UWP `ApplicationFrameWindow`, and multi-monitor spanning).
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
        let mut cloaked = 0u32;
        if DwmGetWindowAttribute(
            fg,
            DWMWA_CLOAKED,
            &mut cloaked as *mut _ as *mut c_void,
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
        if matches!(
            cls_name.as_str(),
            "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd" | "Windows.UI.Core.CoreWindow"
        ) {
            return false;
        }
        let mut wr = RECT::default();
        if DwmGetWindowAttribute(
            fg,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut wr as *mut _ as *mut c_void,
            std::mem::size_of::<RECT>() as u32,
        )
        .is_err()
            && GetWindowRect(fg, &mut wr).is_err()
        {
            return false;
        }
        let covers = wr.left <= primary_mon.left + 2
            && wr.top <= primary_mon.top + 2
            && wr.right >= primary_mon.right - 2
            && wr.bottom >= primary_mon.bottom - 2;
        if !covers {
            return false;
        }
        let style = GetWindowLongW(fg, GWL_STYLE) as u32;
        let borderless = (style & (WS_CAPTION.0 | WS_THICKFRAME.0)) == 0;
        let uwp_fullscreen = cls_name == "ApplicationFrameWindow" && !IsZoomed(fg).as_bool();
        borderless || uwp_fullscreen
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
}
