//! Real Windows 11 system telemetry & controls: Core Audio volume, LCD/WMI brightness,
//! Wi-Fi/Bluetooth status & toggle, power/battery status, power saver, and dark mode.

use std::sync::{Arc, Mutex};

use windows::core::{w, BSTR, GUID, PCSTR, PCWSTR, VARIANT};
use windows::Devices::Radios::{Radio, RadioKind, RadioState};
use windows::Networking::Connectivity::{NetworkConnectivityLevel, NetworkInformation};
use windows::Win32::Foundation::{CloseHandle, GENERIC_READ, GENERIC_WRITE, LPARAM, WPARAM};
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::{eMultimedia, eRender, IMMDeviceEnumerator, MMDeviceEnumerator};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoSetProxyBlanket, CoUninitialize, CLSCTX_ALL, CLSCTX_INPROC_SERVER,
    COINIT_MULTITHREADED, EOAC_NONE, RPC_C_AUTHN_LEVEL_CALL, RPC_C_IMP_LEVEL_IMPERSONATE,
};
use windows::Win32::System::IO::DeviceIoControl;
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
use windows::Win32::System::Registry::{
    RegCloseKey, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE,
    REG_DWORD,
};
use windows::Win32::System::Wmi::{
    IWbemClassObject, IWbemLocator, IWbemServices, WbemLocator, WBEM_FLAG_FORWARD_ONLY,
    WBEM_FLAG_RETURN_IMMEDIATELY, WBEM_GENERIC_FLAG_TYPE, WBEM_INFINITE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    SendMessageTimeoutW, HWND_BROADCAST, SMTO_ABORTIFHUNG, WM_SETTINGCHANGE,
};

#[derive(Clone, Debug)]
pub struct SysState {
    pub volume: f32,
    pub muted: bool,
    pub brightness: Option<u8>,
    pub wifi_connected: bool,
    pub wifi_on: bool,
    pub wifi_name: String,
    pub bt_available: bool,
    pub bt_on: bool,
    pub battery_pct: Option<u8>,
    pub charging: bool,
    pub power_saver: bool,
    pub dark_mode: bool,
}

impl Default for SysState {
    fn default() -> Self {
        Self {
            volume: 0.65,
            muted: false,
            brightness: Some(80),
            wifi_connected: true,
            wifi_on: true,
            wifi_name: "Wi-Fi".to_string(),
            bt_available: true,
            bt_on: false,
            battery_pct: Some(100),
            charging: true,
            power_saver: false,
            dark_mode: false,
        }
    }
}

// ---- Core Audio volume

fn audio_endpoint() -> Option<IAudioEndpointVolume> {
    unsafe {
        let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
        let dev = en.GetDefaultAudioEndpoint(eRender, eMultimedia).ok()?;
        dev.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None).ok()
    }
}

pub fn read_volume() -> (f32, bool) {
    let Some(ep) = audio_endpoint() else {
        return (0.5, false);
    };
    unsafe {
        let vol = ep.GetMasterVolumeLevelScalar().unwrap_or(0.5).clamp(0.0, 1.0);
        let muted = ep.GetMute().map(|b| b.as_bool()).unwrap_or(false);
        (vol, muted)
    }
}

pub fn set_volume(v: f32) {
    if let Some(ep) = audio_endpoint() {
        unsafe {
            let v = v.clamp(0.0, 1.0);
            let _ = ep.SetMasterVolumeLevelScalar(v, std::ptr::null());
            let _ = ep.SetMute(v <= 0.001, std::ptr::null());
        }
    }
}

pub fn toggle_mute() -> (f32, bool) {
    if let Some(ep) = audio_endpoint() {
        unsafe {
            let muted = ep.GetMute().map(|b| b.as_bool()).unwrap_or(false);
            let _ = ep.SetMute(!muted, std::ptr::null());
        }
    }
    read_volume()
}

// ---- Power & Battery

pub fn read_battery() -> (Option<u8>, bool) {
    let mut ps = SYSTEM_POWER_STATUS::default();
    if unsafe { GetSystemPowerStatus(&mut ps) }.is_err() {
        return (None, false);
    }
    if ps.BatteryFlag == 128 || ps.BatteryFlag == 255 || ps.BatteryLifePercent > 100 {
        return (None, ps.ACLineStatus == 1);
    }
    let charging = ps.ACLineStatus == 1 || (ps.BatteryFlag & 8) != 0;
    (Some(ps.BatteryLifePercent), charging)
}

// ---- Network (WinRT)

pub fn read_wifi_connection() -> (bool, String) {
    let Ok(profile) = NetworkInformation::GetInternetConnectionProfile() else {
        return (false, "未连接".to_string());
    };
    let level = profile.GetNetworkConnectivityLevel().ok();
    let connected = matches!(
        level,
        Some(NetworkConnectivityLevel::InternetAccess | NetworkConnectivityLevel::LocalAccess)
    );
    let name = profile
        .ProfileName()
        .map(|s| s.to_string())
        .unwrap_or_else(|_| "已连接".to_string());
    (connected, name)
}

// ---- Radios (Wi-Fi / Bluetooth)

fn find_radio(kind: RadioKind) -> Option<Radio> {
    let _ = Radio::RequestAccessAsync().and_then(|o| o.get());
    Radio::GetRadiosAsync()
        .and_then(|o| o.get())
        .ok()?
        .into_iter()
        .find(|r| r.Kind().is_ok_and(|k| k == kind))
}

pub fn read_radio_on(kind: RadioKind) -> Option<bool> {
    let r = find_radio(kind)?;
    Some(r.State().ok() == Some(RadioState::On))
}

pub fn set_radio_on(kind: RadioKind, on: bool) {
    if let Some(r) = find_radio(kind) {
        let _ = r
            .SetStateAsync(if on { RadioState::On } else { RadioState::Off })
            .and_then(|o| o.get());
    }
}

// ---- Brightness (LCD IOCTL + WMI)

fn connect_wmi() -> Option<IWbemServices> {
    unsafe {
        let loc: IWbemLocator = CoCreateInstance(&WbemLocator, None, CLSCTX_INPROC_SERVER).ok()?;
        let svc = loc
            .ConnectServer(
                &BSTR::from("root\\wmi"),
                &BSTR::new(),
                &BSTR::new(),
                &BSTR::new(),
                0,
                &BSTR::new(),
                None,
            )
            .ok()?;
        let _ = CoSetProxyBlanket(
            &svc,
            10,
            0,
            PCWSTR::null(),
            RPC_C_AUTHN_LEVEL_CALL,
            RPC_C_IMP_LEVEL_IMPERSONATE,
            None,
            EOAC_NONE,
        );
        Some(svc)
    }
}

fn wmi_first(svc: &IWbemServices, query: &str) -> Option<IWbemClassObject> {
    unsafe {
        let en = svc
            .ExecQuery(
                &BSTR::from("WQL"),
                &BSTR::from(query),
                WBEM_FLAG_FORWARD_ONLY | WBEM_FLAG_RETURN_IMMEDIATELY,
                None,
            )
            .ok()?;
        let mut objs = [None];
        let mut n = 0u32;
        if en.Next(WBEM_INFINITE, &mut objs, &mut n).is_ok() && n > 0 {
            objs[0].take()
        } else {
            None
        }
    }
}

pub fn read_brightness() -> Option<u8> {
    let svc = connect_wmi()?;
    let obj = wmi_first(&svc, "SELECT CurrentBrightness FROM WmiMonitorBrightness")?;
    unsafe {
        let mut v = VARIANT::default();
        obj.Get(w!("CurrentBrightness"), 0, &mut v, None, None).ok()?;
        i32::try_from(&v)
            .ok()
            .or_else(|| u32::try_from(&v).ok().map(|x| x as i32))
            .map(|x| x.clamp(0, 100) as u8)
    }
}

fn set_brightness_ioctl(pct: u8) -> bool {
    const IOCTL_VIDEO_SET_DISPLAY_BRIGHTNESS: u32 = 0x0023_049C;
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
        let ok = DeviceIoControl(
            h,
            IOCTL_VIDEO_SET_DISPLAY_BRIGHTNESS,
            Some(buf.as_ptr().cast()),
            buf.len() as u32,
            None,
            0,
            None,
            None,
        )
        .is_ok();
        let _ = CloseHandle(h);
        ok
    }
}

pub fn set_brightness(pct: u8) {
    if set_brightness_ioctl(pct) {
        return;
    }
    let Some(svc) = connect_wmi() else { return };
    let Some(inst) = wmi_first(&svc, "SELECT * FROM WmiMonitorBrightnessMethods") else {
        return;
    };
    unsafe {
        let mut path = VARIANT::default();
        if inst.Get(w!("__PATH"), 0, &mut path, None, None).is_err() {
            return;
        }
        let Ok(path) = BSTR::try_from(&path) else { return };
        let mut class = None;
        if svc
            .GetObject(
                &BSTR::from("WmiMonitorBrightnessMethods"),
                WBEM_GENERIC_FLAG_TYPE(0),
                None,
                Some(&mut class),
                None,
            )
            .is_err()
        {
            return;
        }
        let Some(class) = class else { return };
        let mut sig = None;
        if class
            .GetMethod(w!("WmiSetBrightness"), 0, &mut sig, std::ptr::null_mut())
            .is_err()
        {
            return;
        }
        let Some(sig) = sig else { return };
        let Ok(params) = sig.SpawnInstance(0) else { return };
        let _ = params.Put(w!("Timeout"), 0, &VARIANT::from(1i32), 0);
        let _ = params.Put(w!("Brightness"), 0, &VARIANT::from(pct.min(100)), 0);
        let _ = svc.ExecMethod(
            &path,
            &BSTR::from("WmiSetBrightness"),
            WBEM_GENERIC_FLAG_TYPE(0),
            None,
            &params,
            None,
            None,
        );
    }
}

// ---- Power mode (Better Battery vs Balanced overlay via powrprof)

const GUID_BETTER_BATTERY: GUID = GUID::from_u128(0x961cc777_2547_4f9d_8174_7d86181b8a7a);
const GUID_BALANCED: GUID = GUID::from_u128(0x00000000_0000_0000_0000_000000000000);

type GetOverlayFn = unsafe extern "system" fn(*mut GUID) -> u32;
type SetOverlayFn = unsafe extern "system" fn(*const GUID) -> u32;

pub fn read_power_saver() -> bool {
    unsafe {
        let Ok(lib) = LoadLibraryW(w!("powrprof.dll")) else {
            return false;
        };
        let Some(fp) = GetProcAddress(lib, PCSTR(b"PowerGetEffectiveOverlayScheme\0".as_ptr())) else {
            return false;
        };
        let get_fn: GetOverlayFn = std::mem::transmute(fp);
        let mut g = GUID::zeroed();
        get_fn(&mut g) == 0 && g == GUID_BETTER_BATTERY
    }
}

pub fn set_power_saver(on: bool) {
    unsafe {
        let Ok(lib) = LoadLibraryW(w!("powrprof.dll")) else { return };
        let Some(fp) = GetProcAddress(lib, PCSTR(b"PowerSetActiveOverlayScheme\0".as_ptr())) else {
            return;
        };
        let set_fn: SetOverlayFn = std::mem::transmute(fp);
        let g = if on { GUID_BETTER_BATTERY } else { GUID_BALANCED };
        let _ = set_fn(&g);
    }
}

// ---- Windows Dark Theme

const THEME_KEY: windows::core::PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize");

pub fn read_dark_mode() -> bool {
    unsafe {
        let mut hk = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, THEME_KEY, 0, KEY_READ, &mut hk).is_err() {
            return false;
        }
        let mut val = 1u32;
        let mut size = std::mem::size_of::<u32>() as u32;
        let ok = RegQueryValueExW(
            hk,
            w!("AppsUseLightTheme"),
            None,
            None,
            Some(&mut val as *mut u32 as *mut u8),
            Some(&mut size),
        )
        .is_ok();
        let _ = RegCloseKey(hk);
        ok && val == 0
    }
}

pub fn set_dark_mode(dark: bool) {
    unsafe {
        let mut hk = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, THEME_KEY, 0, KEY_SET_VALUE, &mut hk).is_err() {
            return;
        }
        let light: u32 = if dark { 0 } else { 1 };
        let bytes = light.to_le_bytes();
        let _ = RegSetValueExW(hk, w!("AppsUseLightTheme"), 0, REG_DWORD, Some(&bytes));
        let _ = RegSetValueExW(hk, w!("SystemUsesLightTheme"), 0, REG_DWORD, Some(&bytes));
        let _ = RegCloseKey(hk);
        let msg = w!("ImmersiveColorSet");
        let _ = SendMessageTimeoutW(
            HWND_BROADCAST,
            WM_SETTINGCHANGE,
            WPARAM(0),
            LPARAM(msg.as_ptr() as isize),
            SMTO_ABORTIFHUNG,
            150,
            None,
        );
    }
}

/// Fast synchronous poll for lightweight telemetry (audio + battery + dark mode + wifi profile).
pub fn read_fast_snapshot(prev: &SysState) -> SysState {
    let (volume, muted) = read_volume();
    let (battery_pct, charging) = read_battery();
    let (wifi_connected, wifi_name) = read_wifi_connection();
    let dark_mode = read_dark_mode();
    SysState {
        volume,
        muted,
        brightness: prev.brightness,
        wifi_connected,
        wifi_on: prev.wifi_on || wifi_connected,
        wifi_name,
        bt_available: prev.bt_available,
        bt_on: prev.bt_on,
        battery_pct,
        charging,
        power_saver: prev.power_saver,
        dark_mode,
    }
}

/// Spawn an async worker refresh for slow WMI/Radio queries so the UI thread never stalls.
pub fn spawn_full_refresh(slot: Arc<Mutex<SysState>>) {
    std::thread::spawn(move || {
        let com = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() };
        let (volume, muted) = read_volume();
        let (battery_pct, charging) = read_battery();
        let (wifi_connected, wifi_name) = read_wifi_connection();
        let wifi_on = read_radio_on(RadioKind::WiFi).unwrap_or(wifi_connected);
        let bt_opt = read_radio_on(RadioKind::Bluetooth);
        let brightness = read_brightness();
        let power_saver = read_power_saver();
        let dark_mode = read_dark_mode();
        if let Ok(mut s) = slot.lock() {
            s.volume = volume;
            s.muted = muted;
            s.battery_pct = battery_pct;
            s.charging = charging;
            s.wifi_connected = wifi_connected;
            s.wifi_on = wifi_on;
            s.wifi_name = wifi_name;
            s.bt_available = bt_opt.is_some();
            s.bt_on = bt_opt.unwrap_or(false);
            s.brightness = brightness;
            s.power_saver = power_saver;
            s.dark_mode = dark_mode;
        }
        if com {
            unsafe { CoUninitialize() };
        }
    });
}
