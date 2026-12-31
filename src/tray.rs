//! On-demand `Shell_TrayWnd` proxy for the `^` hidden tray flyout.
//! Only active while the `^` tray flyout is open; closing or exiting restores Explorer immediately.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::time::{Duration, Instant};

use tiny_skia::Pixmap;
use windows::core::{w, BOOL, GUID};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::System::DataExchange::COPYDATASTRUCT;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, CreateWindowExW, DefWindowProcW, DestroyWindow, EnumWindows, GetCursorPos,
    GetSystemMetrics, IsWindow, PostMessageW, RegisterClassW, RegisterWindowMessageW, SendMessageTimeoutW,
    SendNotifyMessageW, SetTimer, SetWindowPos, HICON, HWND_TOPMOST, SMTO_ABORTIFHUNG, SMTO_BLOCK, SM_CXSMICON,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, WM_CLOSE, WM_COPYDATA, WM_TIMER, WM_USER, WNDCLASSW,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};

pub const WM_TRAY_DATA: u32 = windows::Win32::UI::WindowsAndMessaging::WM_APP + 42;
pub const NIN_SELECT: u32 = 0x0400;
const TIMER_TOP: usize = 1;
const WITHDRAW_GRACE: Duration = Duration::from_secs(1);
const DONT_TELL: &[&str] = &["lively.exe", "livelywpf.exe"];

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
        own_pid: u32,
    }
    unsafe extern "system" fn each(h: HWND, lp: LPARAM) -> BOOL {
        let s = &mut *(lp.0 as *mut State);
        let pid = crate::shell::window_pid(h);
        if pid != 0 && pid != s.own_pid && should_tell(s.tracker.process_info(pid).0.as_deref()) {
            let _ = SendNotifyMessageW(h, s.msg, WPARAM(0), LPARAM(0));
        }
        true.into()
    }
    let mut s = State {
        tracker: crate::shell::ShellTracker::default(),
        msg: taskbar_created_msg(),
        own_pid: unsafe { GetCurrentProcessId() },
    };
    unsafe {
        let _ = EnumWindows(Some(each), LPARAM(&mut s as *mut _ as isize));
    }
}

pub fn notify_taskbar_restored() {
    broadcast_taskbar_created();
}

pub(crate) fn pack_point_16(x: i32, y: i32) -> usize {
    (x as u16 as usize) | ((y as u16 as usize) << 16)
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
            None,
            None,
            Some(hinst.into()),
            None,
        ) else {
            return false;
        };
        HOST.with(|h| {
            *h.borrow_mut() = Some(Host {
                hwnd,
                icons: Vec::new(),
                notify_hwnd: notify_hwnd.0 as isize,
            });
        });
        HOST_HWND.store(hwnd.0 as isize, Ordering::Release);
        HOST_ACTIVE.store(true, Ordering::Release);
        let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        SetTimer(Some(hwnd), TIMER_TOP, 500, None);
        broadcast_taskbar_created();
    }
    true
}

pub fn stop() {
    if !HOST_ACTIVE.swap(false, Ordering::AcqRel) {
        return;
    }
    let raw = HOST_HWND.swap(0, Ordering::AcqRel);
    let host = HOST.with(|h| h.try_borrow_mut().ok().and_then(|mut g| g.take()));
    if let Some(h) = host {
        unsafe {
            let _ = DestroyWindow(h.hwnd);
        }
        broadcast_taskbar_created();
    } else if raw != 0 {
        let hwnd = HWND(raw as *mut _);
        unsafe {
            if IsWindow(Some(hwnd)).as_bool() {
                let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
        }
        broadcast_taskbar_created();
    }
}

pub fn restore_on_panic() {
    if !HOST_ACTIVE.swap(false, Ordering::AcqRel) {
        return;
    }
    let raw = HOST_HWND.swap(0, Ordering::AcqRel);
    let mut destroyed_sync = false;
    let _ = HOST.try_with(|h| {
        if let Ok(mut g) = h.try_borrow_mut() {
            if let Some(host) = g.take() {
                unsafe {
                    let _ = DestroyWindow(host.hwnd);
                }
                destroyed_sync = true;
            }
        }
    });
    if !destroyed_sync && raw != 0 {
        let hwnd = HWND(raw as *mut _);
        unsafe {
            if IsWindow(Some(hwnd)).as_bool() {
                let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
                let deadline = Instant::now() + Duration::from_millis(150);
                while Instant::now() < deadline && IsWindow(Some(hwnd)).as_bool() {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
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
        if ic.hwnd == 0 || ic.hwnd == 0xFFFF || !IsWindow(Some(target)).as_bool() || ic.callback < WM_USER {
            return;
        }
        let pid = crate::shell::window_pid(target);
        if pid != 0 {
            let _ = AllowSetForegroundWindow(pid);
        }
        let (wp, lp) = if ic.version >= 4 {
            (
                pack_point_16(pt.x, pt.y),
                pack_point_16(mouse_msg as i32, ic.uid as i32) as isize,
            )
        } else {
            (ic.uid as usize, mouse_msg as isize)
        };
        let _ = SendNotifyMessageW(target, ic.callback, WPARAM(wp), LPARAM(lp));
    }
}

fn u32_at(b: &[u8], o: usize) -> u32 {
    b.get(o..o + 4).map(|s| u32::from_le_bytes(s.try_into().unwrap())).unwrap_or(0)
}

fn wstr(b: &[u8], off: usize, chars: usize) -> String {
    let end = (off + chars * 2).min(b.len());
    let v: Vec<u16> = b[off.min(end)..end]
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .take_while(|&c| c != 0)
        .collect();
    String::from_utf16_lossy(&v)
}

fn guid_at(b: &[u8], o: usize) -> Option<GUID> {
    let s = b.get(o..o + 16)?;
    let g = GUID::from_values(
        u32::from_le_bytes(s[0..4].try_into().unwrap()),
        u16::from_le_bytes(s[4..6].try_into().unwrap()),
        u16::from_le_bytes(s[6..8].try_into().unwrap()),
        s[8..16].try_into().unwrap(),
    );
    (g != GUID::zeroed()).then_some(g)
}

fn on_notify(host: &mut Host, b: &[u8]) -> bool {
    if b.len() < 32 {
        return false;
    }
    let msg = u32_at(b, 4);
    let n = &b[8..];
    let (hwnd, uid, flags) = (u32_at(n, 4), u32_at(n, 8), u32_at(n, 12));
    if hwnd == 0 || hwnd == 0xFFFF || !unsafe { IsWindow(Some(HWND(hwnd as usize as *mut _))) }.as_bool() {
        return false;
    }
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
                let cb = u32_at(n, 16);
                if cb >= WM_USER {
                    ic.callback = cb;
                }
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
    let (msg, hwnd, uid, guid) = (u32_at(b, 4), u32_at(b, 16), u32_at(b, 20), guid_at(b, 24));
    let Some(ic) = host.icons.iter().find(|i| match (guid, i.guid) {
        (Some(g), Some(ig)) => g == ig,
        _ => i.hwnd == hwnd && i.uid == uid,
    }) else {
        return 0;
    };
    let r = ic.place;
    match msg {
        1 => pack_point_16(r.left, r.top) as isize,
        2 => pack_point_16(r.right, r.bottom) as isize,
        _ => 0,
    }
}

unsafe extern "system" fn wndproc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    std::panic::catch_unwind(|| match msg {
        WM_COPYDATA => {
            if lp.0 == 0 {
                return LRESULT(0);
            }
            let cds = &*(lp.0 as *const COPYDATASTRUCT);
            const MAX_COPYDATA_BYTES: u32 = 65_536;
            let bytes = if cds.lpData.is_null() || cds.cbData == 0 || cds.cbData > MAX_COPYDATA_BYTES {
                &[][..]
            } else {
                std::slice::from_raw_parts(cds.lpData as *const u8, cds.cbData as usize)
            };
            let res = HOST.with(|host| {
                let Ok(mut g) = host.try_borrow_mut() else { return None };
                let host = g.as_mut()?;
                match cds.dwData {
                    1 => {
                        let ok = on_notify(host, bytes);
                        if ok && host.notify_hwnd != 0 {
                            let _ = PostMessageW(Some(HWND(host.notify_hwnd as *mut _)), WM_TRAY_DATA, WPARAM(0), LPARAM(0));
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
                        if SendMessageTimeoutW(
                            ex,
                            WM_COPYDATA,
                            wp,
                            lp,
                            SMTO_ABORTIFHUNG | SMTO_BLOCK,
                            200,
                            Some(&mut out),
                        )
                        .0 == 0
                        {
                            Some(LRESULT(0))
                        } else {
                            Some(LRESULT(out as isize))
                        }
                    }
                }
            });
            res.unwrap_or(LRESULT(0))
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
            let _ = SetWindowPos(h, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
            DefWindowProcW(h, msg, wp, lp)
        }
        _ => DefWindowProcW(h, msg, wp, lp),
    })
    .unwrap_or(LRESULT(0))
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
    fn pack_point_16_handles_negative_coordinates_without_64bit_sign_extension() {
        let packed = pack_point_16(-120, -45);
        assert_eq!(packed >> 32, 0, "upper 32 bits must stay zero on 64-bit");
        let x = (packed & 0xFFFF) as u16 as i16;
        let y = ((packed >> 16) & 0xFFFF) as u16 as i16;
        assert_eq!((x, y), (-120, -45));
    }
}
