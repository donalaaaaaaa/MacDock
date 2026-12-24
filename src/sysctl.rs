//! System controls behind Control Center (port of SystemControls.cs): master volume, panel brightness,
//! Bluetooth radio, dark mode and Windows' power mode. The slow ones (WMI, radios) are called from workers.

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

fn wmi() -> Option<IWbemServices> {
    unsafe {
        let loc: IWbemLocator = CoCreateInstance(&WbemLocator, None, CLSCTX_INPROC_SERVER).ok()?;
        let svc = loc.ConnectServer(&BSTR::from("root\\wmi"), &BSTR::new(), &BSTR::new(), &BSTR::new(), 0, &BSTR::new(), None).ok()?;
        let _ = CoSetProxyBlanket(&svc, 10, 0, PCWSTR::null(), RPC_C_AUTHN_LEVEL_CALL, RPC_C_IMP_LEVEL_IMPERSONATE, None, EOAC_NONE);
        Some(svc)
    }
}

fn first(svc: &IWbemServices, query: &str) -> Option<IWbemClassObject> {
    unsafe {
        let en = svc
            .ExecQuery(&BSTR::from("WQL"), &BSTR::from(query), WBEM_FLAG_FORWARD_ONLY | WBEM_FLAG_RETURN_IMMEDIATELY, None)
            .ok()?;
        let mut objs = [None];
        let mut n = 0u32;
        let _ = en.Next(WBEM_INFINITE, &mut objs, &mut n);
        objs[0].take()
    }
}

/// 0-100, or None (no WMI brightness: desktop monitor).
pub fn brightness() -> Option<u8> {
    let svc = wmi()?;
    let o = first(&svc, "SELECT CurrentBrightness FROM WmiMonitorBrightness")?;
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

fn powrprof(name: &[u8]) -> Option<unsafe extern "system" fn() -> isize> {
    unsafe {
        let lib = LoadLibraryW(w!("powrprof.dll")).ok()?;
        GetProcAddress(lib, PCSTR(name.as_ptr()))
    }
}

fn overlay(name: &[u8]) -> Option<usize> {
    let f: GetOverlay = unsafe { std::mem::transmute(powrprof(name)?) };
    let mut g = GUID::zeroed();
    if unsafe { f(&mut g) } != 0 {
        return None;
    }
    POWER_MODES.iter().position(|m| m.1 == g)
}

/// The mode the user picked (Settings › Power mode). Not the effective one: Energy Saver forces the effective
/// overlay to Efficiency, which made the tile show Efficiency and a click look like it did nothing.
pub fn power_mode() -> usize {
    overlay(b"PowerGetActualOverlayScheme\0").unwrap_or(1)
}

/// Energy Saver (or battery saver) is holding the system at Efficiency over the user's pick.
pub fn power_saver() -> bool {
    overlay(b"PowerGetEffectiveOverlayScheme\0") == Some(0) && power_mode() != 0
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
    let Some(f) = powrprof(b"PowerSetActiveOverlayScheme\0") else { return };
    // the GUID goes by value; on x64 a 16-byte struct is passed by pointer, same as *const GUID
    let f: SetOverlay = unsafe { std::mem::transmute(f) };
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

