//! System controls behind Control Center (port of SystemControls.cs): master volume, panel brightness,
//! Bluetooth radio, dark mode and Windows' power mode. The slow ones (WMI, radios) are called from workers.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};

use windows::core::{w, BSTR, GUID, PCSTR, PCWSTR, VARIANT};
use windows::Devices::Radios::{Radio, RadioKind, RadioState};
use windows::Win32::Foundation::{LPARAM, WPARAM};
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::{eMultimedia, eRender, IMMDeviceEnumerator, MMDeviceEnumerator};
use windows::Win32::System::Com::{CoCreateInstance, CoSetProxyBlanket, CLSCTX_ALL, CLSCTX_INPROC_SERVER, EOAC_NONE, RPC_C_AUTHN_LEVEL_CALL, RPC_C_IMP_LEVEL_IMPERSONATE};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::System::Registry::*;
use windows::Win32::System::Wmi::*;
use windows::Win32::UI::WindowsAndMessaging::{SendMessageTimeoutW, HWND_BROADCAST, SMTO_ABORTIFHUNG, WM_SETTINGCHANGE};

// ---- volume (Core Audio)

fn endpoint() -> Option<IAudioEndpointVolume> {
    unsafe {
        let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
        let dev = en.GetDefaultAudioEndpoint(eRender, eMultimedia).ok()?;
        dev.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None).ok()
    }
}

/// 0..1 (0 when muted), or None without an output device.
pub fn volume() -> Option<f32> {
    let ep = endpoint()?;
    unsafe {
        let v = ep.GetMasterVolumeLevelScalar().ok()?;
        let muted = ep.GetMute().map(|b| b.as_bool()).unwrap_or(false);
        Some(if muted { 0.0 } else { v })
    }
}

pub fn set_volume(v: f32) {
    if let Some(ep) = endpoint() {
        unsafe {
            let _ = ep.SetMasterVolumeLevelScalar(v.clamp(0.0, 1.0), std::ptr::null());
            let _ = ep.SetMute(v <= 0.001, std::ptr::null());
        }
    }
}

// ---- brightness (WMI root\wmi; the built-in panel only)

static WMI_BRIGHTNESS_ABSENT: AtomicBool = AtomicBool::new(false);

thread_local! {
    static WMI_SVC: RefCell<Option<IWbemServices>> = const { RefCell::new(None) };
}

/// Re-enable WMI panel brightness probing after display topology changes (e.g. dock/undock).
pub fn reset_brightness_probe() {
    WMI_BRIGHTNESS_ABSENT.store(false, Ordering::Relaxed);
}

fn connect_wmi() -> Option<IWbemServices> {
    unsafe {
        let loc: IWbemLocator = CoCreateInstance(&WbemLocator, None, CLSCTX_INPROC_SERVER).ok()?;
        let svc = loc.ConnectServer(&BSTR::from("root\\wmi"), &BSTR::new(), &BSTR::new(), &BSTR::new(), 0, &BSTR::new(), None).ok()?;
        let _ = CoSetProxyBlanket(&svc, 10, 0, PCWSTR::null(), RPC_C_AUTHN_LEVEL_CALL, RPC_C_IMP_LEVEL_IMPERSONATE, None, EOAC_NONE);
        Some(svc)
    }
}

fn wmi() -> Option<IWbemServices> {
    if let Some(cached) = WMI_SVC.with(|c| c.borrow().clone()) {
        return Some(cached);
    }
    let svc = connect_wmi()?;
    WMI_SVC.with(|c| *c.borrow_mut() = Some(svc.clone()));
    Some(svc)
}

fn clear_wmi_cache() {
    WMI_SVC.with(|c| *c.borrow_mut() = None);
}

enum WmiQuery {
    Found(IWbemClassObject),
    Unsupported,
    TransientError,
}

fn query_first(svc: &IWbemServices, query: &str) -> WmiQuery {
    const WBEM_E_NOT_SUPPORTED: i32 = 0x8004100Cu32 as i32;
    const WBEM_E_INVALID_CLASS: i32 = 0x80041010u32 as i32;
    unsafe {
        let en = match svc.ExecQuery(
            &BSTR::from("WQL"),
            &BSTR::from(query),
            WBEM_FLAG_FORWARD_ONLY | WBEM_FLAG_RETURN_IMMEDIATELY,
            None,
        ) {
            Ok(e) => e,
            Err(err) => {
                let code = err.code().0;
                return if code == WBEM_E_NOT_SUPPORTED || code == WBEM_E_INVALID_CLASS {
                    WmiQuery::Unsupported
                } else {
                    WmiQuery::TransientError
                };
            }
        };
        let mut objs = [None];
        let mut n = 0u32;
        let hr = en.Next(WBEM_INFINITE, &mut objs, &mut n);
        if hr.is_ok() {
            if n > 0 {
                objs[0].take().map_or(WmiQuery::Unsupported, WmiQuery::Found)
            } else {
                WmiQuery::Unsupported
            }
        } else {
            let code = hr.0;
            if code == WBEM_E_NOT_SUPPORTED || code == WBEM_E_INVALID_CLASS {
                WmiQuery::Unsupported
            } else {
                WmiQuery::TransientError
            }
        }
    }
}

fn first(svc: &IWbemServices, query: &str) -> Option<IWbemClassObject> {
    match query_first(svc, query) {
        WmiQuery::Found(o) => Some(o),
        WmiQuery::Unsupported => None,
        WmiQuery::TransientError => {
            clear_wmi_cache();
            let fresh = wmi()?;
            match query_first(&fresh, query) {
                WmiQuery::Found(o) => Some(o),
                _ => None,
            }
        }
    }
}

/// 0-100, or None (no WMI brightness: desktop monitor).
/// Caches `IWbemServices` per worker thread and short-circuits once a desktop confirms no
/// `WmiMonitorBrightness` instance exists.
pub fn brightness() -> Option<u8> {
    if WMI_BRIGHTNESS_ABSENT.load(Ordering::Relaxed) {
        return None;
    }
    let svc = wmi()?;
    let o = match query_first(&svc, "SELECT CurrentBrightness FROM WmiMonitorBrightness") {
        WmiQuery::Found(o) => o,
        WmiQuery::Unsupported => {
            WMI_BRIGHTNESS_ABSENT.store(true, Ordering::Relaxed);
            return None;
        }
        WmiQuery::TransientError => {
            clear_wmi_cache();
            let fresh = wmi()?;
            match query_first(&fresh, "SELECT CurrentBrightness FROM WmiMonitorBrightness") {
                WmiQuery::Found(o) => o,
                WmiQuery::Unsupported => {
                    WMI_BRIGHTNESS_ABSENT.store(true, Ordering::Relaxed);
                    return None;
                }
                WmiQuery::TransientError => return None,
            }
        }
    };
    unsafe {
        let mut v = VARIANT::default();
        o.Get(w!("CurrentBrightness"), 0, &mut v, None, None).ok()?;
        i32::try_from(&v).ok().or_else(|| u32::try_from(&v).ok().map(|x| x as i32)).map(|x| x.clamp(0, 100) as u8)
    }
}

/// Sets the built-in panel through the video port's \\.\LCD device. WMI's WmiSetBrightness answers
/// WBEM_E_ACCESS_DENIED from a plain (non-.NET) COM client even with an impersonate blanket, so it is
/// only the fallback.
fn set_brightness_ioctl(pct: u8) -> bool {
    use windows::Win32::Foundation::{CloseHandle, GENERIC_READ, GENERIC_WRITE};
    use windows::Win32::Storage::FileSystem::{CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING};
    use windows::Win32::System::IO::DeviceIoControl;
    const IOCTL_VIDEO_SET_DISPLAY_BRIGHTNESS: u32 = 0x0023_049C;
    // DISPLAY_BRIGHTNESS: ucDisplayPolicy (AC | DC), ucACBrightness, ucDCBrightness
    let p = pct.min(100);
    let buf = [3u8, p, p];
    unsafe {
        let Ok(h) = CreateFileW(
            w!("\\\\.\\LCD"),
            (GENERIC_READ | GENERIC_WRITE).0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_FLAGS_AND_ATTRIBUTES(0),
            None,
        ) else {
            return false;
        };
        let ok = DeviceIoControl(h, IOCTL_VIDEO_SET_DISPLAY_BRIGHTNESS, Some(buf.as_ptr().cast()), buf.len() as u32, None, 0, None, None).is_ok();
        let _ = CloseHandle(h);
        ok
    }
}

pub fn set_brightness(pct: u8) {
    if set_brightness_ioctl(pct) {
        return;
    }
    let run = || -> Option<()> {
        let svc = wmi()?;
        let inst = first(&svc, "SELECT * FROM WmiMonitorBrightnessMethods")?;
        unsafe {
            let mut path = VARIANT::default();
            inst.Get(w!("__PATH"), 0, &mut path, None, None).ok()?;
            let path = BSTR::try_from(&path).ok()?;
            let mut class = None;
            svc.GetObject(&BSTR::from("WmiMonitorBrightnessMethods"), WBEM_GENERIC_FLAG_TYPE(0), None, Some(&mut class), None).ok()?;
            let class = class?;
            let mut sig = None;
            class.GetMethod(w!("WmiSetBrightness"), 0, &mut sig, std::ptr::null_mut()).ok()?;
            let params = sig?.SpawnInstance(0).ok()?;
            // WMI carries CIM uint32 as VT_I4; a VT_UI4 fails Put with WBEM_E_TYPE_MISMATCH
            params.Put(w!("Timeout"), 0, &VARIANT::from(1i32), 0).ok()?;
            params.Put(w!("Brightness"), 0, &VARIANT::from(pct.min(100)), 0).ok()?;
            svc.ExecMethod(&path, &BSTR::from("WmiSetBrightness"), WBEM_GENERIC_FLAG_TYPE(0), None, &params, None, None).ok()?;
        }
        Some(())
    };
    let _ = run();
}

// ---- Bluetooth radio

/// Blocking. None = no Bluetooth radio.
pub fn bluetooth() -> Option<Radio> {
    let _ = Radio::RequestAccessAsync().and_then(|o| o.get());
    Radio::GetRadiosAsync()
        .and_then(|o| o.get())
        .ok()?
        .into_iter()
        .find(|r| r.Kind().is_ok_and(|k| k == RadioKind::Bluetooth))
}

pub fn set_radio(r: &Radio, on: bool) {
    let _ = r.SetStateAsync(if on { RadioState::On } else { RadioState::Off }).and_then(|o| o.get());
}

// ---- dark mode

const THEME_KEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize");

pub fn dark() -> bool {
    theme_is_dark(w!("AppsUseLightTheme"))
}

pub fn system_dark() -> bool {
    theme_is_dark(w!("SystemUsesLightTheme"))
}

fn theme_is_dark(value: PCWSTR) -> bool {
    let mut v = 1u32;
    let mut n = 4u32;
    unsafe {
        let r = RegGetValueW(HKEY_CURRENT_USER, THEME_KEY, value, RRF_RT_REG_DWORD, None, Some(&mut v as *mut u32 as *mut _), Some(&mut n));
        r.is_ok() && v == 0
    }
}

pub fn set_dark(dark: bool) {
    let v: u32 = if dark { 0 } else { 1 };
    let bytes = v.to_le_bytes();
    unsafe {
        let mut k = HKEY::default();
        if RegCreateKeyExW(HKEY_CURRENT_USER, THEME_KEY, 0, PCWSTR::null(), REG_OPTION_NON_VOLATILE, KEY_SET_VALUE, None, &mut k, None).is_ok() {
            let _ = RegSetValueExW(k, w!("AppsUseLightTheme"), 0, REG_DWORD, Some(&bytes));
            let _ = RegSetValueExW(k, w!("SystemUsesLightTheme"), 0, REG_DWORD, Some(&bytes));
            let _ = RegCloseKey(k);
        }
        // tell running apps (Explorer, Settings, WinUI apps) to re-read it
        let s = crate::shell::wide("ImmersiveColorSet");
        let _ = SendMessageTimeoutW(HWND_BROADCAST, WM_SETTINGCHANGE, WPARAM(0), LPARAM(s.as_ptr() as isize), SMTO_ABORTIFHUNG, 200, None);
    }
}

// ---- power mode (Settings › Power: efficiency / balanced / performance overlay)

pub const POWER_MODES: [(&str, GUID); 3] = [
    ("Efficiency", GUID::from_u128(0x961cc777_2547_4f9d_8174_7d86181b8a7a)),
    ("Balanced", GUID::zeroed()),
    ("Performance", GUID::from_u128(0xded574b5_45a0_4f42_8737_46345c09c238)),
];

type GetOverlay = unsafe extern "system" fn(*mut GUID) -> u32;
type SetOverlay = unsafe extern "system" fn(*const GUID) -> u32;

struct PowrprofApi {
    get_actual: Option<GetOverlay>,
    get_effective: Option<GetOverlay>,
    set_active: Option<SetOverlay>,
}

impl PowrprofApi {
    fn get() -> Option<&'static Self> {
        static API: std::sync::OnceLock<Option<PowrprofApi>> = std::sync::OnceLock::new();
        API.get_or_init(|| unsafe {
            let lib = LoadLibraryW(w!("powrprof.dll")).ok()?;
            let get_actual = GetProcAddress(lib, PCSTR(b"PowerGetActualOverlayScheme\0".as_ptr()))
                .map(|p| std::mem::transmute::<unsafe extern "system" fn() -> isize, GetOverlay>(p));
            let get_effective = GetProcAddress(lib, PCSTR(b"PowerGetEffectiveOverlayScheme\0".as_ptr()))
                .map(|p| std::mem::transmute::<unsafe extern "system" fn() -> isize, GetOverlay>(p));
            let set_active = GetProcAddress(lib, PCSTR(b"PowerSetActiveOverlayScheme\0".as_ptr()))
                .map(|p| std::mem::transmute::<unsafe extern "system" fn() -> isize, SetOverlay>(p));
            Some(Self { get_actual, get_effective, set_active })
        })
        .as_ref()
    }
}

fn query_overlay(f: Option<GetOverlay>) -> Option<usize> {
    let f = f?;
    let mut g = GUID::zeroed();
    if unsafe { f(&mut g) } != 0 {
        return None;
    }
    POWER_MODES.iter().position(|m| m.1 == g)
}

/// The mode the user picked (Settings › Power mode). Not the effective one: Energy Saver forces the effective
/// overlay to Efficiency, which made the tile show Efficiency and a click look like it did nothing.
pub fn power_mode() -> usize {
    PowrprofApi::get()
        .and_then(|api| query_overlay(api.get_actual))
        .unwrap_or(1)
}

/// Energy Saver (or battery saver) is holding the system at Efficiency over the user's pick.
pub fn power_saver() -> bool {
    PowrprofApi::get().and_then(|api| query_overlay(api.get_effective)) == Some(0) && power_mode() != 0
}

/// Energy Saver as Windows reports it (WinRT PowerManager, read only): None where the machine has no battery, else
/// whether it is on. A laptop on its charger reports Disabled (seen on a plugged-in Predator), the same as a
/// desktop, so the battery decides whether the tile shows and Disabled just means off. Setting it has no supported API: powrprof only sets the
/// power mode, and the saver engages itself from the battery level. So the tile opens Settings instead.
pub fn energy_saver_on() -> Option<bool> {
    use windows::System::Power::{EnergySaverStatus, PowerManager};
    use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
    let mut ps = SYSTEM_POWER_STATUS::default();
    // 128: no system battery
    if unsafe { GetSystemPowerStatus(&mut ps) }.is_err() || ps.BatteryFlag == 128 {
        return None;
    }
    Some(PowerManager::EnergySaverStatus().is_ok_and(|s| s == EnergySaverStatus::On))
}

pub fn set_power_mode(i: usize) {
    let Some(f) = PowrprofApi::get().and_then(|api| api.set_active) else { return };
    let g = POWER_MODES[i.min(2)].1;
    unsafe {
        f(&g);
    }
}


// ---- audio outputs (Control Center's Sound page)

pub struct AudioOut {
    pub id: String,
    pub name: String,
    pub default: bool,
}

/// PKEY_Device_FriendlyName ("Speakers (Realtek(R) Audio)")
const PKEY_FRIENDLY: windows::Win32::UI::Shell::PropertiesSystem::PROPERTYKEY = windows::Win32::UI::Shell::PropertiesSystem::PROPERTYKEY {
    fmtid: GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0),
    pid: 14,
};

fn take_pwstr(p: windows::core::PWSTR) -> String {
    unsafe {
        let s = p.to_string().unwrap_or_default();
        windows::Win32::System::Com::CoTaskMemFree(Some(p.0 as _));
        s
    }
}

/// Active playback devices, the default one marked. Blocking (COM, ~5 ms a device).
pub fn audio_outputs() -> Vec<AudioOut> {
    use windows::Win32::Media::Audio::DEVICE_STATE_ACTIVE;
    let mut out = Vec::new();
    unsafe {
        let Ok(en) = CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL) else { return out };
        let def = en.GetDefaultAudioEndpoint(eRender, eMultimedia).and_then(|d| d.GetId()).map(take_pwstr).unwrap_or_default();
        let Ok(col) = en.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) else { return out };
        for i in 0..col.GetCount().unwrap_or(0) {
            let Ok(d) = col.Item(i) else { continue };
            let Ok(id) = d.GetId().map(take_pwstr) else { continue };
            let name = d
                .OpenPropertyStore(windows::Win32::System::Com::STGM_READ)
                .and_then(|ps| ps.GetValue(&PKEY_FRIENDLY))
                .map(|v| v.to_string())
                .unwrap_or_default();
            let name = if name.is_empty() { crate::i18n::t("Speakers").to_string() } else { name };
            out.push(AudioOut { default: id == def, id, name });
        }
    }
    out
}

/// Undocumented but stable since Windows 7: what the Sound control panel, EarTrumpet and SoundSwitch use
/// to change the default device. Only SetDefaultEndpoint (the 11th method) is called; the ones before it
/// are declared so the vtable lines up.
mod policy {
    // the interface macro takes no attributes, so the COM method names are allowed here
    #![allow(non_snake_case)]
    use windows::core::PCWSTR;
    #[windows::core::interface("f8679f50-850a-41cf-9c72-430f290290c8")]
    pub unsafe trait IPolicyConfig: windows::core::IUnknown {
        fn GetMixFormat(&self, a: PCWSTR, b: *mut *mut core::ffi::c_void) -> windows::core::HRESULT;
        fn GetDeviceFormat(&self, a: PCWSTR, b: i32, c: *mut *mut core::ffi::c_void) -> windows::core::HRESULT;
        fn ResetDeviceFormat(&self, a: PCWSTR) -> windows::core::HRESULT;
        fn SetDeviceFormat(&self, a: PCWSTR, b: *mut core::ffi::c_void, c: *mut core::ffi::c_void) -> windows::core::HRESULT;
        fn GetProcessingPeriod(&self, a: PCWSTR, b: i32, c: *mut i64, d: *mut i64) -> windows::core::HRESULT;
        fn SetProcessingPeriod(&self, a: PCWSTR, b: *mut i64) -> windows::core::HRESULT;
        fn GetShareMode(&self, a: PCWSTR, b: *mut core::ffi::c_void) -> windows::core::HRESULT;
        fn SetShareMode(&self, a: PCWSTR, b: *mut core::ffi::c_void) -> windows::core::HRESULT;
        fn GetPropertyValue(&self, a: PCWSTR, fx: i32, b: *const core::ffi::c_void, c: *mut core::ffi::c_void) -> windows::core::HRESULT;
        fn SetPropertyValue(&self, a: PCWSTR, fx: i32, b: *const core::ffi::c_void, c: *const core::ffi::c_void) -> windows::core::HRESULT;
        fn SetDefaultEndpoint(&self, id: PCWSTR, role: u32) -> windows::core::HRESULT;
        fn SetEndpointVisibility(&self, id: PCWSTR, visible: i32) -> windows::core::HRESULT;
    }

    pub fn set_default(pc: &IPolicyConfig, id: PCWSTR, role: u32) -> bool {
        unsafe { pc.SetDefaultEndpoint(id, role).is_ok() }
    }
}
use policy::IPolicyConfig;

const CLSID_POLICY_CONFIG: GUID = GUID::from_u128(0x870af99c_171d_4f9e_af0d_e63df40c2bc9);

/// Make this device the default for all three roles (console, multimedia, communications), as the
/// Sound control panel's "Set Default" does. Blocking.
pub fn set_audio_output(id: &str) -> bool {
    unsafe {
        let Ok(pc) = CoCreateInstance::<_, IPolicyConfig>(&CLSID_POLICY_CONFIG, None, CLSCTX_ALL) else { return false };
        let w = crate::shell::wide(id);
        (0..3u32).all(|role| policy::set_default(&pc, PCWSTR(w.as_ptr()), role))
    }
}

// ---- external monitors (DDC/CI brightness)

pub struct Monitor {
    pub name: String,
    /// 0-100
    pub level: u8,
}

/// Friendly names ("DELL U2720Q") keyed by GDI device ("\\.\DISPLAY2"), from the display config.
fn monitor_names() -> std::collections::HashMap<String, String> {
    use windows::Win32::Devices::Display::*;
    let mut map = std::collections::HashMap::new();
    unsafe {
        let (mut np, mut nm) = (0u32, 0u32);
        if GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut np, &mut nm).is_err() {
            return map;
        }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); np as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); nm as usize];
        if QueryDisplayConfig(QDC_ONLY_ACTIVE_PATHS, &mut np, paths.as_mut_ptr(), &mut nm, modes.as_mut_ptr(), None).is_err() {
            return map;
        }
        for p in &paths[..np as usize] {
            let mut src = DISPLAYCONFIG_SOURCE_DEVICE_NAME::default();
            src.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
            src.header.size = std::mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32;
            src.header.adapterId = p.sourceInfo.adapterId;
            src.header.id = p.sourceInfo.id;
            let mut tgt = DISPLAYCONFIG_TARGET_DEVICE_NAME::default();
            tgt.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME;
            tgt.header.size = std::mem::size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32;
            tgt.header.adapterId = p.targetInfo.adapterId;
            tgt.header.id = p.targetInfo.id;
            if DisplayConfigGetDeviceInfo(&mut src.header) != 0 || DisplayConfigGetDeviceInfo(&mut tgt.header) != 0 {
                continue;
            }
            let s = String::from_utf16_lossy(&src.viewGdiDeviceName).trim_end_matches('\0').to_string();
            let t = String::from_utf16_lossy(&tgt.monitorFriendlyDeviceName).trim_end_matches('\0').to_string();
            if !t.is_empty() {
                map.insert(s, t);
            }
        }
    }
    map
}

/// Every physical monitor that answers DDC/CI brightness, in a stable order, with f run on each handle.
/// The handles are opened per call and destroyed after: a monitor plugged or unplugged since is picked up.
/// f gets (index, handle, name, (min, current, max)): DDC/CI wants ~50 ms between commands, so the probe's
/// reading is handed on instead of asking the monitor again straight away (that second read failed: 0%).
fn each_ddc(mut f: impl FnMut(usize, windows::Win32::Foundation::HANDLE, &str, (u32, u32, u32))) {
    use windows::Win32::Devices::Display::*;
    use windows::Win32::Foundation::{BOOL, LPARAM, RECT};
    use windows::Win32::Graphics::Gdi::*;
    unsafe extern "system" fn collect(h: HMONITOR, _: HDC, _: *mut RECT, lp: LPARAM) -> BOOL {
        (*(lp.0 as *mut Vec<HMONITOR>)).push(h);
        true.into()
    }
    let mut mons: Vec<HMONITOR> = Vec::new();
    let names = monitor_names();
    unsafe {
        let _ = EnumDisplayMonitors(HDC::default(), None, Some(collect), LPARAM(&mut mons as *mut _ as isize));
        let mut idx = 0;
        for hm in mons {
            let mut mi = MONITORINFOEXW::default();
            mi.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
            let _ = GetMonitorInfoW(hm, &mut mi as *mut _ as *mut MONITORINFO);
            let gdi = String::from_utf16_lossy(&mi.szDevice).trim_end_matches('\0').to_string();
            let mut n = 0u32;
            if GetNumberOfPhysicalMonitorsFromHMONITOR(hm, &mut n).is_err() || n == 0 {
                continue;
            }
            let mut phys = vec![PHYSICAL_MONITOR::default(); n as usize];
            if GetPhysicalMonitorsFromHMONITOR(hm, &mut phys).is_err() {
                continue;
            }
            for p in &phys {
                let (mut lo, mut cur, mut hi) = (0u32, 0u32, 0u32);
                if GetMonitorBrightness(p.hPhysicalMonitor, &mut lo, &mut cur, &mut hi) == 0 {
                    continue; // the built-in panel and monitors with DDC/CI off land here
                }
                let d = p.szPhysicalMonitorDescription; // packed struct: copy before borrowing
                let desc = String::from_utf16_lossy(&d).trim_end_matches('\0').to_string();
                let name = names.get(&gdi).cloned().unwrap_or(desc);
                f(idx, p.hPhysicalMonitor, &name, (lo, cur, hi));
                idx += 1;
            }
            let _ = DestroyPhysicalMonitors(&phys);
        }
    }
}

/// External monitors with DDC/CI brightness. Slow (DDC answers in ~40 ms a monitor): workers only.
pub fn monitors() -> Vec<Monitor> {
    let mut v = Vec::new();
    each_ddc(|_, _, name, (lo, cur, hi)| {
        let level = if hi > lo { ((cur.saturating_sub(lo)) * 100 / (hi - lo)).min(100) as u8 } else { cur.min(100) as u8 };
        v.push(Monitor { name: name.to_string(), level });
    });
    v
}

/// Set monitor `index` (as monitors() lists them), or all of them with usize::MAX, to pct. Blocking.
pub fn set_monitor_brightness((index, pct): (usize, u8)) {
    use windows::Win32::Devices::Display::SetMonitorBrightness;
    each_ddc(|i, h, _, (lo, _, hi)| {
        if index != usize::MAX && i != index {
            return;
        }
        // the probe just talked to this monitor; DDC/CI drops a command sent too soon after another
        std::thread::sleep(std::time::Duration::from_millis(50));
        unsafe {
            let v = if hi > lo { lo + (hi - lo) * pct.min(100) as u32 / 100 } else { pct as u32 };
            SetMonitorBrightness(h, v);
        }
    });
}

// ---- paired Bluetooth devices (Control Center's Bluetooth page)

pub struct BtDevice {
    pub name: String,
    pub connected: bool,
}

/// Paired Classic and LE devices, one row per name (a headset shows up as both), connected ones first.
/// Blocking (~100-300 ms): workers only.
pub fn bt_paired() -> Vec<BtDevice> {
    use windows::Devices::Bluetooth::{BluetoothConnectionStatus, BluetoothDevice, BluetoothLEDevice};
    use windows::Devices::Enumeration::DeviceInformation;
    let mut out: Vec<BtDevice> = Vec::new();
    for le in [false, true] {
        let sel = if le { BluetoothLEDevice::GetDeviceSelectorFromPairingState(true) } else { BluetoothDevice::GetDeviceSelectorFromPairingState(true) };
        let Ok(sel) = sel else { continue };
        let Ok(list) = DeviceInformation::FindAllAsyncAqsFilter(&sel).and_then(|o| o.get()) else { continue };
        for di in list {
            let (Ok(id), Ok(name)) = (di.Id(), di.Name()) else { continue };
            let name = name.to_string();
            if name.is_empty() {
                continue;
            }
            let connected = if le {
                BluetoothLEDevice::FromIdAsync(&id).and_then(|o| o.get()).and_then(|d| d.ConnectionStatus())
            } else {
                BluetoothDevice::FromIdAsync(&id).and_then(|o| o.get()).and_then(|d| d.ConnectionStatus())
            }
            .is_ok_and(|s| s == BluetoothConnectionStatus::Connected);
            match out.iter_mut().find(|d| d.name.eq_ignore_ascii_case(&name)) {
                Some(d) => d.connected |= connected,
                None => out.push(BtDevice { name, connected }),
            }
        }
    }
    out.sort_by(|a, b| b.connected.cmp(&a.connected).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())));
    out
}

// ---- COM MTA guard & Wi-Fi radio control

pub struct Mta(bool);
impl Drop for Mta {
    fn drop(&mut self) {
        if self.0 {
            unsafe { windows::Win32::System::Com::CoUninitialize(); }
        }
    }
}

pub fn mta() -> Mta {
    use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
    Mta(unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() })
}

pub fn spawn(hwnd: isize, f: impl FnOnce() + Send + 'static) {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::PostMessageW;
    std::thread::spawn(move || {
        let _com = mta();
        f();
        unsafe {
            let _ = PostMessageW(HWND(hwnd as *mut _), crate::flyout::WM_FLY_DATA, WPARAM(0), LPARAM(0));
        }
    });
}

fn wifi_radio() -> Option<Radio> {
    let list = Radio::GetRadiosAsync().and_then(|o| o.get()).ok()?;
    list.into_iter().find(|r| r.Kind().ok() == Some(RadioKind::WiFi))
}

pub fn wifi_on() -> Option<bool> {
    match wifi_radio()?.State().ok()? {
        RadioState::On => Some(true),
        RadioState::Off => Some(false),
        _ => None,
    }
}

pub fn set_wifi(on: bool) -> bool {
    use windows::Devices::Radios::RadioAccessStatus;
    let Some(r) = wifi_radio() else { return false };
    if Radio::RequestAccessAsync().and_then(|o| o.get()).ok() != Some(RadioAccessStatus::Allowed) {
        return false;
    }
    r.SetStateAsync(if on { RadioState::On } else { RadioState::Off })
        .and_then(|o| o.get())
        .ok()
        == Some(RadioAccessStatus::Allowed)
}

// ---- Native Wifi (wlanapi.dll, dynamically loaded)

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WifiNetwork {
    pub ssid: String,
    pub profile_name: Option<String>,
    pub signal: u8,
    pub bars: u8,
    pub secured: bool,
    pub connected: bool,
    pub saved: bool,
    pub in_range: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WifiConnectResult {
    Connected,
    NeedsCredentials,
    Failed,
}

pub fn wifi_bars(signal: u8) -> u8 {
    match signal {
        75..=u8::MAX => 3,
        45..=74 => 2,
        15..=44 => 1,
        _ => 0,
    }
}

mod wlan {
    use super::*;
    use core::ffi::c_void;
    use std::ptr::NonNull;
    use std::sync::OnceLock;
    use windows::Win32::Foundation::HANDLE;

    pub const WLAN_AVAILABLE_NETWORK_CONNECTED: u32 = 0x0000_0001;
    pub const WLAN_AVAILABLE_NETWORK_HAS_PROFILE: u32 = 0x0000_0002;
    pub const WLAN_AVAILABLE_NETWORK_INCLUDE_ALL_ADHOC_PROFILES: u32 = 0x0000_0001;
    pub const WLAN_AVAILABLE_NETWORK_INCLUDE_ALL_MANUAL_HIDDEN_PROFILES: u32 = 0x0000_0002;

    pub const WLAN_INTERFACE_STATE_NOT_READY: i32 = 0;
    pub const WLAN_INTERFACE_STATE_CONNECTED: i32 = 1;

    pub const WLAN_CONNECTION_MODE_PROFILE: u32 = 0;
    pub const WLAN_CONNECTION_MODE_DISCOVERY_UNSECURE: u32 = 3;
    pub const DOT11_BSS_TYPE_INFRASTRUCTURE: u32 = 1;
    pub const DOT11_BSS_TYPE_ANY: u32 = 3;

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct Dot11Ssid {
        pub u_ssid_length: u32,
        pub uc_ssid: [u8; 32],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct WlanInterfaceInfo {
        pub interface_guid: GUID,
        pub str_interface_description: [u16; 256],
        pub is_state: i32,
    }

    #[repr(C)]
    pub struct WlanInterfaceInfoList {
        pub dw_number_of_items: u32,
        pub dw_index: u32,
        pub interface_info: [WlanInterfaceInfo; 1],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct WlanProfileInfo {
        pub str_profile_name: [u16; 256],
        pub dw_flags: u32,
    }

    #[repr(C)]
    pub struct WlanProfileInfoList {
        pub dw_number_of_items: u32,
        pub dw_index: u32,
        pub profile_info: [WlanProfileInfo; 1],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct WlanAvailableNetwork {
        pub str_profile_name: [u16; 256],
        pub dot11_ssid: Dot11Ssid,
        pub dot11_bss_type: i32,
        pub u_number_of_bssids: u32,
        pub b_network_connectable: i32,
        pub wlan_not_connectable_reason: u32,
        pub u_number_of_phy_types: u32,
        pub dot11_phy_types: [i32; 8],
        pub b_more_phy_types: i32,
        pub wlan_signal_quality: u32,
        pub b_security_enabled: i32,
        pub dot11_default_auth_algorithm: i32,
        pub dot11_default_cipher_algorithm: i32,
        pub dw_flags: u32,
        pub dw_reserved: u32,
    }

    #[repr(C)]
    pub struct WlanAvailableNetworkList {
        pub dw_number_of_items: u32,
        pub dw_index: u32,
        pub network: [WlanAvailableNetwork; 1],
    }

    #[repr(C)]
    pub struct WlanConnectionParameters {
        pub wlan_connection_mode: u32,
        pub str_profile: *const u16,
        pub p_dot11_ssid: *const Dot11Ssid,
        pub p_desired_bssid_list: *const c_void,
        pub dot11_bss_type: u32,
        pub dw_flags: u32,
    }

    type FnWlanOpenHandle = unsafe extern "system" fn(u32, *mut c_void, *mut u32, *mut HANDLE) -> u32;
    type FnWlanCloseHandle = unsafe extern "system" fn(HANDLE, *mut c_void) -> u32;
    type FnWlanEnumInterfaces = unsafe extern "system" fn(HANDLE, *mut c_void, *mut *mut WlanInterfaceInfoList) -> u32;
    type FnWlanScan = unsafe extern "system" fn(HANDLE, *const GUID, *const Dot11Ssid, *const c_void, *mut c_void) -> u32;
    type FnWlanGetAvailableNetworkList = unsafe extern "system" fn(HANDLE, *const GUID, u32, *mut c_void, *mut *mut WlanAvailableNetworkList) -> u32;
    type FnWlanGetProfileList = unsafe extern "system" fn(HANDLE, *const GUID, *mut c_void, *mut *mut WlanProfileInfoList) -> u32;
    type FnWlanConnect = unsafe extern "system" fn(HANDLE, *const GUID, *const WlanConnectionParameters, *mut c_void) -> u32;
    type FnWlanDisconnect = unsafe extern "system" fn(HANDLE, *const GUID, *mut c_void) -> u32;
    type FnWlanFreeMemory = unsafe extern "system" fn(*mut c_void);

    pub struct WlanApi {
        pub open_handle: FnWlanOpenHandle,
        pub close_handle: FnWlanCloseHandle,
        pub enum_interfaces: FnWlanEnumInterfaces,
        pub scan: FnWlanScan,
        pub get_available_network_list: FnWlanGetAvailableNetworkList,
        pub get_profile_list: FnWlanGetProfileList,
        pub connect: FnWlanConnect,
        pub disconnect: FnWlanDisconnect,
        pub free_memory: FnWlanFreeMemory,
    }

    static API: OnceLock<Option<WlanApi>> = OnceLock::new();

    pub fn api() -> Option<&'static WlanApi> {
        API.get_or_init(|| unsafe {
            let lib = LoadLibraryW(w!("wlanapi.dll")).ok()?;
            macro_rules! sym {
                ($name:literal, $t:ty) => {
                    std::mem::transmute::<unsafe extern "system" fn() -> isize, $t>(
                        GetProcAddress(lib, PCSTR(concat!($name, "\0").as_ptr()))?,
                    )
                };
            }
            Some(WlanApi {
                open_handle: sym!("WlanOpenHandle", FnWlanOpenHandle),
                close_handle: sym!("WlanCloseHandle", FnWlanCloseHandle),
                enum_interfaces: sym!("WlanEnumInterfaces", FnWlanEnumInterfaces),
                scan: sym!("WlanScan", FnWlanScan),
                get_available_network_list: sym!("WlanGetAvailableNetworkList", FnWlanGetAvailableNetworkList),
                get_profile_list: sym!("WlanGetProfileList", FnWlanGetProfileList),
                connect: sym!("WlanConnect", FnWlanConnect),
                disconnect: sym!("WlanDisconnect", FnWlanDisconnect),
                free_memory: sym!("WlanFreeMemory", FnWlanFreeMemory),
            })
        })
        .as_ref()
    }

    pub struct WlanHandle {
        pub raw: HANDLE,
        close: FnWlanCloseHandle,
    }

    impl WlanHandle {
        pub fn open(a: &WlanApi) -> Option<Self> {
            let mut neg = 0u32;
            let mut raw = HANDLE::default();
            let err = unsafe { (a.open_handle)(2, std::ptr::null_mut(), &mut neg, &mut raw) };
            if err != 0 || raw.is_invalid() || raw.0.is_null() {
                return None;
            }
            Some(Self { raw, close: a.close_handle })
        }
    }

    impl Drop for WlanHandle {
        fn drop(&mut self) {
            if !self.raw.is_invalid() && !self.raw.0.is_null() {
                unsafe {
                    (self.close)(self.raw, std::ptr::null_mut());
                }
            }
        }
    }

    pub struct WlanMem<T> {
        ptr: NonNull<T>,
        free: FnWlanFreeMemory,
    }

    impl<T> WlanMem<T> {
        /// # Safety
        /// `ptr` must have been allocated by `wlanapi.dll` (freed with `WlanFreeMemory`).
        pub unsafe fn from_raw(ptr: *mut T, free: FnWlanFreeMemory) -> Option<Self> {
            NonNull::new(ptr).map(|ptr| Self { ptr, free })
        }

        pub fn as_ref(&self) -> &T {
            unsafe { self.ptr.as_ref() }
        }
    }

    impl<T> Drop for WlanMem<T> {
        fn drop(&mut self) {
            unsafe {
                (self.free)(self.ptr.as_ptr().cast());
            }
        }
    }

    pub fn utf16_z(buf: &[u16]) -> String {
        let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..end])
    }

    pub fn decode_ssid(ssid: &Dot11Ssid) -> String {
        let len = (ssid.u_ssid_length as usize).min(32);
        let raw = &ssid.uc_ssid[..len];
        if raw.iter().all(|&b| b == 0) {
            return String::new();
        }
        String::from_utf8_lossy(raw).trim_end_matches('\0').to_string()
    }

    pub fn select_primary_interface(a: &WlanApi, h: &WlanHandle) -> Option<GUID> {
        let mut raw_list: *mut WlanInterfaceInfoList = std::ptr::null_mut();
        if unsafe { (a.enum_interfaces)(h.raw, std::ptr::null_mut(), &mut raw_list) } != 0 {
            return None;
        }
        let list_mem = unsafe { WlanMem::from_raw(raw_list, a.free_memory)? };
        let list = list_mem.as_ref();
        let count = list.dw_number_of_items as usize;
        if count == 0 {
            return None;
        }
        let items = unsafe {
            let ptr = std::ptr::addr_of!(list.interface_info).cast::<WlanInterfaceInfo>();
            std::slice::from_raw_parts(ptr, count)
        };
        items
            .iter()
            .find(|i| i.is_state == WLAN_INTERFACE_STATE_CONNECTED)
            .or_else(|| items.iter().find(|i| i.is_state != WLAN_INTERFACE_STATE_NOT_READY))
            .or_else(|| items.first())
            .map(|i| i.interface_guid)
    }
}

/// Deduplicate, merge saved profile metadata, filter empty/null SSIDs, and sort Wi-Fi networks:
/// `connected` desc -> `saved` desc -> `in_range` desc -> `signal` desc -> case-insensitive `ssid` asc.
pub fn merge_wifi_networks(profiles: &[String], available: &[WifiNetwork]) -> Vec<WifiNetwork> {
    let mut out: Vec<WifiNetwork> = Vec::new();
    for item in available {
        let ssid = item.ssid.trim_end_matches('\0');
        if ssid.is_empty() {
            continue;
        }
        let bars = wifi_bars(item.signal.min(100));
        let signal = item.signal.min(100);
        if let Some(existing) = out.iter_mut().find(|n| n.ssid == ssid) {
            let take_better = signal > existing.signal || (item.connected && !existing.connected);
            existing.connected |= item.connected;
            existing.saved |= item.saved || item.profile_name.is_some();
            existing.in_range |= item.in_range;
            if existing.profile_name.is_none() {
                existing.profile_name = item.profile_name.clone();
            }
            if take_better {
                existing.signal = signal;
                existing.bars = bars;
                existing.secured = item.secured;
            }
            if existing.connected {
                existing.in_range = true;
            }
        } else {
            out.push(WifiNetwork {
                ssid: ssid.to_string(),
                profile_name: item.profile_name.clone(),
                signal,
                bars,
                secured: item.secured,
                connected: item.connected,
                saved: item.saved || item.profile_name.is_some(),
                in_range: item.in_range || item.connected,
            });
        }
    }

    for p in profiles {
        let p = p.trim_end_matches('\0');
        if p.is_empty() {
            continue;
        }
        if let Some(existing) = out
            .iter_mut()
            .find(|n| n.profile_name.as_deref() == Some(p) || n.ssid == p)
        {
            existing.saved = true;
            if existing.profile_name.is_none() {
                existing.profile_name = Some(p.to_string());
            }
        } else {
            out.push(WifiNetwork {
                ssid: p.to_string(),
                profile_name: Some(p.to_string()),
                signal: 0,
                bars: 0,
                secured: true,
                connected: false,
                saved: true,
                in_range: false,
            });
        }
    }

    out.sort_by(|a, b| {
        b.connected
            .cmp(&a.connected)
            .then_with(|| b.saved.cmp(&a.saved))
            .then_with(|| b.in_range.cmp(&a.in_range))
            .then_with(|| b.signal.cmp(&a.signal))
            .then_with(|| a.ssid.to_lowercase().cmp(&b.ssid.to_lowercase()))
            .then_with(|| a.ssid.cmp(&b.ssid))
    });
    out
}

/// Enumerate Wi-Fi radio state and merged saved + nearby networks using `wlanapi.dll`. Blocking: workers only.
pub fn wifi_networks(trigger_scan: bool) -> (Option<bool>, Vec<WifiNetwork>) {
    let radio = wifi_on();
    if radio != Some(true) {
        return (radio, Vec::new());
    }
    let Some(a) = wlan::api() else {
        return (radio, Vec::new());
    };
    let Some(h) = wlan::WlanHandle::open(a) else {
        return (radio, Vec::new());
    };
    let Some(guid) = wlan::select_primary_interface(a, &h) else {
        return (radio, Vec::new());
    };
    if trigger_scan {
        unsafe {
            let _ = (a.scan)(h.raw, &guid, std::ptr::null(), std::ptr::null(), std::ptr::null_mut());
        }
    }

    let mut profiles = Vec::new();
    let mut raw_profiles: *mut wlan::WlanProfileInfoList = std::ptr::null_mut();
    if unsafe { (a.get_profile_list)(h.raw, &guid, std::ptr::null_mut(), &mut raw_profiles) } == 0 {
        if let Some(mem) = unsafe { wlan::WlanMem::from_raw(raw_profiles, a.free_memory) } {
            let list = mem.as_ref();
            let count = list.dw_number_of_items as usize;
            if count > 0 {
                let items = unsafe {
                    let ptr = std::ptr::addr_of!(list.profile_info).cast::<wlan::WlanProfileInfo>();
                    std::slice::from_raw_parts(ptr, count)
                };
                for item in items {
                    let name = wlan::utf16_z(&item.str_profile_name);
                    if !name.is_empty() {
                        profiles.push(name);
                    }
                }
            }
        }
    }

    let mut available = Vec::new();
    let flags = wlan::WLAN_AVAILABLE_NETWORK_INCLUDE_ALL_ADHOC_PROFILES
        | wlan::WLAN_AVAILABLE_NETWORK_INCLUDE_ALL_MANUAL_HIDDEN_PROFILES;
    let mut raw_nets: *mut wlan::WlanAvailableNetworkList = std::ptr::null_mut();
    if unsafe { (a.get_available_network_list)(h.raw, &guid, flags, std::ptr::null_mut(), &mut raw_nets) } == 0 {
        if let Some(mem) = unsafe { wlan::WlanMem::from_raw(raw_nets, a.free_memory) } {
            let list = mem.as_ref();
            let count = list.dw_number_of_items as usize;
            if count > 0 {
                let items = unsafe {
                    let ptr = std::ptr::addr_of!(list.network).cast::<wlan::WlanAvailableNetwork>();
                    std::slice::from_raw_parts(ptr, count)
                };
                for item in items {
                    let ssid = wlan::decode_ssid(&item.dot11_ssid);
                    if ssid.is_empty() {
                        continue;
                    }
                    let prof = wlan::utf16_z(&item.str_profile_name);
                    let profile_name = (!prof.is_empty()).then_some(prof);
                    let signal = item.wlan_signal_quality.min(100) as u8;
                    let connected = (item.dw_flags & wlan::WLAN_AVAILABLE_NETWORK_CONNECTED) != 0;
                    let saved = (item.dw_flags & wlan::WLAN_AVAILABLE_NETWORK_HAS_PROFILE) != 0 || profile_name.is_some();
                    let in_range = connected || item.u_number_of_bssids > 0;
                    available.push(WifiNetwork {
                        ssid,
                        profile_name,
                        signal,
                        bars: wifi_bars(signal),
                        secured: item.b_security_enabled != 0,
                        connected,
                        saved,
                        in_range,
                    });
                }
            }
        }
    }

    (Some(true), merge_wifi_networks(&profiles, &available))
}

/// Connect to a saved profile or an open network via `WlanConnect`. Unsaved secured networks return `NeedsCredentials`.
pub fn wifi_connect(ssid: &str, profile: Option<&str>, secured: bool) -> WifiConnectResult {
    if profile.is_none() && secured {
        return WifiConnectResult::NeedsCredentials;
    }
    let Some(a) = wlan::api() else {
        return WifiConnectResult::Failed;
    };
    let Some(h) = wlan::WlanHandle::open(a) else {
        return WifiConnectResult::Failed;
    };
    let Some(guid) = wlan::select_primary_interface(a, &h) else {
        return WifiConnectResult::Failed;
    };

    if let Some(p) = profile {
        let wide_profile = crate::shell::wide(p);
        let mut params = wlan::WlanConnectionParameters {
            wlan_connection_mode: wlan::WLAN_CONNECTION_MODE_PROFILE,
            str_profile: wide_profile.as_ptr(),
            p_dot11_ssid: std::ptr::null(),
            p_desired_bssid_list: std::ptr::null(),
            dot11_bss_type: wlan::DOT11_BSS_TYPE_INFRASTRUCTURE,
            dw_flags: 0,
        };
        let mut err = unsafe { (a.connect)(h.raw, &guid, &params, std::ptr::null_mut()) };
        if err != 0 {
            params.dot11_bss_type = wlan::DOT11_BSS_TYPE_ANY;
            err = unsafe { (a.connect)(h.raw, &guid, &params, std::ptr::null_mut()) };
        }
        if err == 0 {
            WifiConnectResult::Connected
        } else {
            WifiConnectResult::Failed
        }
    } else {
        let bytes = ssid.as_bytes();
        if bytes.is_empty() || bytes.len() > 32 {
            return WifiConnectResult::Failed;
        }
        let mut dot11 = wlan::Dot11Ssid {
            u_ssid_length: bytes.len() as u32,
            uc_ssid: [0u8; 32],
        };
        dot11.uc_ssid[..bytes.len()].copy_from_slice(bytes);
        let params = wlan::WlanConnectionParameters {
            wlan_connection_mode: wlan::WLAN_CONNECTION_MODE_DISCOVERY_UNSECURE,
            str_profile: std::ptr::null(),
            p_dot11_ssid: &dot11,
            p_desired_bssid_list: std::ptr::null(),
            dot11_bss_type: wlan::DOT11_BSS_TYPE_INFRASTRUCTURE,
            dw_flags: 0,
        };
        if unsafe { (a.connect)(h.raw, &guid, &params, std::ptr::null_mut()) } == 0 {
            WifiConnectResult::Connected
        } else {
            WifiConnectResult::Failed
        }
    }
}

/// Disconnect the active WLAN interface via `WlanDisconnect`. Blocking: workers only.
pub fn wifi_disconnect() -> bool {
    let Some(a) = wlan::api() else {
        return false;
    };
    let Some(h) = wlan::WlanHandle::open(a) else {
        return false;
    };
    let Some(guid) = wlan::select_primary_interface(a, &h) else {
        return false;
    };
    unsafe { (a.disconnect)(h.raw, &guid, std::ptr::null_mut()) == 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wlan_repr_c_layout_assertions() {
        use std::mem::{align_of, size_of};
        assert_eq!(size_of::<wlan::Dot11Ssid>(), 36);
        assert_eq!(align_of::<wlan::Dot11Ssid>(), 4);
        assert_eq!(size_of::<wlan::WlanInterfaceInfo>(), 532);
        assert_eq!(align_of::<wlan::WlanInterfaceInfo>(), 4);
        assert_eq!(size_of::<wlan::WlanInterfaceInfoList>(), 540);
        assert_eq!(align_of::<wlan::WlanInterfaceInfoList>(), 4);
        assert_eq!(size_of::<wlan::WlanProfileInfo>(), 516);
        assert_eq!(align_of::<wlan::WlanProfileInfo>(), 4);
        assert_eq!(size_of::<wlan::WlanProfileInfoList>(), 524);
        assert_eq!(align_of::<wlan::WlanProfileInfoList>(), 4);
        assert_eq!(size_of::<wlan::WlanAvailableNetwork>(), 628);
        assert_eq!(align_of::<wlan::WlanAvailableNetwork>(), 4);
        assert_eq!(size_of::<wlan::WlanAvailableNetworkList>(), 636);
        assert_eq!(align_of::<wlan::WlanAvailableNetworkList>(), 4);
        #[cfg(target_pointer_width = "64")]
        {
            assert_eq!(size_of::<wlan::WlanConnectionParameters>(), 40);
            assert_eq!(align_of::<wlan::WlanConnectionParameters>(), 8);
        }
    }

    #[test]
    fn ssid_bounds_decoding_clamps_to_32_bytes() {
        let mut s = wlan::Dot11Ssid { u_ssid_length: 99, uc_ssid: [b'A'; 32] };
        assert_eq!(wlan::decode_ssid(&s).len(), 32);
        s.u_ssid_length = 0;
        assert_eq!(wlan::decode_ssid(&s), "");
        s.u_ssid_length = 5;
        s.uc_ssid = [0; 32];
        assert_eq!(wlan::decode_ssid(&s), "");
    }

    #[test]
    fn wifi_bars_maps_signal_ranges() {
        assert_eq!(wifi_bars(0), 0);
        assert_eq!(wifi_bars(14), 0);
        assert_eq!(wifi_bars(15), 1);
        assert_eq!(wifi_bars(44), 1);
        assert_eq!(wifi_bars(45), 2);
        assert_eq!(wifi_bars(74), 2);
        assert_eq!(wifi_bars(75), 3);
        assert_eq!(wifi_bars(100), 3);
    }

    #[test]
    fn wifi_network_merge_deduplicates_and_sorts_connected_saved_nearby() {
        let mk = |ssid: &str, profile: Option<&str>, signal: u8, secured: bool, connected: bool, saved: bool, in_range: bool| WifiNetwork {
            ssid: ssid.into(),
            profile_name: profile.map(str::to_string),
            signal,
            bars: wifi_bars(signal),
            secured,
            connected,
            saved,
            in_range,
        };
        let profiles = vec!["Home5G".to_string(), "OldHotel".to_string(), "".to_string()];
        let available = vec![
            mk("", None, 90, true, false, false, true),
            mk("CafeFree", None, 80, false, false, false, true),
            mk("betaNet", None, 60, true, false, false, true),
            mk("AlphaNet", None, 60, true, false, false, true),
            mk("Home5G", None, 40, true, false, false, true),
            mk("Home5G", Some("Home5G"), 82, true, true, true, true),
            mk("OfficeNet", Some("OfficeNet"), 55, true, false, true, true),
        ];

        let merged = merge_wifi_networks(&profiles, &available);
        let ssids: Vec<&str> = merged.iter().map(|n| n.ssid.as_str()).collect();
        assert_eq!(ssids, vec!["Home5G", "OfficeNet", "OldHotel", "CafeFree", "AlphaNet", "betaNet"]);

        assert!(merged[0].connected && merged[0].saved && merged[0].in_range);
        assert_eq!(merged[0].signal, 82);
        assert_eq!(merged[0].bars, 3);

        assert!(!merged[1].connected && merged[1].saved && merged[1].in_range);
        assert!(!merged[2].connected && merged[2].saved && !merged[2].in_range);
        assert!(!merged[3].saved && merged[3].in_range && !merged[3].secured);

        // Connected lower-signal BSS still overrides secured/signal from an earlier non-connected duplicate.
        let dup_connected = vec![
            mk("Corp", None, 95, false, false, false, true),
            mk("Corp", Some("Corp"), 60, true, true, true, true),
        ];
        let merged_corp = merge_wifi_networks(&[], &dup_connected);
        assert_eq!(merged_corp.len(), 1);
        assert!(merged_corp[0].connected);
        assert!(merged_corp[0].secured);
        assert_eq!(merged_corp[0].signal, 60);
    }

    #[test]
    fn wifi_connect_unsaved_secured_requests_credentials() {
        assert_eq!(wifi_connect("CorpWifi", None, true), WifiConnectResult::NeedsCredentials);
    }
}

