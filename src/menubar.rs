//! macOS-style menu bar (port of MenuBarWindow.cs): Windows logo menu, the active app's name, generic app
//! menus that send real shortcuts to it, then status items (tray chevron, battery, network, search, Control
//! Center) and the clock. One layered window across the top of the primary screen with an acrylic accent
//! behind it, reserved as an AppBar so maximized windows stop under it. Drawn only when something changes.

use std::collections::HashMap;
use std::time::Duration;

use tiny_skia::{FillRule, LineCap, Paint, PathBuilder, Pixmap, Stroke, Transform};
use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromPoint, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONULL, MONITOR_DEFAULTTOPRIMARY};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Power::{GetSystemPowerStatus, SetSuspendState, SYSTEM_POWER_STATUS};
use windows::Win32::System::Registry::*;
use windows::Win32::System::Shutdown::LockWorkStation;
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::UI::Input::KeyboardAndMouse::{keybd_event, TrackMouseEvent, KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP, TME_LEAVE, TRACKMOUSEEVENT};
use windows::Win32::UI::Shell::{ABE_TOP, ABM_NEW, ABM_QUERYPOS, ABM_REMOVE, ABM_SETPOS, APPBARDATA};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::gfx::{self, Font};
use crate::gpu_ui::{self, FrameOpts, GpuDrawList, GpuSurface, PlateSpec, PlateStyle};
use crate::menu::{self, Entry};
use crate::shell::{self, Shell};
use crate::{push, Ev};

const H: f64 = 30.0;
const FONT_PX: f64 = 13.75;
const GLYPH_PX: f64 = 15.0;
const PAD_X: f64 = 9.5; // inside each button
const GAP: f64 = 1.0; // between buttons
const SIDE: f64 = 10.0; // from the screen edges
const CB_APPBAR: u32 = WM_APP + 21;

const TIMER_TICK: usize = 1;
const TIMER_DISPLAY: usize = 2;
/// a new wallpaper has faded in: read the desktop again
const TIMER_WALLPAPER: usize = 3;
const WM_MOUSELEAVE: u32 = 0x02A3;

const VK_CONTROL: u8 = 0x11;
const VK_SHIFT: u8 = 0x10;
const VK_LWIN: u8 = 0x5B;
const VK_F11: u8 = 0x7A;

pub enum BarEv {

    Move(i32,i32),
    Down(i32),
    Leave,
    Up(i32),
    RightUp(i32),
    Timer(usize),
    AppBar(usize, isize),
    Display,
    Wallpaper,
}

/// What the bar asks the app to do.
pub enum BarAct {
    ToggleAutoHide,
    Fullscreen,
    Option(BarOpt, bool),
    MenuVisibility(bool, Vec<String>),
    OpenMenuSettings,
    Flyout(Extra, i32),
    OpenSettings,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BarOpt {
    BatteryPercent,
    TrayIcons,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Extra {
    Tray,
    ControlCenter,
    Notifications,
    Settings,
    Launchpad,
    Spotlight,
    Clipboard,
    SysMon,
}

impl Extra {
    pub fn centred(self) -> bool {
        matches!(self, Extra::Settings | Extra::Launchpad | Extra::Spotlight | Extra::Clipboard | Extra::SysMon)
    }

    pub fn is_window(self) -> bool {
        self == Extra::Settings
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Item {
    Logo,
    App,
    Menu(&'static str),
    Chevron,
    Battery,
    Net,
    Apps,
    Search,
    Clock,
}

#[derive(Default)]
struct BarLight {
    capsule: Option<(f32, f32)>,
    pointer: (f32, f32),
    down: bool,
    ticking: bool,
}

struct Slot {
    item: Item,
    x: f64, // DIPs, button left
    w: f64, // button width (with padding)
}

// ------------------------------------------------------------------ status sources

fn power() -> Option<(u8, bool, bool)> {
    let mut ps = SYSTEM_POWER_STATUS::default();
    unsafe { GetSystemPowerStatus(&mut ps).ok()? };
    if ps.BatteryFlag == 128 || ps.BatteryLifePercent > 100 {
        return None; // no battery
    }
    let on_ac = ps.ACLineStatus == 1;
    Some((ps.BatteryLifePercent, on_ac, on_ac && ps.BatteryFlag & 8 != 0))
}

/// What the network icon shows.
#[derive(Clone, Copy, PartialEq)]
pub enum Net {
    Wifi(u8), // bars 0-3
    Wired,
    /// connected, but no internet (local network only, or a captive portal not signed in yet)
    WifiLimited,
    WiredLimited,
    /// nothing connected
    Off,
}

pub mod net {
    use windows::Networking::Connectivity::{NetworkConnectivityLevel, NetworkInformation};

    /// Connected SSID and its signal bars (0-3). Cheap: no scan.
    pub fn current() -> Option<(String, u8)> {
        let p = NetworkInformation::GetInternetConnectionProfile().ok()?;
        if !p.IsWlanConnectionProfile().ok()? {
            return None;
        }
        let ssid = p.WlanConnectionProfileDetails().ok()?.GetConnectedSsid().ok()?.to_string();
        let bars = p.GetSignalBars().ok().and_then(|r| r.Value().ok()).map(bars).unwrap_or(3);
        (!ssid.is_empty()).then_some((ssid, bars))
    }

    pub fn bars(signal: u8) -> u8 {
        match signal {
            4.. => 3,
            2 | 3 => 2,
            1 => 1,
            _ => 0,
        }
    }

    /// The best connected network right now as (is Wi-Fi, reaches the internet); None when nothing is connected.
    pub fn link() -> Option<(bool, bool)> {
        use windows::Networking::Connectivity::ConnectionProfile;
        let rate = |p: &ConnectionProfile| -> Option<(bool, bool, i32)> {
            let l = p.GetNetworkConnectivityLevel().ok()?;
            (l != NetworkConnectivityLevel::None).then(|| (p.IsWlanConnectionProfile().unwrap_or(false), l == NetworkConnectivityLevel::InternetAccess, l.0))
        };
        if let Some((w, i, _)) = NetworkInformation::GetInternetConnectionProfile().ok().and_then(|p| rate(&p)) {
            return Some((w, i));
        }
        // no internet profile: is anything connected at all (a LAN without internet, a Wi-Fi behind a portal)?
        let all = NetworkInformation::GetConnectionProfiles().ok()?;
        (0..all.Size().unwrap_or(0)).filter_map(|i| all.GetAt(i).ok()).filter_map(|p| rate(&p)).max_by_key(|r| (r.2, r.0)).map(|(w, i, _)| (w, i))
    }

    /// On a wired (or other non-Wi-Fi) connection.
    pub fn wired() -> bool {
        let Ok(p) = NetworkInformation::GetInternetConnectionProfile() else { return false };
        !p.IsWlanConnectionProfile().unwrap_or(true)
            && !p.IsWwanConnectionProfile().unwrap_or(true)
            && p.GetNetworkConnectivityLevel().map(|l| l != NetworkConnectivityLevel::None).unwrap_or(false)
    }
}

fn read_net() -> Net {
    match net::link() {
        None => Net::Off,
        Some((true, true)) => Net::Wifi(net::current().map_or(3, |c| c.1)),
        Some((false, true)) => Net::Wired,
        Some((true, false)) => Net::WifiLimited,
        Some((false, false)) => Net::WiredLimited,
    }
}

/// The network icon's state, read every 5 s on a thread of its own. The WinRT calls take ~7 ms on the UI
/// thread (measured 27 Nov 2026), which held up a dock frame every 5 s; here they hold up nothing.
static NET: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(u8::MAX);

fn watch_net() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let _ = std::thread::Builder::new().name("net-watch".into()).spawn(|| {
            use std::sync::{Arc, Condvar, Mutex};
            use windows::Networking::Connectivity::{NetworkInformation, NetworkStatusChangedEventHandler};
            unsafe {
                let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
            }
            let sig = Arc::new((Mutex::new(false), Condvar::new()));
            let sig_cb = sig.clone();
            let handler = NetworkStatusChangedEventHandler::new(move |_| {
                if let Ok(mut dirty) = sig_cb.0.lock() {
                    *dirty = true;
                    sig_cb.1.notify_all();
                }
                Ok(())
            });
            let _token = NetworkInformation::NetworkStatusChanged(&handler).ok();
            loop {
                let c = match read_net() {
                    Net::Wifi(b) => b.min(3),
                    Net::Wired => 4,
                    Net::Off => 5,
                    Net::WifiLimited => 6,
                    Net::WiredLimited => 7,
                };
                NET.store(c, std::sync::atomic::Ordering::Relaxed);
                if let Ok(mut dirty) = sig.0.lock() {
                    if !*dirty {
                        let (g, _) = sig.1.wait_timeout(dirty, Duration::from_secs(30)).unwrap();
                        dirty = g;
                    }
                    *dirty = false;
                }
            }
        });
    });
}

/// The last state the watcher read, or None before its first read.
fn net_now() -> Option<Net> {
    match NET.load(std::sync::atomic::Ordering::Relaxed) {
        b @ 0..=3 => Some(Net::Wifi(b)),
        4 => Some(Net::Wired),
        5 => Some(Net::Off),
        6 => Some(Net::WifiLimited),
        7 => Some(Net::WiredLimited),
        _ => None,
    }
}

fn clock_text() -> String {
    const DAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];
    const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
    let t = unsafe { GetLocalTime() };
    if crate::i18n::lang() == crate::i18n::Lang::ZhCn {
        let day = ["日", "一", "二", "三", "四", "五", "六"][t.wDayOfWeek as usize % 7];
        return format!("{}月{}日 周{day}   {}", t.wMonth, t.wDay, crate::i18n::hm(t.wHour, t.wMinute));
    }
    format!(
        "{} {} {}   {}",
        DAYS[t.wDayOfWeek as usize % 7], t.wDay, MONTHS[(t.wMonth as usize + 11) % 12], crate::i18n::hm(t.wHour, t.wMinute)
    )
}

// ------------------------------------------------------------------ input and system helpers

/// Press the keys in order, release them in reverse.
pub fn key(vks: &[u8]) {
    unsafe {
        for &vk in vks {
            keybd_event(vk, 0, KEYBD_EVENT_FLAGS(0), 0);
        }
        for &vk in vks.iter().rev() {
            keybd_event(vk, 0, KEYEVENTF_KEYUP, 0);
        }
    }
}

// Enable only the privilege already assigned to this user, for a single power request.
fn with_power_privilege(request: impl FnOnce() -> windows::core::Result<()>) -> windows::core::Result<()> {
    use windows::Win32::Foundation::{CloseHandle, GetLastError, HANDLE, ERROR_SUCCESS};
    use windows::Win32::Security::*;
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    struct Guard(HANDLE, TOKEN_PRIVILEGES);
    impl Drop for Guard {
        fn drop(&mut self) {
            unsafe {
                if self.1.PrivilegeCount != 0 {
                    let _ = AdjustTokenPrivileges(self.0, false, Some(&self.1), 0, None, None);
                }
                let _ = CloseHandle(self.0);
            }
        }
    }
    unsafe {
        let mut desired = TOKEN_PRIVILEGES::default();
        desired.PrivilegeCount = 1;
        LookupPrivilegeValueW(None, SE_SHUTDOWN_NAME, &mut desired.Privileges[0].Luid)?;
        desired.Privileges[0].Attributes = SE_PRIVILEGE_ENABLED;
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY, &mut token)?;
        let mut guard = Guard(token, TOKEN_PRIVILEGES::default());
        let mut returned = 0;
        AdjustTokenPrivileges(token, false, Some(&desired), std::mem::size_of_val(&guard.1) as u32,
                              Some(&mut guard.1), Some(&mut returned))?;
        let status = GetLastError();
        if status != ERROR_SUCCESS { return Err(status.into()); }
        request()
    }
}

#[test]
#[ignore = "checks the local token without suspending the machine"]
fn sleep_privilege_live() {
    use windows::Win32::Foundation::{BOOL, CloseHandle, HANDLE};
    use windows::Win32::Security::*;
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    let enabled = || unsafe {
        let mut set = PRIVILEGE_SET::default();
        set.PrivilegeCount = 1;
        LookupPrivilegeValueW(None, SE_SHUTDOWN_NAME, &mut set.Privilege[0].Luid).unwrap();
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).unwrap();
        let mut result = BOOL::default();
        PrivilegeCheck(token, &mut set, &mut result).unwrap();
        CloseHandle(token).unwrap();
        result.as_bool()
    };
    let before = enabled();
    with_power_privilege(|| { assert!(enabled()); Ok(()) }).unwrap();
    assert_eq!(enabled(), before);
    assert!(with_power_privilege(|| { assert!(enabled()); Err(windows::core::Error::from(windows::core::HRESULT(0x80004005u32 as i32))) }).is_err());
    assert_eq!(enabled(), before);
}

#[derive(Clone, Copy)]
enum PowerAction { ShutDown, Restart }

impl PowerAction {
    fn request(self, confirmed: bool, submit: impl FnOnce(windows::Win32::System::Shutdown::EXIT_WINDOWS_FLAGS)
        -> windows::core::Result<()>) -> windows::core::Result<()> {
        use windows::Win32::System::Shutdown::{EWX_POWEROFF, EWX_REBOOT};
        if !confirmed {return Ok(());}
        // Do not force apps closed. Windows can still ask users to save work.
        submit(match self { Self::ShutDown => EWX_POWEROFF, Self::Restart => EWX_REBOOT })
    }

    fn run(self, _owner: HWND) {
        use windows::Win32::System::Shutdown::{ExitWindowsEx, SHTDN_REASON_MAJOR_OTHER};
        let (title, question, confirm_btn, failure) = match self {
            Self::ShutDown => ("Shut Down", "Shut down now?", "Shut Down", "Windows could not start shutdown."),
            Self::Restart => ("Restart", "Restart now?", "Restart", "Windows could not start the restart."),
        };
        crate::alert::post(crate::alert::AlertReq {
            icon: crate::alert::AlertIcon::Power,
            title: crate::i18n::t(title).into(),
            body: crate::i18n::t(question).into(),
            confirm_label: crate::i18n::t(confirm_btn).into(),
            cancel_label: Some(crate::i18n::t("Cancel").into()),
            tone: crate::alert::AlertTone::Destructive,
            default_confirm: false,
            on_confirm: Some(Box::new(move || {
                let result = self.request(true, |flags| {
                    with_power_privilege(|| unsafe { ExitWindowsEx(flags, SHTDN_REASON_MAJOR_OTHER) })
                });
                if let Err(err) = result {
                    crate::alert::warn(
                        crate::i18n::t(title),
                        format!("{}\n{} (0x{:08X})", crate::i18n::t(failure), err.message(), err.code().0 as u32),
                    );
                }
            })),
        });
    }
}

#[test]
fn power_requests_require_confirmation_and_propagate_errors() {
    use windows::Win32::System::Shutdown::{EWX_POWEROFF, EWX_REBOOT};
    for (action,expected) in [(PowerAction::ShutDown, EWX_POWEROFF),(PowerAction::Restart, EWX_REBOOT)] {
        action.request(false, |_| panic!("cancel must never submit")).unwrap();
        let denied=windows::core::HRESULT(0x80070005u32 as i32);
        let err=action.request(true, |flags| {
            assert_eq!(flags.0, expected.0);
            Err(windows::core::Error::from(denied))
        }).unwrap_err();
        assert_eq!(err.code(),denied);
        let mut calls=0;
        action.request(true, |_| {calls+=1; Ok(())}).unwrap();
        assert_eq!(calls,1);
    }
}



const RUN_KEY: windows::core::PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");

/// Where Task Manager's Startup apps page (and Settings > Apps > Startup) records an entry it turned off.
const STARTUP_APPROVED: windows::core::PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\StartupApproved\\Run");

/// The command line in the Run key, if there is one.
fn run_value() -> Option<String> {
    unsafe {
        let mut buf = [0u16; 1024];
        let mut len = (buf.len() * 2) as u32;
        RegGetValueW(HKEY_CURRENT_USER, RUN_KEY, w!("MacDock"), RRF_RT_REG_SZ, None, Some(buf.as_mut_ptr() as *mut _), Some(&mut len)).ok().ok()?;
        let n = (len as usize / 2).saturating_sub(1).min(buf.len());
        Some(String::from_utf16_lossy(&buf[..n]))
    }
}

/// Turned off in Task Manager's Startup apps: the Run value is still there, but Windows skips it (#25: the menu
/// said "Open MacDock at Login" was on while nothing started). The first byte is odd when it is off.
fn startup_disabled() -> bool {
    unsafe {
        let mut buf = [0u8; 16];
        let mut len = buf.len() as u32;
        RegGetValueW(HKEY_CURRENT_USER, STARTUP_APPROVED, w!("MacDock"), RRF_RT_REG_BINARY, None, Some(buf.as_mut_ptr() as *mut _), Some(&mut len)).is_ok()
            && len > 0
            && buf[0] & 1 == 1
    }
}

fn at_login() -> bool {
    run_value().is_some() && !startup_disabled()
}

fn set_run_value(k: HKEY) {
    if let Ok(exe) = std::env::current_exe() {
        let v = shell::wide(&format!("\"{}\"", exe.display()));
        unsafe {
            let bytes = std::slice::from_raw_parts(v.as_ptr() as *const u8, v.len() * 2);
            let _ = RegSetValueExW(k, w!("MacDock"), 0, REG_SZ, Some(bytes));
        }
    }
}

/// Clear Task Manager's "off" mark, so the Run value counts again.
fn clear_startup_disabled() {
    unsafe {
        let mut k = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, STARTUP_APPROVED, 0, KEY_SET_VALUE, &mut k).is_ok() {
            let _ = RegDeleteValueW(k, w!("MacDock"));
            let _ = RegCloseKey(k);
        }
    }
}

fn toggle_login() {
    unsafe {
        let mut k = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, RUN_KEY, 0, KEY_SET_VALUE | KEY_QUERY_VALUE, &mut k).is_err() {
            return;
        }
        if at_login() {
            let _ = RegDeleteValueW(k, w!("MacDock"));
        } else {
            set_run_value(k);
            clear_startup_disabled();
        }
        let _ = RegCloseKey(k);
    }
}

/// At start: when "Open MacDock at Login" is on but its Run value points at an exe that is no longer there
/// (macdock.exe moved, or unzipped again somewhere else), point it at this one, so the next login starts it (#25).
pub fn heal_login() {
    let Some(cmd) = run_value() else { return };
    let path = cmd.trim().trim_matches('"');
    if path.is_empty() || std::path::Path::new(path).is_file() {
        return;
    }
    unsafe {
        let mut k = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, RUN_KEY, 0, KEY_SET_VALUE, &mut k).is_ok() {
            set_run_value(k);
            let _ = RegCloseKey(k);
        }
    }
}

// ------------------------------------------------------------------ window

unsafe extern "system" fn wndproc(h: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    let x = (l.0 & 0xFFFF) as i16 as i32;
    match msg {
        WM_MOUSEMOVE => push(Ev::Bar(BarEv::Move(x,(l.0>>16) as i16 as i32))),
        WM_LBUTTONDOWN => push(Ev::Bar(BarEv::Down(x))),
        WM_MOUSELEAVE => push(Ev::Bar(BarEv::Leave)),
        WM_LBUTTONUP => push(Ev::Bar(BarEv::Up(x))),
        WM_RBUTTONUP => push(Ev::Bar(BarEv::RightUp(x))),
        WM_TIMER => push(Ev::Bar(BarEv::Timer(w.0))),
        WM_PAINT => {
            let _ = windows::Win32::Graphics::Gdi::ValidateRect(h, None);
            return LRESULT(0);
        }
        WM_ERASEBKGND => return LRESULT(1),
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        WM_DISPLAYCHANGE => push(Ev::Bar(BarEv::Display)),
        WM_POWERBROADCAST if matches!(w.0, 7 | 18) => {
            push(Ev::Bar(BarEv::Display));
            return LRESULT(1);
        }
        WM_SETTINGCHANGE if w.0 == SPI_SETDESKWALLPAPER.0 as usize => push(Ev::Bar(BarEv::Wallpaper)),
        WM_DPICHANGED => {
            push(Ev::Bar(BarEv::Display));
            return LRESULT(0); // we place ourselves
        }
        CB_APPBAR => push(Ev::Bar(BarEv::AppBar(w.0, l.0))),

        _ => {}
    }
    DefWindowProcW(h, msg, w, l)
}

pub fn create_window() -> HWND {
    unsafe {
        let hinst = GetModuleHandleW(None).unwrap();
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: hinst.into(),
            lpszClassName: w!("MacDockMenuBar"),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            ..Default::default()
        };
        RegisterClassW(&wc);
        CreateWindowExW(
            WS_EX_NOREDIRECTIONBITMAP | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE,
            w!("MacDockMenuBar"), w!("Menu Bar"), WS_POPUP, 0, 0, 1, 1, HWND::default(), HMENU::default(), hinst, None,
        )
        .unwrap()
    }
}

// ------------------------------------------------------------------ the bar

#[derive(Clone,Copy,Debug,Default,PartialEq,Eq)]
enum AppMenu {
    #[default] Generic, Chromium, Firefox, Code, Files,
}

impl AppMenu {
    fn detect(exe:&str)->Self {
        match exe.rsplit(['\\','/']).next().unwrap_or("").to_ascii_lowercase().as_str() {
            "msedge.exe"|"chrome.exe"|"brave.exe"|"vivaldi.exe"|"chromium.exe"=>Self::Chromium,
            "firefox.exe"=>Self::Firefox,
            "code.exe"|"code - insiders.exe"|"cursor.exe"|"antigravity.exe"|"windsurf.exe"=>Self::Code,
            "explorer.exe"=>Self::Files,
            _=>Self::Generic,
        }
    }
    fn titles(self)->&'static [&'static str] {
        match self {
            Self::Chromium|Self::Firefox=>&["History","Bookmarks","Tabs"],
            Self::Code=>&["Go","Terminal"],
            Self::Files=>&["Go","Tabs"],
            Self::Generic=>&[],
        }
    }
    fn commands(self, name:&str)->Option<Vec<(Entry,Do)>> {
        if !self.titles().contains(&name) {return None;}
        let zh=crate::i18n::lang()==crate::i18n::Lang::ZhCn;
        let row=|cn:&str,en:&str,gesture:&str,keys:&'static [u8]| {
            (Entry::named(if zh {cn}else{en}).gesture(gesture),Do::Keys(keys))
        };
        let sep=||(Entry::Sep,Do::None);
        let mut rows=Vec::new();
        match name {
            "History"=>{
                rows.push(row("后退","Back","Alt+←",&[0x12,0x25]));
                rows.push(row("前进","Forward","Alt+→",&[0x12,0x27]));
                rows.push(row("重新加载","Reload","Ctrl+R",&[VK_CONTROL,b'R']));
                rows.push(sep());
                rows.push(row("浏览历史记录","History","Ctrl+H",&[VK_CONTROL,b'H']));
                rows.push(row("下载记录","Downloads","Ctrl+J",&[VK_CONTROL,b'J']));
                rows.push(row("重新打开关闭的标签页","Reopen closed tab","Ctrl+Shift+T",&[VK_CONTROL,VK_SHIFT,b'T']));
            }
            "Bookmarks"=>{
                rows.push(row("将此页加入书签","Bookmark this page","Ctrl+D",&[VK_CONTROL,b'D']));
                rows.push(row("显示或隐藏书签栏","Toggle bookmarks bar","Ctrl+Shift+B",&[VK_CONTROL,VK_SHIFT,b'B']));
                if self==Self::Chromium {rows.push(row("管理书签","Manage bookmarks","Ctrl+Shift+O",&[VK_CONTROL,VK_SHIFT,b'O']));}
            }
            "Tabs"=>{
                rows.push(row("新建标签页","New tab","Ctrl+T",&[VK_CONTROL,b'T']));
                rows.push(row("下一个标签页","Next tab","Ctrl+Tab",&[VK_CONTROL,9]));
                rows.push(row("上一个标签页","Previous tab","Ctrl+Shift+Tab",&[VK_CONTROL,VK_SHIFT,9]));
                rows.push(sep());
                rows.push(row("关闭当前标签页","Close current tab","Ctrl+W",&[VK_CONTROL,b'W']));
            }
            "Go" if self==Self::Files=>{
                rows.push(row("后退","Back","Alt+←",&[0x12,0x25]));
                rows.push(row("前进","Forward","Alt+→",&[0x12,0x27]));
                rows.push(row("上一级文件夹","Up one level","Alt+↑",&[0x12,0x26]));
                rows.push(sep());
                rows.push(row("前往地址栏","Address bar","Ctrl+L",&[VK_CONTROL,b'L']));
                rows.push(row("搜索此文件夹","Search folder","Ctrl+F",&[VK_CONTROL,b'F']));
            }
            "Go"=>{
                rows.push(row("快速打开文件","Quick open","Ctrl+P",&[VK_CONTROL,b'P']));
                rows.push(row("转到行","Go to line","Ctrl+G",&[VK_CONTROL,b'G']));
                rows.push(row("转到定义","Go to definition","F12",&[0x7B]));
                rows.push(sep());
                rows.push(row("命令面板","Command palette","Ctrl+Shift+P",&[VK_CONTROL,VK_SHIFT,b'P']));
                rows.push(row("全局搜索","Find in files","Ctrl+Shift+F",&[VK_CONTROL,VK_SHIFT,b'F']));
                rows.push(row("关闭当前编辑器","Close editor","Ctrl+W",&[VK_CONTROL,b'W']));
            }
            "Terminal"=>{
                rows.push(row("显示或隐藏终端","Toggle terminal","Ctrl+\u{60}",&[VK_CONTROL,0xC0]));
                rows.push(row("新建终端","New terminal","Ctrl+Shift+\u{60}",&[VK_CONTROL,VK_SHIFT,0xC0]));
            }
            _=>return None,
        }
        Some(rows)
    }
}
fn bar_caption(name:&'static str)->&'static str {
    bar_caption_str(name)
}
fn bar_caption_str(name: &str) -> &str {
    if crate::i18n::lang()==crate::i18n::Lang::ZhCn {
        match name {
            "History"=>"历史记录","Bookmarks"=>"书签","Tabs"=>"标签页",
            "Go"=>"前往","Terminal"=>"终端",_=>crate::i18n::t(name),
        }
    } else {crate::i18n::t(name)}
}

#[test]
fn contextual_menus_follow_executable() {
    for (exe,names) in [(r"C:\Program Files\Edge\MSedge.exe",&["History","Bookmarks","Tabs"][..]),
        ("Code.exe",&["Go","Terminal"][..]),("explorer.exe",&["Go","Tabs"][..]),
        ("unknown.exe",&[][..])] {
        let app=AppMenu::detect(exe);
        assert_eq!(app.titles(),names);
        for &title in names {assert!(!app.commands(title).unwrap().is_empty());}
    }
    assert!(AppMenu::Files.commands("Terminal").is_none());
    assert!(AppMenu::Generic.commands("Tabs").is_none());
}

pub struct MenuBar {
    pub hwnd: HWND,
    shell: Shell,
    dpi: f64,
    screen_w: f64,
    screen_h: f64,
    appbar: bool,
    hidden: bool,
    /// up over a full-screen app: drawn on a dark strip of its own (see set_over_app)
    over_app: bool,
    tray: bool,
    battery_pct: bool,
    hide_menus: bool,
    hidden_menus: Vec<String>,
    gpu: Option<GpuSurface>,
    draw_list: GpuDrawList,
    tex_sizes: HashMap<u64, (u32, u32)>,
    anim_clock: crate::anim::FrameClock,
    solid_animating: bool,
    dark_text: bool, // the wallpaper behind the bar is bright, so the content is drawn black
    slots: Vec<Slot>,
    hover: Option<usize>,
    light:BarLight,
    open: Option<usize>,  // its menu or flyout is up
    target: HWND,         // the last foreground window that isn't ours
    app_name: String,
    profile: AppMenu,
    target_pid: u32,
    names: HashMap<u32, String>,
    clock: String,

    battery: Option<(u8, bool, bool)>,
    net: Net,
    tracking: bool,
    dirty: bool,
    pub auto_hide_dock: bool,
    solid_opt: bool,      // Settings: go solid while a maximized window is under the bar
    covered: bool,        // such a window is under the bar now
    solid_mix: f32,       // 0 = the usual bar, 1 = solid; crossfades to `covered`
    solid_dark: bool,     // the colour the solid bar takes: dark in Windows dark mode
    reduce_motion: bool,  // snap instead of crossfading
}

impl MenuBar {
    pub fn new(hwnd: HWND, tray: bool, battery_pct: bool) -> MenuBar {
        let (sw, sh, dpi) = crate::dock::primary_screen();
        let b = power();
        let n = read_net();
        watch_net();
        MenuBar {
            hwnd, shell: Shell::default(), dpi, screen_w: sw, screen_h: sh, appbar: false, hidden: false, over_app: false, tray, battery_pct,
            hide_menus: false, hidden_menus: Vec::new(),
            gpu: None, draw_list: GpuDrawList::new(), tex_sizes: HashMap::new(), anim_clock: crate::anim::FrameClock::new(), solid_animating: false,
            dark_text: false, slots: Vec::new(), light:BarLight::default(), hover: None, open: None, target: HWND::default(),
            profile: AppMenu::Generic, target_pid:0, app_name: "File Explorer".into(), names: HashMap::new(), clock: clock_text(), battery: b, net: n,
            tracking: false, dirty: true, auto_hide_dock: false,
            solid_opt: false, covered: false, solid_mix: 0.0, solid_dark: false, reduce_motion: false,
        }
    }

    pub fn start(&mut self) {
        self.load_frost();
        unsafe {
            SetTimer(self.hwnd, TIMER_TICK, 1000, None);
            let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
        }
        self.place();
        self.on_foreground(unsafe { GetForegroundWindow() });
        self.render();
    }

    pub fn shutdown(&mut self) {
        self.unreserve();
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }

    fn px(&self, v: f64) -> i32 {
        (v * self.dpi).round() as i32
    }

    /// Stretch across the primary screen and reserve the strip.
    fn place(&mut self) {
        let (sw, sh, dpi) = crate::dock::primary_screen();
        (self.screen_w, self.screen_h, self.dpi) = (sw, sh, dpi);
        let (pw, ph) = (self.px(sw).max(1) as u32, self.px(H).max(1) as u32);
        unsafe {
            let _ = SetWindowPos(self.hwnd, HWND_TOPMOST, 0, 0, pw as i32, ph as i32, SWP_NOACTIVATE);
        }
        if let Some(g) = self.gpu.as_mut() {
            let _ = g.resize(pw, ph);
        }
        self.dirty = true;
        if !self.hidden {
            self.reserve();
        }
    }

    fn appbar_data(&self) -> APPBARDATA {
        APPBARDATA {
            cbSize: std::mem::size_of::<APPBARDATA>() as u32,
            hWnd: self.hwnd,
            uCallbackMessage: CB_APPBAR,
            uEdge: ABE_TOP,
            ..Default::default()
        }
    }

    fn reserve(&mut self) {
        let mut d = self.appbar_data();
        unsafe {
            if !self.appbar {
                if crate::taskbar::appbar_message(ABM_NEW, &mut d) == 0 {
                    return; // refused (e.g. we run at low integrity); maximized windows will slide under us
                }
                self.appbar = true;
            }
            d.rc = RECT { left: 0, top: 0, right: self.px(self.screen_w), bottom: self.px(H) };
            crate::taskbar::appbar_message(ABM_QUERYPOS, &mut d);
            d.rc.bottom = d.rc.top + self.px(H);
            crate::taskbar::appbar_message(ABM_SETPOS, &mut d);
        }
    }

    /// Explorer owns AppBar registrations; a new shell starts with an empty list.
    pub fn shell_restarted(&mut self) {
        self.appbar = false;
        self.reserve();
    }

    pub fn ensure_reservation(&mut self) {
        if !self.appbar {
            self.reserve();
        }
    }

    fn unreserve(&mut self) {
        if self.appbar {
            let mut d = self.appbar_data();
            unsafe {
                crate::taskbar::appbar_message(ABM_REMOVE, &mut d);
            }
            self.appbar = false;
        }
    }

    /// The bar is up over a full-screen app (MenuBarFullscreen) instead of over the wallpaper. Its content normally
    /// sits straight on the wallpaper, black or white to suit it; over an app that would be black text on a dark
    /// video one moment and white on a bright page the next. So there it gets a dark strip of its own and white
    /// content, like the macOS menu bar over a full-screen app.
    pub fn set_over_app(&mut self, on: bool) {
        if on != self.over_app {
            self.over_app = on;
            self.dirty = true;
            self.render();
        }
    }

    /// Out of the way while a fullscreen app (a game, a video) is in front.
    pub fn set_hidden(&mut self, on: bool) {
        if on == self.hidden {
            return;
        }
        self.hidden = on;
        unsafe {
            if on {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
                let _ = KillTimer(self.hwnd, TIMER_TICK);
                self.solid_animating = false;
                self.end_light();
                if let Some(g) = self.gpu.as_mut() {
                    g.release_transient();
                }
            } else {
                SetTimer(self.hwnd, TIMER_TICK, 1000, None);
                let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
                self.tick();
                self.dirty = true;
                self.render();
            }
        }
    }

    pub fn on_foreground(&mut self, h: HWND) {
        if h.0.is_null() {
            return;
        }
        let pid = shell::window_pid(h);
        if pid == std::process::id() {
            return;
        }
        self.target = h;
        self.target_pid=pid;
        let mut profile=AppMenu::detect(self.shell.process_info(pid).0.as_deref().unwrap_or(""));
        if profile==AppMenu::Files {
            let mut buf=[0u16;64];
            let n=unsafe{GetClassNameW(h,&mut buf)} as usize;
            if !matches!(String::from_utf16_lossy(&buf[..n]).as_str(),"CabinetWClass"|"ExploreWClass") {
                profile=AppMenu::Generic;
            }
        }
        let name = match self.names.get(&pid) {
            Some(n) => n.clone(),
            None => {
                let (exe, aumid) = self.shell.process_info(pid);
                let aumid = shell::window_aumid(h).or(aumid);
                let is = |suffix: &str| exe.as_deref().is_some_and(|e| e.to_lowercase().ends_with(suffix));
                let name = if is("\\explorer.exe") {
                    "File Explorer".to_string()
                } else {
                    shell::friendly_name(exe.as_deref(), aumid.as_deref(), "File Explorer")
                };
                // a bare exe name ("notepad") reads better capitalized, like a real app name
                let mut c = name.chars();
                let name = match c.next() {
                    Some(f) if f.is_lowercase() => f.to_uppercase().chain(c).collect(),
                    _ => name,
                };
                // ApplicationFrameHost hosts many UWP apps under one pid: don't cache those
                if !is("applicationframehost.exe") {
                    self.names.insert(pid, name.clone());
                }
                name
            }
        };
        if name != self.app_name || self.profile!=profile {
            self.profile=profile;
            self.app_name = name;
            self.dirty = true;
            self.render();
        }
    }

    /// Clock every second; battery too; the network every 5 s.
    fn tick(&mut self) {
        let c = clock_text();
        if c != self.clock {
            self.clock = c;
            self.dirty = true;
        }

        let b = power();
        if b != self.battery {
            self.battery = b;
            self.dirty = true;
        }
        if let Some(n) = net_now().filter(|n| *n != self.net) {
            self.net = n;
            self.dirty = true;
        }
    }

    pub fn handle(&mut self, e: BarEv) -> Option<BarAct> {
        match e {
            BarEv::Down(x) => {
                if self.light_slot(self.slot_at(x)).is_some() {
                    self.light.down = true;
                    self.hover = self.slot_at(x);
                    self.dirty = true;
                }
            }
            BarEv::Move(x,y) => {
                if !self.tracking {
                    let mut t = TRACKMOUSEEVENT { cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: self.hwnd, dwHoverTime: 0 };
                    unsafe {
                        let _ = TrackMouseEvent(&mut t);
                    }
                    self.tracking = true;
                }
                let h = self.slot_at(x);
                let left = self.light_slot(h).is_some();
                if h != self.hover || left {
                    self.dirty = true;
                }
                self.hover = h;
                if left {
                    self.light.pointer = (x as f32 / self.dpi as f32, y as f32 / self.dpi as f32);
                    if !self.light.ticking {
                        self.anim_clock.reset();
                    }
                    self.light.ticking = true;
                } else {
                    self.end_light();
                }
            }
            BarEv::Leave => {
                self.end_light();
                self.tracking = false;
                if self.hover.is_some() {
                    self.hover = None;
                    self.dirty = true;
                }
            }
            BarEv::Up(x) => {
                self.light.down = false;
                self.dirty = true;
                let i = self.slot_at(x)?;
                return self.click(i);
            }
            BarEv::RightUp(x) => {
                let i = self.slot_at(x)?;
                match self.slots[i].item {
                    Item::Battery => shell::launch("ms-settings:batterysaver"),
                    Item::Net => shell::launch("ms-settings:network-wifi"),
                    Item::Logo | Item::App | Item::Menu(_) => return self.show_menu_visibility_popup(i),
                    _ => {}
                }
            }
            BarEv::Timer(TIMER_TICK) => self.tick(),
            BarEv::Timer(TIMER_DISPLAY) => {
                unsafe {
                    let _ = KillTimer(self.hwnd, TIMER_DISPLAY);
                }
                self.place();
            }
            BarEv::Timer(TIMER_WALLPAPER) => {
                unsafe { let _ = KillTimer(self.hwnd, TIMER_WALLPAPER); }
                crate::gfx::forget_desktop();
                self.load_frost();
            }
            BarEv::Timer(_) => {}
            BarEv::Display => unsafe {
                // let Windows settle (several messages arrive per change), then refit once
                SetTimer(self.hwnd, TIMER_DISPLAY, 400, None);
            },
            BarEv::AppBar(1 /* ABN_POSCHANGED */, _) => {
                if !self.hidden {
                    self.reserve();
                }
            }
            BarEv::AppBar(2 /* ABN_FULLSCREENAPP */, _) => return Some(BarAct::Fullscreen),
            BarEv::AppBar(..) => {}

            BarEv::Wallpaper => {
                crate::gfx::forget_desktop();
                self.load_frost();
                unsafe { SetTimer(self.hwnd, TIMER_WALLPAPER, 3500, None) };
                self.render();
            }
        }
        self.render();
        None
    }

    /// Settings: the solid mode is on or off. Off, a bar that is solid right now goes back to the usual look.
    pub fn set_solid_option(&mut self, on: bool) {
        self.solid_opt = on;
        if !on {
            self.set_covered(false);
            self.render();
        }
    }

    /// Settings: Reduce motion snaps the solid bar instead of crossfading it.
    pub fn set_reduce_motion(&mut self, on: bool) {
        self.reduce_motion = on;
    }

    /// Once per refresh (main.rs, next to the fullscreen check): is a maximized window under the bar? Asks Windows
    /// only while the option is on (a walk over the top-level windows); no hooks, no timer of its own.
    pub fn poll_covered(&mut self) {
        if !self.solid_opt || self.hidden {
            return;
        }
        // a full-screen window covers the bar too, but there the bar has its dark strip instead (set_over_app)
        let covered = !self.over_app && unsafe { covers_bar(self.px(H)) };
        self.set_covered(covered);
        self.render();
    }

    fn set_covered(&mut self, on: bool) {
        if on == self.covered {
            return;
        }
        self.covered = on;
        if on {
            self.solid_dark = crate::sysctl::system_dark();
        }
        if self.reduce_motion {
            self.solid_mix = if on { 1.0 } else { 0.0 };
            self.solid_animating = false;
            self.dirty = true;
        } else {
            if !self.solid_animating {
                self.anim_clock.reset();
            }
            self.solid_animating = true;
            self.dirty = true;
        }
    }

    /// True while solid-bar crossfade or hover-capsule spotlight glide is active.
    #[allow(dead_code)]
    pub fn animating(&self) -> bool {
        !self.hidden && (self.solid_animating || self.light.ticking)
    }

    /// Advance refresh-rate-independent animations (`anim::FrameClock` + `anim::exp_smooth`).
    #[allow(dead_code)]
    pub fn anim_tick(&mut self) {
        if self.hidden {
            self.solid_animating = false;
            self.light.ticking = false;
            return;
        }
        let dt = self.anim_clock.tick() as f32;
        let mut changed = false;
        if self.solid_animating {
            let target = if self.covered { 1.0 } else { 0.0 };
            if self.reduce_motion {
                self.solid_mix = target;
                self.solid_animating = false;
            } else {
                self.solid_mix = crate::anim::exp_smooth_f32(self.solid_mix, target, 26.0, dt);
                if (self.solid_mix - target).abs() <= 0.002 {
                    self.solid_mix = target;
                    self.solid_animating = false;
                }
            }
            changed = true;
        }
        if self.light.ticking {
            if let Some((tx, tw)) = self.light_slot(self.hover) {
                let (cx, cw) = self.light.capsule.unwrap_or((tx, tw));
                if self.reduce_motion || (tx - cx).abs() > 150.0 {
                    self.light.capsule = Some((tx, tw));
                    self.light.ticking = false;
                } else {
                    let nx = crate::anim::exp_smooth_f32(cx, tx, 42.0, dt);
                    let nw = crate::anim::exp_smooth_f32(cw, tw, 42.0, dt);
                    if (tx - nx).abs() + (tw - nw).abs() < 0.35 {
                        self.light.capsule = Some((tx, tw));
                        self.light.ticking = false;
                    } else {
                        self.light.capsule = Some((nx, nw));
                    }
                }
                changed = true;
            } else {
                self.end_light();
                changed = true;
            }
        }
        if changed {
            self.dirty = true;
            self.render();
        }
    }

    /// Draw again from scratch (the interface language changed).
    pub fn redraw(&mut self) {
        self.dirty = true;
        self.render();
    }

    pub fn set_option(&mut self, o: BarOpt, on: bool) {
        let f = match o {
            BarOpt::BatteryPercent => &mut self.battery_pct,
            BarOpt::TrayIcons => &mut self.tray,
        };
        if *f == on {
            return;
        }
        *f = on;
        self.dirty = true;
        self.render();
    }

    pub fn set_menu_visibility(&mut self, hide_all: bool, hidden: Vec<String>) {
        if self.hide_menus == hide_all && self.hidden_menus == hidden {
            return;
        }
        self.hide_menus = hide_all;
        self.hidden_menus = hidden;
        self.dirty = true;
        self.render();
    }

    fn is_menu_hidden(&self, name: &str) -> bool {
        self.hidden_menus.iter().any(|m| m.eq_ignore_ascii_case(name))
    }

    fn show_menu_visibility_popup(&mut self, i: usize) -> Option<BarAct> {
        enum CtxAct {
            HideOne(String),
            ShowOne(String),
            Customize,
            RestoreAll,
        }
        let item = self.slots.get(i)?.item;
        let x_px = self.px(self.slots[i].x);
        let mut entries = Vec::new();
        let mut acts = Vec::new();
        if let Item::Menu(name) = item {
            let cap = bar_caption(name);
            entries.push(Entry::named(crate::i18n::fmt!("Hide \"{cap}\"", "隐藏“{cap}”")));
            acts.push(CtxAct::HideOne(name.to_string()));
        }
        if !self.hidden_menus.is_empty() {
            if !entries.is_empty() {
                entries.push(Entry::Sep);
                acts.push(CtxAct::Customize); // placeholder aligned with Sep (never selectable)
            }
            for name in self.hidden_menus.clone() {
                let cap = bar_caption_str(&name);
                entries.push(Entry::named(crate::i18n::fmt!("Show \"{cap}\"", "显示“{cap}”")));
                acts.push(CtxAct::ShowOne(name));
            }
        }
        if !entries.is_empty() {
            entries.push(Entry::Sep);
            acts.push(CtxAct::Customize); // placeholder for Sep
        }
        entries.push(Entry::item("Customize menu items…"));
        acts.push(CtxAct::Customize);
        if self.hide_menus || !self.hidden_menus.is_empty() {
            entries.push(Entry::item("Show all menus"));
            acts.push(CtxAct::RestoreAll);
        }
        self.end_light();
        self.open = Some(i);
        self.dirty = true;
        self.render();
        let chosen = menu::popup(self.hwnd, &entries, menu::Anchor::Point(x_px, self.px(H) + 2), self.dpi);
        self.open = None;
        self.hover = None;
        self.dirty = true;
        let Some(row) = chosen else {
            self.render();
            return None;
        };
        match acts.into_iter().nth(row)? {
            CtxAct::HideOne(name) => {
                if !self.is_menu_hidden(&name) {
                    self.hidden_menus.push(name);
                }
                self.render();
                Some(BarAct::MenuVisibility(self.hide_menus, self.hidden_menus.clone()))
            }
            CtxAct::ShowOne(name) => {
                self.hide_menus = false;
                self.hidden_menus.retain(|m| !m.eq_ignore_ascii_case(&name));
                self.render();
                Some(BarAct::MenuVisibility(self.hide_menus, self.hidden_menus.clone()))
            }
            CtxAct::Customize => {
                self.render();
                Some(BarAct::OpenMenuSettings)
            }
            CtxAct::RestoreAll => {
                self.hide_menus = false;
                self.hidden_menus.clear();
                self.render();
                Some(BarAct::MenuVisibility(self.hide_menus, self.hidden_menus.clone()))
            }
        }
    }

    pub fn set_open_extra(&mut self, e: Option<Extra>) {
        let want = e.and_then(|e| {
            self.slots.iter().position(|s| {
                matches!(
                    (s.item, e),
                    (Item::Chevron, Extra::Tray)
                        | (Item::Net, Extra::ControlCenter)
                        | (Item::Clock, Extra::Notifications)
                        | (Item::Apps, Extra::Launchpad)
                        | (Item::Search, Extra::Spotlight)
                )
            })
        });
        if want != self.open {
            self.open = want;
            self.dirty = true;
            self.render();
        }
    }

    pub fn extra_span(&self, e: Extra) -> Option<(i32, i32)> {
        let item = match e {
            Extra::Tray => Item::Chevron,
            Extra::ControlCenter => Item::Net,
            Extra::Notifications => Item::Clock,
            Extra::Settings => Item::Logo,
            Extra::Launchpad => Item::Apps,
            Extra::Spotlight => Item::Search,
            Extra::Clipboard | Extra::SysMon => Item::Logo,
        };
        self.slots.iter().find(|s| s.item == item).map(|s| (self.px(s.x), self.px(s.x + s.w)))
    }

    pub fn bottom_px(&self) -> i32 {
        self.px(H)
    }

    fn slot_at(&self, x_px: i32) -> Option<usize> {
        let x = x_px as f64 / self.dpi;
        self.slots.iter().position(|s| x >= s.x - GAP && x < s.x + s.w + GAP)
    }

    fn click(&mut self, i: usize) -> Option<BarAct> {
        let s = &self.slots[i];
        let r = self.px(s.x + s.w);
        match s.item {
            Item::Logo | Item::App | Item::Menu(_) => return self.show_menu(i),
            Item::Chevron => return Some(BarAct::Flyout(Extra::Tray, r)),
            Item::Battery => {
                shell::launch("ms-settings:powersleep");
                return None;
            }
            Item::Net => return Some(BarAct::Flyout(Extra::ControlCenter, r)),
            Item::Search => return Some(BarAct::Flyout(Extra::Spotlight, r)),
            Item::Apps => return Some(BarAct::Flyout(Extra::Launchpad, r)),
            Item::Clock => return Some(BarAct::Flyout(Extra::Notifications, r)),
        }
    }

    // -------------------------------------------------------------- menus

    fn show_menu(&mut self, mut i: usize) -> Option<BarAct> {
        let mut path = Vec::new();
        loop {
            let (entries, acts) = if path.is_empty() {
                self.menu_entries(self.slots[i].item)
            } else {
                let Item::Menu(name) = self.slots[i].item else { return None };
                let Some(rows) = native_level(self.target, name, &path) else {
                    path.pop();
                    continue;
                };
                split(rows)
            };
            self.end_light();
            self.open = Some(i);
            self.dirty = true;
            self.render();
            let neighbour = |x| self.slot_at(x).is_some_and(|n| n!=i &&
                matches!(self.slots[n].item, Item::Logo | Item::App | Item::Menu(_)));
            let result = menu::bar_popup(self.hwnd, &entries, self.px(self.slots[i].x), self.px(H)+2, self.dpi, &neighbour);
            self.open = None;
            self.hover = None;
            self.dirty = true;
            if let menu::MenuResult::Step(right) = result {
                path.clear();
                let n = self.slots.len();
                for _ in 0..n {
                    i = if right { (i + 1) % n } else { (i + n - 1) % n };
                    if matches!(self.slots[i].item, Item::Logo | Item::App | Item::Menu(_)) { break; }
                }
                continue;
            }
            if let menu::MenuResult::BarClick(x) = result {
                path.clear();
                if let Some(next) = self.slot_at(x).filter(|&next| next != i) {
                    if matches!(self.slots[next].item, Item::Logo | Item::App | Item::Menu(_)) {
                        i = next;
                        continue;
                    }
                    self.render();
                    return self.click(next);
                }
            }
            self.render();
            return match result {
                menu::MenuResult::Chosen(row) => match acts.into_iter().nth(row)? {
                    Do::Child(index, label) => { path.push((index, label)); continue; }
                    Do::Parent => { path.pop(); continue; }
                    action => self.run(action),
                },
                _ => None,
            };
        }
    }

    fn menu_entries(&mut self, item: Item) -> (Vec<Entry>, Vec<Do>) {
        let app = self.display_app_name().to_string();
        if let Item::Menu(name) = item {
            if self.target_ok() {
                if let Some(rows) = native_menu(self.target, name) { return split(rows); }
                if let Some(rows)=self.profile.commands(name) {return split(rows);}
            }
        }
        match item {
            Item::Logo => self.system_menu(),
            Item::App => split(vec![
                (Entry::item(crate::i18n::fill("Hide {}", &app)), Do::HideApp),
                (Entry::item("Hide Others"), Do::HideOthers),
                (Entry::Sep, Do::None),
                (Entry::item(crate::i18n::fill("Quit {}", &app)), Do::QuitApp),
            ]),
            Item::Menu("File") => split(vec![
                (Entry::item("New Window").gesture("Ctrl+N"), Do::Keys(&[VK_CONTROL, b'N'])),
                (Entry::item("New Tab").gesture("Ctrl+T"), Do::Keys(&[VK_CONTROL, b'T'])),
                (Entry::item("Open…").gesture("Ctrl+O"), Do::Keys(&[VK_CONTROL, b'O'])),
                (Entry::Sep, Do::None),
                (Entry::item("Save").gesture("Ctrl+S"), Do::Keys(&[VK_CONTROL, b'S'])),
                (Entry::item("Save As…").gesture("Ctrl+Shift+S"), Do::Keys(&[VK_CONTROL, VK_SHIFT, b'S'])),
                (Entry::item("Print…").gesture("Ctrl+P"), Do::Keys(&[VK_CONTROL, b'P'])),
                (Entry::Sep, Do::None),
                (Entry::item("Close Window").gesture("Alt+F4"), Do::CloseWindow),
            ]),
            Item::Menu("Edit") => split(vec![
                (Entry::item("Undo").gesture("Ctrl+Z"), Do::Keys(&[VK_CONTROL, b'Z'])),
                (Entry::item("Redo").gesture("Ctrl+Y"), Do::Keys(&[VK_CONTROL, b'Y'])),
                (Entry::Sep, Do::None),
                (Entry::item("Cut").gesture("Ctrl+X"), Do::Keys(&[VK_CONTROL, b'X'])),
                (Entry::item("Copy").gesture("Ctrl+C"), Do::Keys(&[VK_CONTROL, b'C'])),
                (Entry::item("Paste").gesture("Ctrl+V"), Do::Keys(&[VK_CONTROL, b'V'])),
                (Entry::item("Select All").gesture("Ctrl+A"), Do::Keys(&[VK_CONTROL, b'A'])),
                (Entry::Sep, Do::None),
                (Entry::item("Find…").gesture("Ctrl+F"), Do::Keys(&[VK_CONTROL, b'F'])),
                (Entry::Sep, Do::None),
                (Entry::item("Emoji & Symbols").gesture("Win+."), Do::Keys(&[VK_LWIN, 0xBE])),
            ]),
            Item::Menu("View") => split(vec![
                (Entry::item("Enter Full Screen").gesture("F11"), Do::Keys(&[VK_F11])),
                (Entry::Sep, Do::None),
                (Entry::item("Zoom In").gesture("Ctrl+="), Do::Keys(&[VK_CONTROL, 0xBB])),
                (Entry::item("Zoom Out").gesture("Ctrl+-"), Do::Keys(&[VK_CONTROL, 0xBD])),
                (Entry::item("Actual Size").gesture("Ctrl+0"), Do::Keys(&[VK_CONTROL, b'0'])),
            ]),
            Item::Menu("Window") => {
                let mut rows = vec![
                    (Entry::item("Minimize").gesture("Win+↓"), Do::Minimize),
                    (Entry::item("Zoom"), Do::Zoom),
                    (Entry::Sep, Do::None),
                    (Entry::item("Move to Left Half").gesture("Win+←"), Do::Keys(&[VK_LWIN, 0x25])),
                    (Entry::item("Move to Right Half").gesture("Win+→"), Do::Keys(&[VK_LWIN, 0x27])),
                    (Entry::Sep, Do::None),
                    (Entry::item("通知中心").gesture("Ctrl+Alt+N"), Do::Notifications),
                    (Entry::item("Show Desktop").gesture("Win+D"), Do::KeysNow(&[VK_LWIN, b'D'])),
                    (Entry::item("New Desktop").gesture("Win+Ctrl+D"), Do::KeysNow(&[VK_LWIN, VK_CONTROL, b'D'])),
                    (Entry::item("Previous Desktop").gesture("Win+Ctrl+←"), Do::KeysNow(&[VK_LWIN, VK_CONTROL, 0x25])),
                    (Entry::item("Next Desktop").gesture("Win+Ctrl+→"), Do::KeysNow(&[VK_LWIN, VK_CONTROL, 0x27])),
                ];
                if self.target_ok() {
                    let pid = shell::window_pid(self.target);
                    let windows = self.shell.app_windows();
                    for (n, w) in windows.iter().filter(|w| w.pid == pid && !w.title.is_empty()).take(8).enumerate() {
                        if n == 0 { rows.push((Entry::Sep, Do::None)); }
                        let title: String = w.title.chars().take(48).collect();
                        rows.push((Entry::named(title).checked(w.hwnd == self.target), Do::Raise(w.hwnd, pid)));
                    }
                }
                split(rows)
            },
            Item::Menu(_) => split(vec![
                (Entry::item(crate::i18n::fill("{} Help", &app)).gesture("F1"), Do::Keys(&[0x70])),
                (Entry::item("Windows Tips"), Do::Launch("ms-get-started:")),
            ]),
            _ => unreachable!("only menu titles have entries"),
        }
    }

    fn system_menu(&self) -> (Vec<Entry>, Vec<Do>) {
        split(vec![
            (Entry::item("About This PC"), Do::Launch("ms-settings:about")),
            (Entry::Sep, Do::None),
            (Entry::item("System Settings…"), Do::Launch("ms-settings:")),
            (Entry::item("Microsoft Store…"), Do::Launch("ms-windows-store:")),
            (Entry::Sep, Do::None),
            (Entry::item("Force Quit…").gesture("Ctrl+Shift+Esc"), Do::Launch("taskmgr.exe")),
            (Entry::item("Clipboard History…").gesture("Win+V"), Do::Clipboard),
            (Entry::item("Activity & Memory Monitor…"), Do::SysMon),
            (Entry::item("Reclaim Windows Memory"), Do::ReclaimMem),
            (Entry::Sep, Do::None),
            (Entry::item("Sleep"), Do::Sleep),
            (Entry::item("Restart…"), Do::Restart),
            (Entry::item("Shut Down…"), Do::ShutDown),
            (Entry::Sep, Do::None),
            (Entry::item("Lock Screen").gesture("Win+L"), Do::Lock),
            (Entry::Sep, Do::None),
            (Entry::item("Show Battery Percentage").checked(self.battery_pct), Do::Opt(BarOpt::BatteryPercent)),
            (Entry::item("Background apps button").checked(self.tray), Do::Opt(BarOpt::TrayIcons)),
            (Entry::Sep, Do::None),
            (Entry::item("Automatically Hide Dock").checked(self.auto_hide_dock), Do::AutoHide),
            (Entry::item("Open Dock at Login").checked(at_login()), Do::Login),
            (Entry::item("Dock Settings…"), Do::Settings),
            (Entry::item("Quit Dock"), Do::Quit),
        ])
    }

    fn target_ok(&self) -> bool {
        !self.target.0.is_null() && unsafe { IsWindow(self.target) }.as_bool() && self.target_pid!=0 && shell::window_pid(self.target)==self.target_pid
    }

    fn run(&mut self, d: Do) -> Option<BarAct> {
        match d {
            Do::None | Do::Child(..) | Do::Parent => {}
            Do::Native(hwnd, pid, name, index, id, label, path) => {
                // Native File > Exit must have the same guard as the Dock.
                let command = label.split('\t').next().unwrap_or("").replace('&', "").to_lowercase();
                if ["exit", "quit", "退出", "結束", "关闭所有", "close all"].iter().any(|s| command.starts_with(s)) {
                    let app = self.display_app_name().to_string();
                    let body = crate::i18n::fmt!("Run {command} for {app}?", "确定对 {app} 执行“{command}”吗？");
                    let h_raw = hwnd.0 as isize;
                    crate::alert::post(crate::alert::AlertReq {
                        icon: crate::alert::AlertIcon::Quit,
                        title: app,
                        body,
                        confirm_label: crate::i18n::t("Quit").into(),
                        cancel_label: Some(crate::i18n::t("Cancel").into()),
                        tone: crate::alert::AlertTone::Destructive,
                        default_confirm: false,
                        on_confirm: Some(Box::new(move || {
                            let h = HWND(h_raw as *mut _);
                            if unsafe { IsWindow(h) }.as_bool() && pid != 0 && shell::window_pid(h) == pid {
                                if let Some(rows) = native_level(h, name, &path) {
                                    if matches!(rows.get(index), Some((_, Do::Native(_, _, _, _, now, text, _))) if *now == id && *text == label) {
                                        unsafe { let _ = PostMessageW(h, WM_COMMAND, WPARAM(id as usize), LPARAM(0)); }
                                    }
                                }
                            }
                        })),
                    });
                    return None;
                }
                // Recheck identity, command and enabled state after the popup.
                if hwnd == self.target && self.target_ok() && shell::window_pid(hwnd) == pid {
                    if let Some(rows) = native_level(hwnd, name, &path) {
                        if matches!(rows.get(index), Some((_, Do::Native(_, _, _, _, now, text, _))) if *now == id && *text == label) {
                            unsafe { let _ = PostMessageW(hwnd, WM_COMMAND, WPARAM(id as usize), LPARAM(0)); }
                        }
                    }
                }
            }
            Do::Keys(k) => {
                // hand focus back to the app the user was in, then send it the shortcut
                if self.target_ok() {
                    shell::activate(self.target);
                    if unsafe { GetForegroundWindow() } == self.target { key(k); }
                }
            }
            Do::Raise(h, pid) => if pid != 0 && shell::window_pid(h) == pid { shell::activate(h); },
            Do::Notifications => return Some(BarAct::Flyout(Extra::Notifications, unsafe { GetSystemMetrics(SM_CXSCREEN) } - 10)),
            Do::Clipboard => return Some(BarAct::Flyout(Extra::Clipboard, 0)),
            Do::SysMon => return Some(BarAct::Flyout(Extra::SysMon, 0)),
            Do::ReclaimMem => {
                crate::win_takeover::reclaim_async();
            }
            Do::KeysNow(k) => key(k),
            Do::Launch(t) => shell::launch(t),
            Do::HideApp | Do::QuitApp | Do::HideOthers => {
                if self.target_ok() {
                    let pid = shell::window_pid(self.target);
                    let others = matches!(d, Do::HideOthers);
                    let wins: Vec<_> = self.shell.app_windows().into_iter()
                        .filter(|w| (w.pid != pid) == others).map(|w| w.hwnd).collect();
                    if matches!(d, Do::QuitApp) {
                        let targets: Vec<(isize, u32)> = wins.into_iter().map(|h| (h.0 as isize, pid)).collect();
                        crate::alert::confirm_close_all(self.display_app_name(), targets);
                    } else {
                        crate::genie::remember_hidden(&wins);
                        crate::genie::minimize_all(&wins);
                    }
                }
            }
            Do::CloseWindow => {
                if self.target_ok() {
                    shell::close(self.target);
                }
            }
            Do::Minimize => {
                if self.target_ok() {
                    shell::minimize(self.target);
                }
            }
            Do::Zoom => {
                if self.target_ok() {
                    let cmd = if unsafe { IsZoomed(self.target) }.as_bool() { SC_RESTORE } else { SC_MAXIMIZE };
                    unsafe {
                        let _ = PostMessageW(self.target, WM_SYSCOMMAND, WPARAM(cmd as usize), LPARAM(0));
                    }
                }
            }
            Do::Sleep => unsafe {
                if let Err(err) = with_power_privilege(|| {
                    if SetSuspendState(false, false, false).as_bool() { Ok(()) }
                    else { Err(windows::core::Error::from_win32()) }
                }) {
                    crate::alert::warn(
                        crate::i18n::t("Sleep"),
                        format!("{}\n{err}", crate::i18n::t("Windows could not enter sleep.")),
                    );
                }
            },
            Do::Restart => PowerAction::Restart.run(self.hwnd),
            Do::ShutDown => PowerAction::ShutDown.run(self.hwnd),
            Do::Lock => unsafe {
                let _ = LockWorkStation();
            },
            Do::AutoHide => return Some(BarAct::ToggleAutoHide),
            Do::Opt(o) => {
                let f = match o {
                    BarOpt::BatteryPercent => &mut self.battery_pct,
                    BarOpt::TrayIcons => &mut self.tray,
                };
                *f = !*f;
                let on = *f;
                self.dirty = true;
                self.render();
                return Some(BarAct::Option(o, on));
            }
            Do::Login => toggle_login(),
            Do::Settings => return Some(BarAct::OpenSettings),
            Do::Quit => crate::alert::confirm_quit_dock(),
        }
        None
    }



    // -------------------------------------------------------------- layout and drawing

    fn display_app_name(&self) -> &str {
        match (self.app_name.as_str(), crate::i18n::lang()) {
            ("File Explorer", crate::i18n::Lang::ZhCn) => "访达",
            ("File Explorer", _) => crate::i18n::t("File Explorer"),
            _ => &self.app_name,
        }
    }

    fn font(&self, weight: i32) -> Font {
        Font { face: gfx::ui_face(), px: (FONT_PX * self.dpi).round() as i32, weight }
    }

    fn glyph_font(&self, px: f64) -> Font {
        Font { face: gfx::ICONS, px: (px * self.dpi).round() as i32, weight: 400 }
    }

    fn text_w(&self, s: &str, f: Font) -> f64 {
        crate::dwrite::measure_px(s, f)
            .map(|(w, _)| w as f64 / self.dpi)
            .unwrap_or_else(|| gfx::smooth_text_width(s, f) / self.dpi)
    }

    fn battery_text(&self) -> String {
        match self.battery {
            // macOS hides the number by default; we still show it when the battery runs low
            Some((pct, ac, _)) if self.battery_pct || (pct <= 20 && !ac) => format!("{pct}%"),
            _ => String::new(),
        }
    }

    /// Content width (DIPs) of each item.
    fn content_w(&self, it: Item) -> f64 {
        match it {
            Item::Logo => 15.0,
            Item::App => self.text_w(self.display_app_name(), self.font(600)),
            Item::Menu(m) => self.text_w(bar_caption(m), self.font(500)),
            Item::Chevron => 18.,
            Item::Battery => {
                let t = self.battery_text();
                if t.is_empty() { 26.0 } else { self.text_w(&t, self.font(400)) + 6.0 + 26.0 }
            }
            Item::Net => if matches!(self.net, Net::WifiLimited | Net::WiredLimited) { 17.0 + NET_BANG } else { 17.0 },
            Item::Search => self.text_w("\u{E721}", self.glyph_font(GLYPH_PX)),
            Item::Apps => 16.,
            Item::Clock => self.text_w(&self.clock, self.font(500)),
        }
    }

    fn layout(&mut self) {
        let mut slots = Vec::new();
        let mut x = SIDE;
        let mut push_left = |it: Item| {
            let w = self.content_w(it) + PAD_X * 2.0;
            slots.push(Slot { item: it, x: x + GAP, w });
            x += w + GAP * 2.0;
        };
        push_left(Item::Logo);
        push_left(Item::App);
        if !self.hide_menus {
            for name in ["File", "Edit", "View"].into_iter()
                .chain(self.profile.titles().iter().copied())
                .chain(["Window", "Help"])
            {
                if !self.is_menu_hidden(name) {
                    push_left(Item::Menu(name));
                }
            }
        }
        let mut right = vec![];
        if self.tray {
            right.push(Item::Chevron);
        }
        if self.battery.is_some() {
            right.push(Item::Battery);
        }
        right.extend([Item::Net, Item::Apps, Item::Search, Item::Clock]);
        let mut x = self.screen_w - SIDE;
        for it in right.into_iter().rev() {
            let w = self.content_w(it) + PAD_X * 2.0;
            let gap=if matches!(it,Item::Clock|Item::Battery){2.5}else{0.5};
            x -= w + gap;
            slots.push(Slot { item: it, x, w });
            x -= gap;
        }
        // Right-hand status controls take priority over trailing menus on narrow displays.
        slots.retain(|s| !matches!(s.item, Item::Menu(_) | Item::App) || s.x + s.w + GAP <= x);
        self.slots = slots;
    }

    fn light_slot(&self,i:Option<usize>)->Option<(f32,f32)> {
        if self.open.is_some() || self.hidden {return None;}
        let s=self.slots.get(i?)?;
        Some((s.x as f32,s.w as f32))
    }

    fn end_light(&mut self) {
        self.light = BarLight::default();
    }

    fn ensure_tex_with(
        surf: &mut GpuSurface,
        tex_sizes: &mut HashMap<u64, (u32, u32)>,
        key: u64,
        build: impl FnOnce() -> Option<Pixmap>,
    ) -> Option<(u32, u32)> {
        if surf.has_texture(key) {
            if let Some(&sz) = tex_sizes.get(&key) {
                return Some(sz);
            }
        }
        let pm = build()?;
        let sz = (pm.width(), pm.height());
        if !surf.ensure_texture(key, &pm, false) {
            return None;
        }
        if tex_sizes.len() >= 512 {
            tex_sizes.clear();
        }
        tex_sizes.insert(key, sz);
        Some(sz)
    }

    fn push_text_quad(
        surf: &mut GpuSurface,
        dl: &mut GpuDrawList,
        tex_sizes: &mut HashMap<u64, (u32, u32)>,
        s: &str,
        f: Font,
        x: f32,
        mid: f32,
        dpi: f32,
        text_dark: bool,
        solid_opaque: bool,
    ) {
        if s.is_empty() {
            return;
        }
        let rf = gfx::resolve_font(s, f);
        let key = gpu_ui::text_tex_key(s, rf.face, rf.px, rf.weight, (255, 255, 255)) ^ 0x4D42_4457;
        let sz = if surf.has_texture(key) {
            tex_sizes.get(&key).copied()
        } else {
            None
        }
        .or_else(|| {
            let mask = crate::dwrite::rasterize(s, f, false)?;
            if !surf.ensure_texture_rgba(key, mask.w, mask.h, &mask.bgra, false) {
                return None;
            }
            if tex_sizes.len() >= 512 {
                tex_sizes.clear();
            }
            tex_sizes.insert(key, (mask.w, mask.h));
            Some((mask.w, mask.h))
        });
        let Some((tw, th)) = sz else {
            return;
        };
        let px = x.round();
        let py = (mid - th as f32 / 2.0).round();
        if solid_opaque {
            // Opaque SolidBar / OverApp strip: true DirectWrite ClearType RGB subpixel sharpness!
            let col = if text_dark { [0.0, 0.0, 0.0, 1.0] } else { [1.0, 1.0, 1.0, 1.0] };
            dl.push_cleartype_text(key, px, py, tw as f32, th as f32, col);
        } else if text_dark {
            dl.push_dwrite_gray_text(key, px, py, tw as f32, th as f32, [0.0, 0.0, 0.0, 1.0]);
        } else {
            dl.push_dwrite_gray_text(key, px, py + (0.5 * dpi).max(1.0).round(), tw as f32, th as f32, [0.0, 0.0, 0.0, 0.30]);
            dl.push_dwrite_gray_text(key, px, py, tw as f32, th as f32, [1.0, 1.0, 1.0, 1.0]);
        }
    }

    fn build_gpu_frame(
        &self,
        surf: &mut GpuSurface,
        dl: &mut GpuDrawList,
        tex_sizes: &mut HashMap<u64, (u32, u32)>,
        w: u32,
        h: u32,
    ) {
        use std::hash::{Hash, Hasher};
        dl.clear();
        let dpi = self.dpi as f32;
        let text_dark = !self.over_app && if self.solid_mix >= 0.5 { !self.solid_dark } else { self.dark_text };

        // Pass 1: Analytical SolidBar / Clear plate crossfade
        if self.over_app {
            dl.push_plate(PlateSpec {
                rect: [0.0, 0.0, w as f32, h as f32],
                radius: 0.0,
                dpi,
                style: PlateStyle::SolidBar,
                tint_rgba: gpu_ui::rgba8_f32((0x1E, 0x1C, 0x1C, 0xFF)),
                solid_mix: 1.0,
                alpha: 1.0,
                ..Default::default()
            });
        } else {
            let v = if self.solid_dark { 30 } else { 246 };
            dl.push_plate(PlateSpec {
                rect: [0.0, 0.0, w as f32, h as f32],
                radius: 0.0,
                dpi,
                style: PlateStyle::SolidBar,
                tint_rgba: gpu_ui::rgba8_f32((v, v, v, 255)),
                solid_mix: self.solid_mix,
                alpha: 1.0,
                ..Default::default()
            });
        }

        // Open highlight / Hover GlassLight gliding capsule
        for (i, s) in self.slots.iter().enumerate() {
            if self.open == Some(i) {
                let col = if text_dark {
                    gpu_ui::rgba8_f32((0, 0, 0, 0x26))
                } else {
                    gpu_ui::rgba8_f32((255, 255, 255, 0x34))
                };
                dl.push_rrect(s.x as f32 * dpi, 2.0 * dpi, s.w as f32 * dpi, (H as f32 - 4.0) * dpi, 13.0 * dpi, col);
            }
        }
        if self.open.is_none() {
            if let Some((tx, tw)) = self.light_slot(self.hover) {
                let (u, v) = self.light.capsule.unwrap_or((tx, tw));
                let cut = if self.light.down { 2.0 } else { 0.0 };
                let rect = [(u + cut) * dpi, (2.0 + cut * 0.5) * dpi, (v - cut * 2.0) * dpi, (H as f32 - 4.0 - cut) * dpi];
                let base_col = if text_dark {
                    gpu_ui::rgba8_f32((10, 17, 28, 31))
                } else {
                    gpu_ui::rgba8_f32((255, 255, 255, 34))
                };
                dl.push_rrect(rect[0], rect[1], rect[2], rect[3], 13.0 * dpi, base_col);
                dl.push_glass_light(
                    rect,
                    13.0 * dpi,
                    [self.light.pointer.0 * dpi, self.light.pointer.1 * dpi],
                    58.0 * dpi,
                    gpu_ui::rgba8_f32((220, 237, 255, if self.light.down { 82 } else { 44 })),
                    gpu_ui::rgba8_f32((220, 237, 255, 168)),
                    1.15 * dpi,
                );
            }
        }

        // Foreground items
        let solid_opaque = self.over_app || self.solid_mix >= 0.99;
        let use_shadow = !text_dark && !solid_opaque && self.solid_mix < 0.5;
        let sh_dy = if use_shadow { (0.5 * dpi).max(1.0).round() } else { 0.0 };
        let fg_col = if text_dark { [0.0, 0.0, 0.0, 1.0] } else { [1.0, 1.0, 1.0, 1.0] };
        let sh_col = [0.0, 0.0, 0.0, 0.30];
        let dpi_bits = (dpi * 100.0).round() as u32;

        for s in &self.slots {
            let cx = (s.x + PAD_X) as f32 * dpi;
            let mid = H as f32 / 2.0 * dpi;
            match s.item {
                Item::Logo => {
                    let mut h = std::collections::hash_map::DefaultHasher::new();
                    (0x4C4F_474Fu64, dpi_bits).hash(&mut h);
                    let key = h.finish();
                    let lw = (16.0 * dpi).ceil().max(1.0) as u32;
                    let lh = (19.0 * dpi).ceil().max(1.0) as u32;
                    if let Some((tw, th)) = Self::ensure_tex_with(surf, tex_sizes, key, || {
                        let mut pm = Pixmap::new(lw, lh)?;
                        draw_logo(&mut pm, 0.0, 9.5 * dpi, dpi);
                        Some(pm)
                    }) {
                        let px = cx.round();
                        let py = (mid - 9.5 * dpi).round();
                        if !text_dark && !solid_opaque {
                            dl.push_crisp_quad(key, px, py + sh_dy, tw as f32, th as f32, sh_col);
                        }
                        dl.push_crisp_quad(key, px, py, tw as f32, th as f32, fg_col);
                    }
                }
                Item::App => Self::push_text_quad(surf, dl, tex_sizes, self.display_app_name(), self.font(600), cx, mid, dpi, text_dark, solid_opaque),
                Item::Menu(m) => Self::push_text_quad(surf, dl, tex_sizes, bar_caption(m), self.font(500), cx, mid, dpi, text_dark, solid_opaque),
                Item::Chevron => {
                    let passes: &[(f32, [f32; 4])] = if text_dark || solid_opaque { &[(0.0, fg_col)] } else { &[(sh_dy, sh_col), (0.0, fg_col)] };
                    for &(dy, col) in passes {
                        let mut c = col;
                        c[3] *= 245.0 / 255.0;
                        dl.push_outline(cx + 0.8 * dpi, mid - 5.2 * dpi + dy, 16.4 * dpi, 10.4 * dpi, 5.2 * dpi, 1.45 * dpi, c);
                        for dx in [5.2, 9.0, 12.8] {
                            dl.push_circle(cx + dx * dpi, mid + dy, 1.05 * dpi, col);
                        }
                    }
                }
                Item::Battery => {
                    let t = self.battery_text();
                    Self::push_text_quad(surf, dl, tex_sizes, &t, self.font(400), cx, mid, dpi, text_dark, solid_opaque);
                    let gx = cx + if t.is_empty() { 0.0 } else { (self.text_w(&t, self.font(400)) as f32 + 6.0) * dpi };
                    if let Some((pct, ac, charging)) = self.battery {
                        let mut h = std::collections::hash_map::DefaultHasher::new();
                        (0x4241_5431u64, pct, ac, charging, text_dark, dpi_bits).hash(&mut h);
                        let key = h.finish();
                        let bw = (28.0 * dpi).ceil().max(1.0) as u32;
                        let bh = (15.0 * dpi).ceil().max(1.0) as u32;
                        if let Some((tw, th)) = Self::ensure_tex_with(surf, tex_sizes, key, || {
                            let mut pm = Pixmap::new(bw, bh)?;
                            draw_battery(&mut pm, 1.0 * dpi, 1.25 * dpi, 26.0 * dpi, 12.5 * dpi, pct, ac, charging);
                            if text_dark {
                                for px in pm.pixels_mut() {
                                    let (r, g, b) = (px.red(), px.green(), px.blue());
                                    if r.max(g).max(b) - r.min(g).min(b) < 24 {
                                        *px = tiny_skia::PremultipliedColorU8::from_rgba(0, 0, 0, px.alpha()).unwrap();
                                    }
                                }
                            }
                            Some(pm)
                        }) {
                            let px = (gx - 1.0 * dpi).round();
                            let py = (mid - 7.5 * dpi).round();
                            if !text_dark && !solid_opaque {
                                dl.push_crisp_quad(key, px, py + sh_dy, tw as f32, th as f32, sh_col);
                            }
                            dl.push_crisp_quad(key, px, py, tw as f32, th as f32, [1.0, 1.0, 1.0, 1.0]);
                        }
                    }
                }
                Item::Net => {
                    let net_code: u8 = match self.net {
                        Net::Wifi(b) => b,
                        Net::Wired => 10,
                        Net::WifiLimited => 11,
                        Net::WiredLimited => 12,
                        Net::Off => 13,
                    };
                    let mut h = std::collections::hash_map::DefaultHasher::new();
                    (0x4E45_5431u64, net_code, dpi_bits).hash(&mut h);
                    let key = h.finish();
                    let nw = (24.0 * dpi).ceil().max(1.0) as u32;
                    let nh = (15.0 * dpi).ceil().max(1.0) as u32;
                    let net = self.net;
                    if let Some((tw, th)) = Self::ensure_tex_with(surf, tex_sizes, key, || {
                        let mut pm = Pixmap::new(nw, nh)?;
                        let nmid = nh as f32 * 0.5;
                        match net {
                            Net::Wired => draw_wired(&mut pm, 1.0 * dpi, nmid, dpi),
                            Net::Wifi(b) => draw_wifi(&mut pm, 1.0 * dpi, nmid - 6.25 * dpi, 17.0 * dpi, 12.5 * dpi, b, false),
                            Net::WifiLimited => {
                                draw_wifi(&mut pm, 1.0 * dpi, nmid - 6.25 * dpi, 17.0 * dpi, 12.5 * dpi, 0, true);
                                draw_bang(&mut pm, (1.0 + 17.0 + NET_BANG as f32 * 0.55) * dpi, nmid - 6.25 * dpi, 12.5 * dpi);
                            }
                            Net::WiredLimited => {
                                draw_wired(&mut pm, 1.0 * dpi, nmid, dpi);
                                draw_bang(&mut pm, (1.0 + 17.0 + NET_BANG as f32 * 0.55) * dpi, nmid - 6.25 * dpi, 12.5 * dpi);
                            }
                            Net::Off => draw_wifi_slashed(&mut pm, 1.0 * dpi, nmid - 6.25 * dpi, 17.0 * dpi, 12.5 * dpi),
                        }
                        Some(pm)
                    }) {
                        let px = (cx - 1.0 * dpi).round();
                        let py = (mid - nh as f32 * 0.5).round();
                        if !text_dark && !solid_opaque {
                            dl.push_crisp_quad(key, px, py + sh_dy, tw as f32, th as f32, sh_col);
                        }
                        dl.push_crisp_quad(key, px, py, tw as f32, th as f32, fg_col);
                    }
                }
                Item::Search => {
                    let passes: &[(f32, [f32; 4])] = if text_dark { &[(0.0, fg_col)] } else { &[(sh_dy, sh_col), (0.0, fg_col)] };
                    for &(dy, col) in passes {
                        let r = 4.95 * dpi;
                        let scx = cx + 6.0 * dpi;
                        let scy = mid - 1.2 * dpi + dy;
                        dl.push_outline(scx - r - 0.8 * dpi, scy - r - 0.8 * dpi, (r + 0.8 * dpi) * 2.0, (r + 0.8 * dpi) * 2.0, r + 0.8 * dpi, 1.65 * dpi, col);
                        dl.push_line(cx + 9.7 * dpi, mid + 2.5 * dpi + dy, cx + 13.4 * dpi, mid + 6.2 * dpi + dy, 1.65 * dpi, col);
                    }
                }
                Item::Apps => {
                    let passes: &[(f32, [f32; 4])] = if text_dark { &[(0.0, fg_col)] } else { &[(sh_dy, sh_col), (0.0, fg_col)] };
                    for &(dy, col) in passes {
                        for i in 0..9 {
                            dl.push_rrect(
                                cx + (0.5 + (i % 3) as f32 * 5.5) * dpi,
                                mid + ((i / 3) as f32 * 5.5 - 7.5) * dpi + dy,
                                4.0 * dpi,
                                4.0 * dpi,
                                1.3 * dpi,
                                col,
                            );
                        }
                    }
                }
                Item::Clock => Self::push_text_quad(surf, dl, tex_sizes, &self.clock, self.font(500), cx, mid, dpi, text_dark, solid_opaque),
            }
        }
    }

    pub fn render(&mut self) {
        if !self.dirty || self.hidden {
            return;
        }
        self.dirty = false;
        self.layout();
        let (w, h) = (self.px(self.screen_w).max(1) as u32, self.px(H).max(1) as u32);
        if self.gpu.is_none() {
            self.gpu = GpuSurface::new_with_tex_cap(self.hwnd, "MenuBar", 48).ok();
        }
        let Some(mut gpu) = self.gpu.take() else { return };
        if gpu.resize(w, h).is_err() {
            self.gpu = Some(gpu);
            return;
        }
        let mut dl = std::mem::take(&mut self.draw_list);
        let mut tex_sizes = std::mem::take(&mut self.tex_sizes);
        self.build_gpu_frame(&mut gpu, &mut dl, &mut tex_sizes, w, h);
        let _ = gpu.render(&mut dl, FrameOpts::default());
        self.draw_list = dl;
        self.tex_sizes = tex_sizes;
        self.gpu = Some(gpu);
    }

    /// Look at the wallpaper's top strip: bright means black content, as macOS does.
    fn load_frost(&mut self) {
        let fw = 128u32;
        let fh = (fw as f64 * self.screen_h / self.screen_w).round().max(1.0) as u32;
        if let Some(fr) = gfx::wallpaper(fw, fh) {
            let rows = ((fh as f64 * H / self.screen_h).ceil() as u32 + 1).min(fh);
            let d = fr.data();
            let n = (rows * fw) as usize;
            let sum: f64 = (0..n).map(|p| p * 4).map(|i| 0.0722 * d[i] as f64 + 0.7152 * d[i + 1] as f64 + 0.2126 * d[i + 2] as f64).sum();
            self.dark_text = n > 0 && sum / n as f64 / 255.0 > 0.62;
        }
        self.dirty = true;
    }
}

/// Render an offscreen GPU MenuBar sample to `out_dir/MenuBar.png` and return its telemetry.
#[allow(dead_code)]
pub fn render_offscreen_sample(out_dir: &std::path::Path) -> Result<gpu_ui::SurfaceTelemetry, String> {
    let _ = std::fs::create_dir_all(out_dir);
    let dpi = 1.5f64;
    let screen_w = 1280.0f64;
    let w = (screen_w * dpi).round() as u32;
    let h = (H * dpi).round() as u32;
    let mut bar = MenuBar {
        hwnd: HWND::default(),
        shell: Shell::default(),
        dpi,
        screen_w,
        screen_h: 800.0,
        appbar: false,
        hidden: false,
        over_app: false,
        tray: true,
        battery_pct: true,
        hide_menus: false,
        hidden_menus: Vec::new(),
        gpu: None,
        draw_list: GpuDrawList::new(),
        tex_sizes: HashMap::new(),
        anim_clock: crate::anim::FrameClock::new(),
        solid_animating: false,
        dark_text: false,
        slots: Vec::new(),
        light: BarLight::default(),
        hover: Some(2),
        open: None,
        target: HWND::default(),
        profile: AppMenu::Code,
        target_pid: 0,
        app_name: "Visual Studio Code".into(),
        names: HashMap::new(),
        clock: "Tue 25   10:42".into(),
        battery: Some((88, true, true)),
        net: Net::Wifi(3),
        tracking: false,
        dirty: true,
        auto_hide_dock: false,
        solid_opt: true,
        covered: true,
        solid_mix: 1.0,
        solid_dark: true,
        reduce_motion: false,
    };
    bar.layout();
    if let Some(s) = bar.slots.get(2) {
        bar.light.capsule = Some((s.x as f32, s.w as f32));
        bar.light.pointer = ((s.x + s.w * 0.5) as f32, (H * 0.5) as f32);
    }
    let mut surf = GpuSurface::new_offscreen("MenuBar", w, h).map_err(|e| format!("MenuBar offscreen init: {e}"))?;
    let mut dl = GpuDrawList::new();
    let mut tex_sizes = HashMap::new();
    bar.build_gpu_frame(&mut surf, &mut dl, &mut tex_sizes, w, h);
    let pm = surf.render_offscreen(&mut dl, FrameOpts::default(), w, h).map_err(|e| format!("MenuBar offscreen render: {e}"))?;
    let png = out_dir.join("MenuBar.png");
    if !GpuSurface::write_png(&pm, &png) {
        return Err(format!("MenuBar write_png failed: {}", png.display()));
    }
    gpu_ui::snapshot_telemetry()
        .into_iter()
        .find(|t| t.name == "MenuBar")
        .ok_or_else(|| "MenuBar telemetry missing".to_string())
}

#[cfg(test)]
#[test]
fn menubar_animating_tracks_solid_crossfade_and_light_glide() {
    let mut bar = MenuBar {
        hwnd: HWND::default(),
        shell: Shell::default(),
        dpi: 1.0,
        screen_w: 1280.0,
        screen_h: 800.0,
        appbar: false,
        hidden: false,
        over_app: false,
        tray: true,
        battery_pct: false,
        hide_menus: false,
        hidden_menus: Vec::new(),
        gpu: None,
        draw_list: GpuDrawList::new(),
        tex_sizes: HashMap::new(),
        anim_clock: crate::anim::FrameClock::new(),
        solid_animating: false,
        dark_text: false,
        slots: Vec::new(),
        light: BarLight::default(),
        hover: None,
        open: None,
        target: HWND::default(),
        profile: AppMenu::Generic,
        target_pid: 0,
        app_name: "Finder".into(),
        names: HashMap::new(),
        clock: "10:00".into(),
        battery: None,
        net: Net::Wifi(3),
        tracking: false,
        dirty: false,
        auto_hide_dock: false,
        solid_opt: true,
        covered: false,
        solid_mix: 0.0,
        solid_dark: false,
        reduce_motion: false,
    };
    assert!(!bar.animating());
    bar.set_covered(true);
    assert!(bar.animating());
    assert!(bar.solid_animating);

    // Reduce motion snaps immediately
    bar.set_reduce_motion(true);
    bar.set_covered(false);
    assert!(!bar.animating());
    assert_eq!(bar.solid_mix, 0.0);

    // Individual and full app-menu hiding
    bar.layout();
    assert!(bar.slots.iter().any(|s| s.item == Item::Menu("Edit")));
    assert!(bar.slots.iter().any(|s| s.item == Item::Menu("File")));

    bar.hidden_menus = vec!["Edit".into()];
    bar.layout();
    assert!(!bar.slots.iter().any(|s| s.item == Item::Menu("Edit")));
    assert!(bar.slots.iter().any(|s| s.item == Item::Menu("File")));
    assert!(bar.slots.iter().any(|s| s.item == Item::Logo));
    assert!(bar.slots.iter().any(|s| s.item == Item::App));

    bar.hide_menus = true;
    bar.layout();
    assert!(!bar.slots.iter().any(|s| matches!(s.item, Item::Menu(_))));
    assert!(bar.slots.iter().any(|s| s.item == Item::Logo));
    assert!(bar.slots.iter().any(|s| s.item == Item::App));
    assert!(bar.slots.iter().any(|s| s.item == Item::Net));
    assert!(bar.slots.iter().any(|s| s.item == Item::Clock));
}

#[cfg(test)]
#[test]
fn menubar_offscreen_sample_renders_via_gpu() {
    let dir = std::env::temp_dir().join(format!("macdock_menubar_sample_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let tel = render_offscreen_sample(&dir).expect("menubar::render_offscreen_sample");
    assert_eq!(tel.name, "MenuBar");
    assert_eq!(tel.backend, "d3d11_dcomp");
    assert!(tel.frames_presented >= 1);
    assert!(dir.join("MenuBar.png").is_file());
    let _ = std::fs::remove_dir_all(&dir);
}

fn menu_title(text: &str, name: &str) -> bool {
    let title = text.split(['(', '（']).next().unwrap_or("").replace('&', "");
    let title = title.trim();
    title.eq_ignore_ascii_case(name) || matches!((title, name),
        ("文件" | "檔案", "File") | ("编辑" | "編輯", "Edit") | ("查看" | "视图" | "檢視", "View") |
        ("窗口" | "視窗", "Window") | ("帮助" | "說明", "Help"))
}

#[test]
fn native_menu_mnemonics() {
    assert!(menu_title("&File", "File"));
    assert!(menu_title("编辑(&E)", "Edit"));
    assert!(!menu_title("File History", "File"));
}

#[test]
fn reads_win32_commands_without_executing_them() {
    unsafe {
        let root = CreateMenu().unwrap();
        let file = CreatePopupMenu().unwrap();
        AppendMenuW(root, MF_POPUP, file.0 as usize, w!("&File")).unwrap();
        AppendMenuW(file, MF_STRING | MF_CHECKED, 7, w!("&Open\tCtrl+O")).unwrap();
        AppendMenuW(file, MF_SEPARATOR, 0, None).unwrap();
        AppendMenuW(file, MF_STRING | MF_GRAYED, 8, w!("Save")).unwrap();
        let sub = CreatePopupMenu().unwrap();
        AppendMenuW(sub, MF_STRING, 12, w!("Document")).unwrap();
        AppendMenuW(file, MF_POPUP, sub.0 as usize, w!("Recent")).unwrap();
        let hwnd = CreateWindowExW(WINDOW_EX_STYLE::default(), w!("STATIC"), None, WS_OVERLAPPEDWINDOW,
            0, 0, 100, 100, None, root, None, None).unwrap();
        let rows = native_menu(hwnd, "File").unwrap();
        assert!(native_menu(hwnd, "Edit").is_none());
        assert!(matches!(rows[3].1, Do::Child(3, _)));
        let child = native_level(hwnd, "File", &[(3, "Recent".into())]).unwrap();
        assert!(matches!(child[0].1, Do::Parent));
        assert!(matches!(child[1].1, Do::Native(_, _, _, 1, 12, _, _)));
        assert!(native_level(hwnd, "File", &[(3, "Changed".into())]).is_none());
        DestroyWindow(hwnd).unwrap();
        assert!(matches!(&rows[0], (Entry::Item { text, gesture, checked: true, .. }, Do::Native(_, _, _, 0, 7, _, _)) if text == "Open" && gesture == "Ctrl+O"));
        assert!(matches!(rows[1], (Entry::Sep, Do::None)));
        assert!(matches!(rows[2], (Entry::Item { enabled: false, .. }, Do::None)));
    }
}

// Only inspect a submenu when requested. Revalidate every ancestor on dispatch.
fn native_menu(hwnd: HWND, name: &'static str) -> Option<Vec<(Entry, Do)>> {
    native_level(hwnd, name, &[])
}

fn native_level(hwnd: HWND, name: &'static str, path: &[(i32, String)]) -> Option<Vec<(Entry, Do)>> {
    unsafe {
        let root = GetMenu(hwnd);
        if root.0.is_null() { return None; }
        let text = |m, i| {
            let mut buf = [0u16; 256];
            let n = GetMenuStringW(m, i, Some(&mut buf), MF_BYPOSITION);
            (n > 0 && n < 255).then(|| String::from_utf16_lossy(&buf[..n as usize]))
        };
        let pos = (0..GetMenuItemCount(root).min(32)).find(|&i| text(root, i as u32).is_some_and(|s| menu_title(&s, name)))?;
        if GetMenuState(root, pos as u32, MF_BYPOSITION) & (MF_DISABLED.0 | MF_GRAYED.0) != 0 {
            return Some(vec![(Entry::item(name).enabled(false), Do::None)]);
        }
        let mut menu = GetSubMenu(root, pos);
        if menu.0.is_null() || path.len() > 8 { return None; }
        for (i, label) in path {
            let state = GetMenuState(menu, *i as u32, MF_BYPOSITION);
            if state & (MF_DISABLED.0 | MF_GRAYED.0) != 0 || text(menu, *i as u32)? != *label { return None; }
            menu = GetSubMenu(menu, *i);
            if menu.0.is_null() { return None; }
        }
        let count = GetMenuItemCount(menu);
        if !(1..=20).contains(&count) { return None; }
        let pid = shell::window_pid(hwnd);
        let mut rows = Vec::new();
        if let Some((_, parent)) = path.last() {
            rows.push((Entry::named(parent.replace('&', "")).gesture("‹"), Do::Parent));
        }
        for i in 0..count {
            let state = GetMenuState(menu, i as u32, MF_BYPOSITION);
            if state == u32::MAX { return None; }
            if state & MF_POPUP.0 != 0 {
                let label = text(menu, i as u32)?;
                let enabled = path.len() < 8 && state & (MF_DISABLED.0 | MF_GRAYED.0) == 0;
                rows.push((Entry::named(label.replace('&', "")).gesture("›").enabled(enabled),
                    if enabled { Do::Child(i, label) } else { Do::None }));
                continue;
            }
            if state & MF_OWNERDRAW.0 != 0 { return None; }
            if state & MF_SEPARATOR.0 != 0 {
                rows.push((Entry::Sep, Do::None));
                continue;
            }
            let id = GetMenuItemID(menu, i);
            if !(1..=65535).contains(&id) { return None; }
            let raw = text(menu, i as u32)?;
            let (label, keys) = raw.split_once('\t').unwrap_or((&raw, ""));
            let enabled = state & (MF_DISABLED.0 | MF_GRAYED.0) == 0;
            let entry = Entry::named(label.replace("&&", "\0").replace('&', "").replace('\0', "&"))
                .gesture(keys).checked(state & MF_CHECKED.0 != 0).enabled(enabled);
            rows.push((entry, if enabled { Do::Native(hwnd, pid, name, rows.len(), id, raw, path.to_vec()) } else { Do::None }));
        }
        Some(rows)
    }
}

enum Do {
    Notifications,
    Clipboard,
    SysMon,
    ReclaimMem,
    Native(HWND, u32, &'static str, usize, u32, String, Vec<(i32, String)>),
    Raise(HWND, u32),
    Child(i32, String),
    Parent,
    None,
    Keys(&'static [u8]),
    KeysNow(&'static [u8]),
    Launch(&'static str),
    HideApp,
    HideOthers,
    QuitApp,
    CloseWindow,
    Minimize,
    Zoom,
    Sleep,
    Restart,
    ShutDown,
    Lock,
    AutoHide,
    Opt(BarOpt),
    Login,
    Settings,

    Quit,
}

fn split(v: Vec<(Entry, Do)>) -> (Vec<Entry>, Vec<Do>) {
    v.into_iter().unzip()
}

// ------------------------------------------------------------------ glyphs (pixels)

fn white(a: u8) -> Paint<'static> {
    let mut p = Paint::default();
    p.set_color_rgba8(255, 255, 255, a);
    p.anti_alias = true;
    p
}

/// A maximized window is under the bar: an app window on the primary monitor, of its width, reaching the bar's
/// bottom edge (Windows keeps a maximized window under the AppBar space). Any such window, not only the one in
/// front: a small dialog, a floating window or the Start menu over a maximized app leaves the bar over that app,
/// and asking only about the foreground window turned the bar clear for as long as one was open (#37).
unsafe fn covers_bar(bar_px: i32) -> bool {
    // the bar lives on the primary monitor only
    let primary = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
    let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
    if !GetMonitorInfoW(primary, &mut mi).as_bool() {
        return false;
    }
    let mut st = (mi.rcMonitor, bar_px, primary, std::process::id(), false);
    unsafe extern "system" fn each(h: HWND, l: LPARAM) -> windows::Win32::Foundation::BOOL {
        let st = &mut *(l.0 as *mut (RECT, i32, windows::Win32::Graphics::Gdi::HMONITOR, u32, bool));
        if covers(h, st.0, st.1, st.2, st.3) {
            st.4 = true;
            return false.into(); // found one: stop
        }
        true.into()
    }
    let _ = EnumWindows(Some(each), LPARAM(&mut st as *mut _ as isize));
    st.4
}

/// This window is an app's maximized window on the bar's monitor. GetWindowRect includes the invisible resize
/// border, hence the slack.
unsafe fn covers(h: HWND, m: RECT, bar_px: i32, primary: windows::Win32::Graphics::Gdi::HMONITOR, me: u32) -> bool {
    use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
    if !IsWindowVisible(h).as_bool() || IsIconic(h).as_bool() || shell::window_pid(h) == me {
        return false;
    }
    // tool windows, and click-through overlays the size of the screen (a GPU vendor's overlay) are no app
    let ex = GetWindowLongPtrW(h, GWL_EXSTYLE);
    if ex & (WS_EX_TOOLWINDOW.0 | WS_EX_TRANSPARENT.0) as isize != 0 {
        return false;
    }
    let mut r = RECT::default();
    if GetWindowRect(h, &mut r).is_err() {
        return false;
    }
    const SLACK: i32 = 16; // the invisible border of a maximized window
    if !(r.left <= m.left + SLACK && r.right >= m.right - SLACK && r.top <= m.top + bar_px + 2 && r.bottom > m.top + bar_px) {
        return false;
    }
    if MonitorFromWindow(h, MONITOR_DEFAULTTONULL) != primary {
        return false;
    }
    let mut cls = [0u16; 64];
    let n = GetClassNameW(h, &mut cls) as usize;
    let cls = String::from_utf16_lossy(&cls[..n]);
    if ["Progman", "WorkerW", "Shell_TrayWnd", "Windows.UI.Core.CoreWindow"].contains(&cls.as_str()) {
        return false;
    }
    // on another virtual desktop, or a suspended store app: there but not shown
    let mut cloaked = 0u32;
    let _ = DwmGetWindowAttribute(h, DWMWA_CLOAKED, &mut cloaked as *mut u32 as *mut _, 4);
    cloaked == 0
}

fn draw_logo(pm: &mut Pixmap, x: f32, mid: f32, dpi: f32) {
    let mut p = PathBuilder::new();
    p.move_to(7.4,4.8);
    p.cubic_to(9.5,4.3,11.6,2.6,14.3,5.6);
    p.cubic_to(11.4,7.3,11.7,11.1,14.8,12.3);
    p.cubic_to(14.2,14.1,12.5,17.5,10.7,17.4);
    p.cubic_to(9.4,17.4,8.9,16.6,7.4,16.6);
    p.cubic_to(6.1,16.6,5.1,17.6,4.1,17.4);
    p.cubic_to(1.8,17.1,-0.1,12.4,0.1,9.0);
    p.cubic_to(0.2,5.6,2.5,3.7,4.6,4.0);
    p.cubic_to(5.7,4.1,6.6,4.7,7.4,4.8);
    p.close();
    p.move_to(7.3,4.0);
    p.cubic_to(7.0,2.2,8.9,0.1,11.0,0.0);
    p.cubic_to(11.1,2.1,9.4,4.1,7.3,4.0);
    p.close();
    if let Some(path)=p.finish() {
        pm.fill_path(&path,&white(255),FillRule::Winding,
            Transform::from_scale(dpi,dpi).post_translate(x.round(),(mid-9.1*dpi).round()),None);
    }
}

/// Wi-Fi as a dot and two arcs (macOS style); missing bars dimmed.
pub fn draw_wifi(pm: &mut Pixmap, x: f32, y: f32, w: f32, h: f32, bars: u8, off: bool) {
    let (cx, cy) = (x + w / 2.0, y + h * 0.95);
    let width = (h * 0.14).max(1.2);
    let stroke = Stroke { width, line_cap: LineCap::Round, ..Default::default() };
    let s45 = std::f32::consts::FRAC_1_SQRT_2;
    for i in 1..=2u8 {
        let r = h * (0.08 + 0.40 * i as f32);
        // a quarter circle from -45° to +45° around straight up, as one cubic
        let (x0, y0, x1) = (cx - r * s45, cy - r * s45, cx + r * s45);
        let k = 0.5523 * r;
        let mut pb = PathBuilder::new();
        pb.move_to(x0, y0);
        pb.cubic_to(x0 + k * s45, y0 - k * s45, x1 - k * s45, y0 - k * s45, x1, y0);
        let lit = !off && bars > i;
        if let Some(p) = pb.finish() {
            pm.stroke_path(&p, &white(if lit { 255 } else { 0x4D }), &stroke, Transform::identity(), None);
        }
    }
    let dot = (h * 0.12).max(1.2);
    if let Some(c) = PathBuilder::from_circle(cx, cy - dot, dot) {
        pm.fill_path(&c, &white(if !off && bars >= 1 { 255 } else { 0x4D }), FillRule::Winding, Transform::identity(), None);
    }
}

/// Room (DIPs) for the "!" after a network icon that has no internet.
const NET_BANG: f64 = 5.0;

/// A small "!" centred on x, top at y, h tall: connected, but no internet.
pub fn draw_bang(pm: &mut Pixmap, x: f32, y: f32, h: f32) {
    let width = (h * 0.16).max(1.4);
    let stroke = Stroke { width, line_cap: LineCap::Round, ..Default::default() };
    let mut pb = PathBuilder::new();
    pb.move_to(x, y + h * 0.12);
    pb.line_to(x, y + h * 0.58);
    if let Some(p) = pb.finish() {
        pm.stroke_path(&p, &white(255), &stroke, Transform::identity(), None);
    }
    if let Some(c) = PathBuilder::from_circle(x, y + h * 0.86, width * 0.62) {
        pm.fill_path(&c, &white(255), FillRule::Winding, Transform::identity(), None);
    }
}

/// Wi-Fi with nothing connected: the dimmed fan crossed out.
pub fn draw_wifi_slashed(pm: &mut Pixmap, x: f32, y: f32, w: f32, h: f32) {
    draw_wifi(pm, x, y, w, h, 0, true);
    let width = (h * 0.14).max(1.2);
    let stroke = Stroke { width, line_cap: LineCap::Round, ..Default::default() };
    let (cx, s) = (x + w / 2.0, h * 0.5);
    let mut pb = PathBuilder::new();
    pb.move_to(cx - s, y + h * 0.02);
    pb.line_to(cx + s, y + h * 1.0);
    if let Some(p) = pb.finish() {
        pm.stroke_path(&p, &white(255), &stroke, Transform::identity(), None);
    }
}

fn draw_wired(pm:&mut Pixmap,x:f32,mid:f32,dpi:f32) {
    let mut p=PathBuilder::new();
    for (base,dir) in [(1.,1.),(16.,-1.)] {
        let x=x+base*dpi;
        p.move_to(x+dir*4.*dpi,mid-4.5*dpi);
        p.line_to(x,mid);
        p.line_to(x+dir*4.*dpi,mid+4.5*dpi);
    }
    if let Some(path)=p.finish(){
        pm.stroke_path(&path,&white(255),&Stroke{width:1.9*dpi,line_cap:LineCap::Round,line_join:tiny_skia::LineJoin::Round,..Default::default()},Transform::identity(),None);
    }
    if let Some(dot)=PathBuilder::from_circle(x+8.5*dpi,mid,1.6*dpi){
        pm.fill_path(&dot,&white(255),FillRule::Winding,Transform::identity(),None);
    }
}

/// macOS battery: outline, fill by charge, terminal nub, bolt while plugged in.
pub fn draw_battery(pm: &mut Pixmap, x: f32, y: f32, w: f32, h: f32, pct: u8, plugged: bool, charging: bool) {
    let nub_w = (w * 0.07).max(1.5);
    let body_w = w - nub_w - w * 0.03;
    let stroke = (h * 0.10).max(1.0);
    let r = h * 0.3;
    if let Some(p) = gfx::rrect(x + stroke / 2.0, y + stroke / 2.0, body_w - stroke, h - stroke, r) {
        pm.stroke_path(&p, &white(0x8C), &Stroke { width: stroke, ..Default::default() }, Transform::identity(), None);
    }
    let nub_h = h * 0.36;
    if let Some(p) = gfx::rrect(x + w - nub_w, y + (h - nub_h) / 2.0, nub_w, nub_h, nub_w / 2.0) {
        pm.fill_path(&p, &white(0x8C), FillRule::Winding, Transform::identity(), None);
    }
    let inset = stroke + (h * 0.075).max(0.85);
    let (iw, ih) = (body_w - 2.0 * inset, h - 2.0 * inset);
    let fill_w = (iw * pct as f32 / 100.0).max(if pct > 0 { ih * 0.5 } else { 0.0 });
    let (cr, cg, cb) = if charging {
        (0x34, 0xC7, 0x59)
    } else if pct <= 10 && !plugged {
        (0xFF, 0x45, 0x3A)
    } else if pct <= 20 && !plugged {
        (0xFF, 0x9F, 0x0A)
    } else {
        (255, 255, 255)
    };
    let ir = (r - inset + stroke / 2.0).max(0.5);
    if fill_w > 0.0 {
        if let Some(p) = gfx::rrect(x + inset, y + inset, fill_w, ih, ir) {
            let mut paint = Paint::default();
            paint.set_color_rgba8(cb, cg, cr, 255);
            paint.anti_alias = true;
            pm.fill_path(&p, &paint, FillRule::Winding, Transform::identity(), None);
        }
    }
    if plugged {
        let (bh, bw) = (h * 0.86, h * 0.86 * 0.56);
        let (cx, cy) = (x + stroke / 2.0 + (body_w - stroke) / 2.0, y + h / 2.0);
        let mut pb = PathBuilder::new();
        pb.move_to(cx + bw * 0.12, cy - bh / 2.0);
        pb.line_to(cx - bw * 0.50, cy + bh * 0.08);
        pb.line_to(cx - bw * 0.02, cy + bh * 0.08);
        pb.line_to(cx - bw * 0.12, cy + bh / 2.0);
        pb.line_to(cx + bw * 0.50, cy - bh * 0.08);
        pb.line_to(cx + bw * 0.02, cy - bh * 0.08);
        pb.close();
        if let Some(p) = pb.finish() {
            let mut rim = Paint::default();
            rim.set_color_rgba8(0, 0, 0, 0xCC);
            rim.anti_alias = true;
            let s = Stroke { width: (h * 0.14).max(1.2), line_join: tiny_skia::LineJoin::Round, ..Default::default() };
            pm.stroke_path(&p, &rim, &s, Transform::identity(), None);
            pm.fill_path(&p, &white(255), FillRule::Winding, Transform::identity(), None);
        }
    }
}
