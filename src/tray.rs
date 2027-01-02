//! On-demand `Shell_TrayWnd` proxy for the `^` hidden tray flyout.
//! Only active while the `^` tray flyout is open; closing or exiting restores Explorer immediately.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::time::{Duration, Instant};

use tiny_skia::Pixmap;
use windows::core::{w, GUID};
use windows::Win32::Foundation::{BOOL, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::System::DataExchange::COPYDATASTRUCT;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, CreateWindowExW, DefWindowProcW, DestroyWindow, EnumWindows, GetCursorPos,
    GetSystemMetrics, KillTimer, PostMessageW, RegisterClassW, RegisterWindowMessageW,
    SendMessageTimeoutW, SendNotifyMessageW, SetTimer, SetWindowPos, HICON, HMENU, HWND_TOPMOST, SMTO_ABORTIFHUNG,
    SM_CXSMICON, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, WM_CLOSE, WM_COPYDATA, WM_DESTROY, WM_TIMER, WNDCLASSW,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};

pub const WM_TRAY_DATA: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 42;
pub const NIN_SELECT: u32 = 0x0400;
const TIMER_TOP: usize = 1;
const WITHDRAW_GRACE: Duration = Duration::from_secs(1);
const DONT_TELL: &[&str] = &["lively.exe", "livelywpf.exe"];

const MAX_COPYDATA_BYTES: usize = 64 * 1024;
const SHELLTRAYDATA_MIN_BYTES: usize = 32; // 8-byte header + 24-byte core NOTIFYICONDATA fields
const NOTIFY_STATE_MIN_BYTES: usize = 8 + 288; // dwState + dwStateMask
const NOTIFY_VERSION_MIN_BYTES: usize = 8 + 804; // uVersion
const NOTIFY_GUID_MIN_BYTES: usize = 8 + 952; // guidItem
const TRAY_IDENTIFY_MIN_BYTES: usize = 24; // msg + hwnd + uid

/// Pack signed 16-bit screen coordinates into a Windows `LPARAM`/`WPARAM` without
/// sign-extending negative `y` values into the upper 32 bits on 64-bit Windows.
#[inline]
pub(crate) fn pack_coords_lparam(x: i32, y: i32) -> isize {
    let x16 = x.clamp(i16::MIN as i32, i16::MAX as i32) as i16 as u16 as u32;
    let y16 = y.clamp(i16::MIN as i32, i16::MAX as i32) as i16 as u16 as u32;
    (x16 | (y16 << 16)) as usize as isize
}

/// Extract signed 16-bit screen coordinates from a Windows `LPARAM`/`WPARAM`
/// (supports negative multi-monitor coordinates cleanly).
#[cfg(test)]
#[inline]
fn unpack_coords_lparam(lp: isize) -> (i32, i32) {
    let x = (lp & 0xFFFF) as i16 as i32;
    let y = ((lp >> 16) & 0xFFFF) as i16 as i32;
    (x, y)
}

/// Validate `COPYDATASTRUCT` pointer non-nullness and byte length before forming a slice.
unsafe fn extract_copydata_slice<'a>(lp: LPARAM) -> Option<(usize, &'a [u8])> {
    let ptr = lp.0 as *const COPYDATASTRUCT;
    if ptr.is_null() {
        return None;
    }
    let cds = &*ptr;
    let len = cds.cbData as usize;
    if len > MAX_COPYDATA_BYTES {
        return None;
    }
    if len == 0 {
        return Some((cds.dwData, &[]));
    }
    if cds.lpData.is_null() {
        return None;
    }
    Some((
        cds.dwData,
        std::slice::from_raw_parts(cds.lpData as *const u8, len),
    ))
}

fn validate_notify_payload(b: &[u8]) -> bool {
    if b.len() < SHELLTRAYDATA_MIN_BYTES {
        return false;
    }
    let msg = u32_at(b, 4);
    let flags = u32_at(&b[8..], 12);
    if (flags & 0x20) != 0 && b.len() < NOTIFY_GUID_MIN_BYTES {
        return false;
    }
    match msg {
        0 | 1 => {
            if (flags & 0x08) != 0 && b.len() < NOTIFY_STATE_MIN_BYTES {
                return false;
            }
            true
        }
        4 => b.len() >= NOTIFY_VERSION_MIN_BYTES,
        _ => true,
    }
}

fn validate_identify_payload(b: &[u8]) -> bool {
    b.len() >= TRAY_IDENTIFY_MIN_BYTES
}

// Built-in Windows system tray GUIDs that are already rendered in our right-corner capsule
// (Volume, Network, Power/Battery, Action Center, etc.)
const SYSTEM_TRAY_GUIDS: &[GUID] = &[
    GUID::from_u128(0x7820AE73_23E3_4229_82C1_E41CB67D5B9C), // Volume
    GUID::from_u128(0x7820AE74_23E3_4229_82C1_E41CB67D5B9C), // Network
    GUID::from_u128(0x7820AE75_23E3_4229_82C1_E41CB67D5B9C), // Power / Battery
    GUID::from_u128(0x7820AE76_23E3_4229_82C1_E41CB67D5B9C), // Action Center
    GUID::from_u128(0x7820AE77_23E3_4229_82C1_E41CB67D5B9C), // System
    GUID::from_u128(0x7820AE78_23E3_4229_82C1_E41CB67D5B9C), // System
];

fn is_builtin_system_tray_icon(hwnd: u32, guid: Option<GUID>, tip: &str) -> bool {
    if let Some(g) = guid {
        if SYSTEM_TRAY_GUIDS.contains(&g) {
            return true;
        }
    }
    let pid = crate::shell::window_pid(HWND(hwnd as usize as *mut _));
    let is_explorer = pid != 0
        && crate::taskbar::explorer_taskbar().is_some_and(|(_, ex_pid)| ex_pid == pid);
    if is_explorer {
        // Explorer owns built-in volume (SndVolSSO), battery (BatMeter), and network (PNIDUI) icons
        let t = tip.to_ascii_lowercase();
        let builtin_kw = [
            "音量", "扬声器", "耳机", "静音", "音频", "电池", "充电", "剩余", "接通电源", "电源",
            "网络", "internet", "wi-fi", "wifi", "volume", "speaker", "headphone", "mute",
            "battery", "power", "charging", "plugged in", "network",
        ];
        if tip.trim().is_empty() || builtin_kw.iter().any(|k| t.contains(k) || tip.contains(k)) {
            return true;
        }
    }
    false
}

pub struct TrayIcon {
    pub hwnd: u32,
    pub uid: u32,
    pub guid: Option<GUID>,
    pub callback: u32,
    pub version: u32,
    pub hicon: u32,
    pub tip: String,
    hidden: bool,
    deleted: bool,
    withdrawn_at: Option<Instant>,
    pub image: Option<Pixmap>,
    pub place: RECT,
}

impl TrayIcon {
    pub fn visible(&self, now: Instant) -> bool {
        if is_builtin_system_tray_icon(self.hwnd, self.guid, &self.tip) {
            return false;
        }
        self.image.is_some()
            && (self.active() || self.withdrawn_at.is_some_and(|at| now.duration_since(at) < WITHDRAW_GRACE))
    }

    pub fn active(&self) -> bool {
        !self.hidden && !self.deleted
    }

    fn update_withdrawal(&mut self, was_visible: bool, now: Instant) {
        if self.active() {
            self.withdrawn_at = None;
        } else if was_visible && self.withdrawn_at.is_none() {
            self.withdrawn_at = Some(now);
        }
    }
}

struct Host {
    hwnd: HWND,
    icons: Vec<TrayIcon>,
    notify_hwnd: isize,
}

static HOST_ACTIVE: AtomicBool = AtomicBool::new(false);
static HOST_HWND: AtomicIsize = AtomicIsize::new(0);

thread_local! {
    static HOST: RefCell<Option<Host>> = const { RefCell::new(None) };
}

fn taskbar_created_msg() -> u32 {
    unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) }
}

fn should_tell(exe: Option<&str>) -> bool {
    let Some(exe) = exe else { return true };
    let name = exe.rsplit(['\\', '/']).next().unwrap_or(exe).to_ascii_lowercase();
    !DONT_TELL.contains(&name.as_str())
}

fn broadcast_taskbar_created() {
    struct State {
        tracker: crate::shell::ShellTracker,
        msg: u32,
    }
    unsafe extern "system" fn each(h: HWND, lp: LPARAM) -> BOOL {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if lp.0 == 0 {
                return;
            }
            let s = &mut *(lp.0 as *mut State);
            let pid = crate::shell::window_pid(h);
            if pid != 0 && should_tell(s.tracker.process_info(pid).0.as_deref()) {
                let _ = SendNotifyMessageW(h, s.msg, WPARAM(0), LPARAM(0));
            }
        }));
        true.into()
    }
    let mut s = State {
        tracker: crate::shell::ShellTracker::default(),
        msg: taskbar_created_msg(),
    };
    unsafe {
        let _ = EnumWindows(Some(each), LPARAM(&mut s as *mut _ as isize));
    }
}

pub fn start(notify_hwnd: HWND) -> bool {
    if HOST_ACTIVE.load(Ordering::Acquire) {
        HOST.with(|h| {
            if let Ok(mut g) = h.try_borrow_mut() {
                if let Some(host) = g.as_mut() {
                    host.notify_hwnd = notify_hwnd.0 as isize;
                }
            }
        });
        return true;
    }
    if crate::taskbar::explorer_taskbar().is_none() {
        return false;
    }
    unsafe {
        let hinst = GetModuleHandleW(None).unwrap_or_default();
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: hinst.into(),
            lpszClassName: w!("Shell_TrayWnd"),
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);
        let Ok(hwnd) = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            w!("Shell_TrayWnd"),
            w!(""),
            WS_POPUP,
            0,
            0,
            0,
            0,
            HWND::default(),
            HMENU::default(),
            hinst,
            None,
        ) else {
            return false;
        };
        HOST.with(|h| {
            if let Ok(mut g) = h.try_borrow_mut() {
                *g = Some(Host {
                    hwnd,
                    icons: Vec::new(),
                    notify_hwnd: notify_hwnd.0 as isize,
                });
            }
        });
        HOST_HWND.store(hwnd.0 as isize, Ordering::Release);
        HOST_ACTIVE.store(true, Ordering::Release);
        let _ = SetWindowPos(hwnd, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        SetTimer(hwnd, TIMER_TOP, 500, None);
        broadcast_taskbar_created();
    }
    true
}

pub fn stop() {
    if !HOST_ACTIVE.swap(false, Ordering::AcqRel) {
        return;
    }
    HOST_HWND.store(0, Ordering::Release);
    let host = HOST.with(|h| h.try_borrow_mut().ok().and_then(|mut g| g.take()));
    if let Some(h) = host {
        unsafe {
            let _ = KillTimer(h.hwnd, TIMER_TOP);
            let _ = DestroyWindow(h.hwnd);
        }
        broadcast_taskbar_created();
    }
}

pub fn restore_on_panic() {
    if !HOST_ACTIVE.swap(false, Ordering::AcqRel) {
        return;
    }
    let raw = HOST_HWND.swap(0, Ordering::AcqRel);
    let mut destroyed = false;
    let _ = HOST.try_with(|h| {
        if let Ok(mut g) = h.try_borrow_mut() {
            if let Some(host) = g.take() {
                unsafe {
                    let _ = KillTimer(host.hwnd, TIMER_TOP);
                    let _ = DestroyWindow(host.hwnd);
                }
                destroyed = true;
            }
        }
    });
    if !destroyed && raw != 0 {
        unsafe {
            let _ = PostMessageW(HWND(raw as *mut _), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }
    broadcast_taskbar_created();
}

pub fn with_icons<R>(f: impl FnOnce(Option<&mut Vec<TrayIcon>>) -> R) -> R {
    HOST.with(|h| match h.try_borrow_mut() {
        Ok(mut g) => f(g.as_mut().map(|h| &mut h.icons)),
        Err(_) => f(None),
    })
}

pub fn send_mouse(ic: &TrayIcon, mouse_msg: u32) {
    if ic.callback == 0 {
        return;
    }
    unsafe {
        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let target = HWND(ic.hwnd as usize as *mut _);
        let pid = crate::shell::window_pid(target);
        if pid != 0 {
            let _ = AllowSetForegroundWindow(pid);
        }
        let (wp, lp) = if ic.version >= 4 {
            (
                pack_coords_lparam(pt.x, pt.y) as usize,
                ((mouse_msg & 0xFFFF) | ((ic.uid & 0xFFFF) << 16)) as usize as isize,
            )
        } else {
            (ic.uid as usize, mouse_msg as isize)
        };
        let _ = SendNotifyMessageW(target, ic.callback, WPARAM(wp), LPARAM(lp));
    }
}

fn u32_at(b: &[u8], o: usize) -> u32 {
    o.checked_add(4)
        .and_then(|end| b.get(o..end))
        .and_then(|s| <[u8; 4]>::try_from(s).ok())
        .map(u32::from_le_bytes)
        .unwrap_or(0)
}

fn wstr(b: &[u8], off: usize, chars: usize) -> String {
    let end = off.saturating_add(chars.saturating_mul(2)).min(b.len());
    let start = off.min(end);
    let v: Vec<u16> = b[start..end]
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .take_while(|&c| c != 0)
        .collect();
    String::from_utf16_lossy(&v)
}

fn guid_at(b: &[u8], o: usize) -> Option<GUID> {
    let end = o.checked_add(16)?;
    let s = b.get(o..end)?;
    let g = GUID::from_values(
        u32::from_le_bytes(<[u8; 4]>::try_from(&s[0..4]).ok()?),
        u16::from_le_bytes(<[u8; 2]>::try_from(&s[4..6]).ok()?),
        u16::from_le_bytes(<[u8; 2]>::try_from(&s[6..8]).ok()?),
        <[u8; 8]>::try_from(&s[8..16]).ok()?,
    );
    (g != GUID::zeroed()).then_some(g)
}

const MAX_TRAY_ICONS: usize = 256;

fn on_notify(host: &mut Host, b: &[u8]) -> bool {
    if !validate_notify_payload(b) {
        return false;
    }
    let msg = u32_at(b, 4);
    let n = &b[8..];
    let (hwnd, uid, flags) = (u32_at(n, 4), u32_at(n, 8), u32_at(n, 12));
    let guid = if (flags & 0x20) != 0 { guid_at(n, 936) } else { None };
    let pos = host.icons.iter().position(|i| match (guid, i.guid) {
        (Some(g), Some(ig)) => g == ig,
        _ => i.hwnd == hwnd && i.uid == uid,
    });
    let now = Instant::now();
    match msg {
        0 | 1 => {
            let i = match pos {
                Some(p) => p,
                None => {
                    if host.icons.len() >= MAX_TRAY_ICONS {
                        host.icons.retain(|ic| !ic.deleted && ic.withdrawn_at.is_none());
                        if host.icons.len() >= MAX_TRAY_ICONS {
                            return false;
                        }
                    }
                    host.icons.push(TrayIcon {
                        hwnd,
                        uid,
                        guid,
                        callback: 0,
                        version: 0,
                        hicon: 0,
                        tip: String::new(),
                        hidden: false,
                        deleted: false,
                        withdrawn_at: None,
                        image: None,
                        place: RECT::default(),
                    });
                    host.icons.len() - 1
                }
            };
            let ic = &mut host.icons[i];
            let was_visible = ic.visible(now);
            if ic.deleted {
                if msg != 0 {
                    return false;
                }
                ic.deleted = false;
                ic.hidden = false;
                ic.callback = 0;
                ic.version = 0;
                ic.tip.clear();
            }
            if msg == 0 {
                ic.hwnd = hwnd;
                ic.uid = uid;
                ic.guid = guid;
            }
            if (flags & 1) != 0 {
                ic.callback = u32_at(n, 16);
            }
            if (flags & 2) != 0 {
                let hicon = u32_at(n, 20);
                if hicon != ic.hicon || ic.image.is_none() {
                    let sm = unsafe { GetSystemMetrics(SM_CXSMICON) }.clamp(16, 48) as u32;
                    if let Some(img) = crate::shell::hicon_native_pixmap(HICON(hicon as usize as *mut _), sm) {
                        ic.hicon = hicon;
                        ic.image = Some(img);
                    }
                }
            }
            if (flags & 4) != 0 {
                ic.tip = wstr(n, 24, 128);
            }
            if (flags & 8) != 0 {
                let (state, mask) = (u32_at(n, 280), u32_at(n, 284));
                if (mask & 1) != 0 {
                    ic.hidden = (state & 1) != 0;
                }
            }
            ic.update_withdrawal(was_visible, now);
            true
        }
        2 => {
            if let Some(p) = pos {
                let ic = &mut host.icons[p];
                let was_visible = ic.visible(now);
                ic.deleted = true;
                ic.hicon = 0;
                ic.update_withdrawal(was_visible, now);
                true
            } else {
                false
            }
        }
        4 => {
            if let Some(p) = pos {
                host.icons[p].version = u32_at(n, 800);
                true
            } else {
                false
            }
        }
        _ => pos.is_some(),
    }
}

fn on_identify(host: &Host, b: &[u8]) -> isize {
    if !validate_identify_payload(b) {
        return 0;
    }
    let (msg, hwnd, uid, guid) = (u32_at(b, 4), u32_at(b, 16), u32_at(b, 20), guid_at(b, 24));
    let Some(ic) = host.icons.iter().find(|i| match (guid, i.guid) {
        (Some(g), Some(ig)) => g == ig,
        _ => i.hwnd == hwnd && i.uid == uid,
    }) else {
        return 0;
    };
    let r = ic.place;
    match msg {
        1 => pack_coords_lparam(r.left, r.top),
        2 => pack_coords_lparam(r.right, r.bottom),
        _ => 0,
    }
}

unsafe extern "system" fn wndproc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let handled = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Option<LRESULT> {
        match msg {
            WM_COPYDATA => {
                let Some((dw_data, bytes)) = extract_copydata_slice(lp) else {
                    return Some(LRESULT(0));
                };
                let res = HOST.with(|host| {
                    let Ok(mut g) = host.try_borrow_mut() else { return None };
                    let host = g.as_mut()?;
                    match dw_data {
                        1 => {
                            let ok = on_notify(host, bytes);
                            if ok && host.notify_hwnd != 0 {
                                let _ = PostMessageW(HWND(host.notify_hwnd as *mut _), WM_TRAY_DATA, WPARAM(0), LPARAM(0));
                            }
                            Some(LRESULT(ok as isize))
                        }
                        3 => Some(LRESULT(on_identify(host, bytes))),
                        _ => {
                            drop(g);
                            let Some((ex, _)) = crate::taskbar::explorer_taskbar() else {
                                return Some(LRESULT(0));
                            };
                            let mut out = 0usize;
                            if SendMessageTimeoutW(ex, WM_COPYDATA, wp, lp, SMTO_ABORTIFHUNG, 200, Some(&mut out)).0 == 0 {
                                Some(LRESULT(0))
                            } else {
                                Some(LRESULT(out as isize))
                            }
                        }
                    }
                });
                return Some(res.unwrap_or(LRESULT(0)));
            }
            WM_TIMER => {
                let now = Instant::now();
                HOST.with(|h| {
                    if let Ok(mut g) = h.try_borrow_mut() {
                        if let Some(host) = g.as_mut() {
                            host.icons.retain(|ic| !ic.deleted || ic.visible(now));
                        }
                    }
                });
                let _ = SetWindowPos(h, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
            }
            WM_CLOSE => {
                let _ = KillTimer(h, TIMER_TOP);
                let _ = DestroyWindow(h);
                return Some(LRESULT(0));
            }
            WM_DESTROY => {
                let _ = KillTimer(h, TIMER_TOP);
                if HOST_HWND.load(Ordering::Acquire) == h.0 as isize {
                    HOST_HWND.store(0, Ordering::Release);
                    HOST_ACTIVE.store(false, Ordering::Release);
                    HOST.with(|slot| {
                        if let Ok(mut g) = slot.try_borrow_mut() {
                            if g.as_ref().is_some_and(|host| host.hwnd == h) {
                                *g = None;
                            }
                        }
                    });
                }
                return Some(LRESULT(0));
            }
            _ => {}
        }
        None
    }));
    if let Ok(Some(res)) = handled {
        return res;
    }
    DefWindowProcW(h, msg, wp, lp)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_builtin_volume_battery_and_network_guids() {
        assert!(is_builtin_system_tray_icon(0, Some(SYSTEM_TRAY_GUIDS[0]), ""));
        assert!(is_builtin_system_tray_icon(0, Some(SYSTEM_TRAY_GUIDS[1]), ""));
        assert!(is_builtin_system_tray_icon(0, Some(SYSTEM_TRAY_GUIDS[2]), ""));
        assert!(!is_builtin_system_tray_icon(0, None, "FlClash"));
    }

    #[test]
    fn copydata_rejects_null_and_oversized_or_truncated_packets() {
        unsafe {
            assert!(extract_copydata_slice(LPARAM(0)).is_none());

            let null_data_nonzero = COPYDATASTRUCT {
                dwData: 1,
                cbData: 32,
                lpData: std::ptr::null_mut(),
            };
            assert!(
                extract_copydata_slice(LPARAM(&null_data_nonzero as *const _ as isize)).is_none()
            );

            let mut dummy = [0u8; 64];
            let oversized = COPYDATASTRUCT {
                dwData: 1,
                cbData: (MAX_COPYDATA_BYTES + 1) as u32,
                lpData: dummy.as_mut_ptr() as *mut _,
            };
            assert!(extract_copydata_slice(LPARAM(&oversized as *const _ as isize)).is_none());

            let valid = COPYDATASTRUCT {
                dwData: 1,
                cbData: 32,
                lpData: dummy.as_mut_ptr() as *mut _,
            };
            let (dw, slice) =
                extract_copydata_slice(LPARAM(&valid as *const _ as isize)).expect("valid cds");
            assert_eq!(dw, 1);
            assert_eq!(slice.len(), 32);
        }

        // Notify payload bounds
        assert!(!validate_notify_payload(&[]));
        assert!(!validate_notify_payload(&[0u8; SHELLTRAYDATA_MIN_BYTES - 1]));
        assert!(validate_notify_payload(&[0u8; SHELLTRAYDATA_MIN_BYTES]));

        // NIF_STATE (0x08) requires >= 296 bytes
        let mut with_state = vec![0u8; NOTIFY_STATE_MIN_BYTES - 1];
        with_state[20..24].copy_from_slice(&0x08u32.to_le_bytes()); // n[12..16] = flags
        assert!(!validate_notify_payload(&with_state));
        with_state.push(0);
        assert!(validate_notify_payload(&with_state));

        // NIF_GUID (0x20) requires >= 960 bytes
        let mut with_guid = vec![0u8; NOTIFY_GUID_MIN_BYTES - 1];
        with_guid[20..24].copy_from_slice(&0x20u32.to_le_bytes());
        assert!(!validate_notify_payload(&with_guid));
        with_guid.push(0);
        assert!(validate_notify_payload(&with_guid));

        // NIM_SETVERSION (msg == 4) requires >= 812 bytes
        let mut set_ver = vec![0u8; NOTIFY_VERSION_MIN_BYTES - 1];
        set_ver[4..8].copy_from_slice(&4u32.to_le_bytes());
        assert!(!validate_notify_payload(&set_ver));
        set_ver.push(0);
        assert!(validate_notify_payload(&set_ver));

        // Identify payload bounds
        assert!(!validate_identify_payload(&[0u8; TRAY_IDENTIFY_MIN_BYTES - 1]));
        assert!(validate_identify_payload(&[0u8; TRAY_IDENTIFY_MIN_BYTES]));
    }

    #[test]
    fn signed_16bit_coordinate_packing_and_decoding_handles_negative_multimonitor() {
        for &(x, y) in &[
            (0, 0),
            (1920, 1080),
            (-1920, -1080),
            (-1, -1),
            (-32000, 1500),
            (3840, -540),
            (i16::MIN as i32, i16::MAX as i32),
            (i16::MAX as i32, i16::MIN as i32),
        ] {
            let packed = pack_coords_lparam(x, y);
            assert_eq!(
                unpack_coords_lparam(packed),
                (x, y),
                "round-trip failed for ({x}, {y})"
            );
        }

        // Clamping extreme out-of-range coordinates never panics or wraps
        let clamped = pack_coords_lparam(-100_000, 100_000);
        assert_eq!(
            unpack_coords_lparam(clamped),
            (i16::MIN as i32, i16::MAX as i32)
        );
    }

    #[test]
    fn on_notify_caps_tray_icons_and_prunes_deleted_entries_when_full() {
        let mut host = Host {
            hwnd: HWND::default(),
            icons: Vec::new(),
            notify_hwnd: 0,
        };
        for idx in 0..(MAX_TRAY_ICONS + 16) {
            let mut payload = vec![0u8; SHELLTRAYDATA_MIN_BYTES];
            payload[4..8].copy_from_slice(&0u32.to_le_bytes()); // NIM_ADD
            payload[12..16].copy_from_slice(&(idx as u32 + 1).to_le_bytes()); // hwnd
            payload[16..20].copy_from_slice(&(idx as u32 + 1).to_le_bytes()); // uid
            let _ = on_notify(&mut host, &payload);
        }
        assert_eq!(host.icons.len(), MAX_TRAY_ICONS);

        // Mark one icon deleted; inserting a new icon should prune deleted entries and succeed.
        host.icons[0].deleted = true;
        let mut extra = vec![0u8; SHELLTRAYDATA_MIN_BYTES];
        extra[4..8].copy_from_slice(&0u32.to_le_bytes());
        extra[12..16].copy_from_slice(&999_999u32.to_le_bytes());
        extra[16..20].copy_from_slice(&999_999u32.to_le_bytes());
        let _ = on_notify(&mut host, &extra);
        assert_eq!(host.icons.len(), MAX_TRAY_ICONS);
        assert!(host.icons.iter().any(|ic| ic.hwnd == 999_999));
    }

    #[test]
    fn tray_ffi_buffer_parsers_handle_overflow_truncation_and_unterminated_utf16() {
        let buf = [1u8, 2, 3, 4];
        assert_eq!(u32_at(&buf, 0), u32::from_le_bytes(buf));
        assert_eq!(u32_at(&buf, usize::MAX), 0);
        assert_eq!(u32_at(&buf, 2), 0);

        assert!(guid_at(&[0u8; 16], 0).is_none()); // zeroed GUID filtered
        assert!(guid_at(&[1u8; 15], 0).is_none()); // truncated
        assert!(guid_at(&[1u8; 16], usize::MAX).is_none()); // overflow
        assert!(guid_at(&[1u8; 16], 0).is_some());

        // Unterminated UTF-16LE + odd trailing byte + overflowing char count never panic
        let raw_utf16 = [b'H', 0, b'i', 0, b'!'];
        assert_eq!(wstr(&raw_utf16, 0, usize::MAX), "Hi");
        assert_eq!(wstr(&raw_utf16, usize::MAX, 10), "");
        let nul_utf16 = [b'A', 0, 0, 0, b'B', 0];
        assert_eq!(wstr(&nul_utf16, 0, 8), "A");
    }
}
