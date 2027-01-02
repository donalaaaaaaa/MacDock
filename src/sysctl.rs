//! Real Windows 11 system telemetry & controls: Core Audio volume, WMI/IOCTL/DDC brightness,
//! Wi-Fi/Bluetooth status, toggles, live Wi-Fi network scanning/connect (`wlanapi.dll`),
//! paired Classic + BLE Bluetooth enumeration (WinRT `DeviceInformation`), power saver, and dark mode.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex};
use std::time::{Duration, Instant};

use windows::core::{w, BSTR, GUID, HSTRING, PCSTR, PCWSTR, VARIANT};
use windows::Devices::Enumeration::DeviceInformation;
use windows::Devices::Radios::{Radio, RadioKind, RadioState};
use windows::Foundation::Collections::IIterable;
use windows::Win32::Foundation::{CloseHandle, FreeLibrary, GENERIC_READ, GENERIC_WRITE, HANDLE, LPARAM, WPARAM};
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::{eMultimedia, eRender, IMMDeviceEnumerator, MMDeviceEnumerator};
use windows::Win32::NetworkManagement::WiFi::{
    wlan_connection_mode_profile, wlan_interface_state_connected, wlan_intf_opcode_current_connection,
    wlan_notification_acm_scan_complete, wlan_notification_acm_scan_fail, WlanCloseHandle, WlanConnect,
    WlanDisconnect, WlanEnumInterfaces, WlanFreeMemory, WlanGetAvailableNetworkList, WlanOpenHandle,
    WlanQueryInterface, WlanRegisterNotification, WlanScan, DOT11_BSS_TYPE, L2_NOTIFICATION_DATA,
    WLAN_AVAILABLE_NETWORK_CONNECTED, WLAN_AVAILABLE_NETWORK_HAS_PROFILE, WLAN_AVAILABLE_NETWORK_LIST,
    WLAN_CONNECTION_ATTRIBUTES, WLAN_CONNECTION_PARAMETERS, WLAN_INTERFACE_INFO_LIST,
    WLAN_NOTIFICATION_SOURCE_ACM, WLAN_NOTIFICATION_SOURCE_NONE,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoSetProxyBlanket, CoUninitialize, CLSCTX_ALL, CLSCTX_INPROC_SERVER, COINIT,
    COINIT_APARTMENTTHREADED, COINIT_MULTITHREADED, EOAC_NONE, RPC_C_AUTHN_LEVEL_CALL, RPC_C_IMP_LEVEL_IMPERSONATE,
};
use windows::Win32::System::IO::DeviceIoControl;
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32,
};
use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
use windows::Win32::System::Registry::{
    RegCloseKey, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE,
    REG_DWORD, REG_VALUE_TYPE,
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
            volume: 0.5,
            muted: false,
            brightness: None,
            wifi_connected: false,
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

#[derive(Clone, Debug)]
pub struct WifiNetwork {
    pub ssid: String,
    pub profile_name: String,
    pub signal: u8,
    pub connected: bool,
    pub has_profile: bool,
    pub secured: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BtCategory {
    Audio,
    Mouse,
    Keyboard,
    Phone,
    Other,
}

#[derive(Clone, Debug)]
pub struct BtDevice {
    pub name: String,
    pub connected: bool,
    pub battery_pct: Option<u8>,
    pub category: BtCategory,
}

// ---- Core Audio volume (thread-local cached enumerator + endpoint to avoid COM churn)

struct CachedAudio {
    enumerator: IMMDeviceEnumerator,
    endpoint: Option<(IAudioEndpointVolume, Instant)>,
}

thread_local! {
    static AUDIO_CACHE: RefCell<Option<CachedAudio>> = const { RefCell::new(None) };
}

fn with_audio_endpoint<R>(force_refresh: bool, f: impl FnOnce(&IAudioEndpointVolume) -> R) -> Option<R> {
    AUDIO_CACHE.with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot.is_none() {
            let en: IMMDeviceEnumerator =
                unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }.ok()?;
            *slot = Some(CachedAudio {
                enumerator: en,
                endpoint: None,
            });
        }
        let cache = slot.as_mut()?;
        let need_ep = force_refresh
            || cache
                .endpoint
                .as_ref()
                .map(|(_, at)| at.elapsed() >= Duration::from_secs(3))
                .unwrap_or(true);
        if need_ep {
            let ep = unsafe {
                cache
                    .enumerator
                    .GetDefaultAudioEndpoint(eRender, eMultimedia)
                    .ok()
                    .and_then(|dev| dev.Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None).ok())
            };
            cache.endpoint = ep.map(|e| (e, Instant::now()));
        }
        cache.endpoint.as_ref().map(|(ep, _)| f(ep))
    })
}

pub fn invalidate_audio_cache() {
    AUDIO_CACHE.with(|cell| {
        if let Some(cache) = cell.borrow_mut().as_mut() {
            cache.endpoint = None;
        }
    });
}

/// Returns `true` iff `CoInitializeEx` incremented the thread's COM apartment refcount
/// (`S_OK` or `S_FALSE`) and therefore MUST be paired with a matching `CoUninitialize()`.
/// Returns `false` for `RPC_E_CHANGED_MODE` and all other failure `HRESULT`s.
#[inline]
pub(crate) fn com_hr_needs_uninit(hr: windows::core::HRESULT) -> bool {
    hr.is_ok()
}

/// RAII guard for Win32 COM apartment initialization.
/// Calls `clear_audio_cache()` and `CoUninitialize()` on `Drop` ONLY when `CoInitializeEx`
/// succeeded (`S_OK` or `S_FALSE`), preventing COM apartment refcount corruption on
/// `RPC_E_CHANGED_MODE` and ensuring thread-local Core Audio COM interfaces drop before teardown.
pub(crate) struct ComGuard {
    needs_uninit: bool,
}

impl ComGuard {
    pub(crate) fn init(coinit: COINIT) -> Self {
        let hr = unsafe { CoInitializeEx(None, coinit) };
        Self {
            needs_uninit: com_hr_needs_uninit(hr),
        }
    }

    pub(crate) fn init_sta() -> Self {
        Self::init(COINIT_APARTMENTTHREADED)
    }

    pub(crate) fn init_mta() -> Self {
        Self::init(COINIT_MULTITHREADED)
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.needs_uninit {
            clear_audio_cache();
            unsafe { CoUninitialize() };
        }
    }
}

/// Drop all thread-local Core Audio COM interfaces BEFORE `CoUninitialize()` runs so
/// `IUnknown::Release()` never fires after COM teardown on thread exit.
pub fn clear_audio_cache() {
    AUDIO_CACHE.with(|cell| {
        if let Ok(mut slot) = cell.try_borrow_mut() {
            *slot = None;
        }
    });
}

fn read_volume() -> (f32, bool) {
    let try_read = |force| {
        with_audio_endpoint(force, |ep| unsafe {
            let vol = ep.GetMasterVolumeLevelScalar().ok()?.clamp(0.0, 1.0);
            let muted = ep.GetMute().ok()?.as_bool();
            Some((vol, muted))
        })
        .flatten()
    };
    try_read(false)
        .or_else(|| try_read(true))
        .unwrap_or((0.5, false))
}

pub fn set_volume(v: f32) {
    let v = v.clamp(0.0, 1.0);
    let ok = with_audio_endpoint(false, |ep| unsafe {
        ep.SetMasterVolumeLevelScalar(v, std::ptr::null()).is_ok()
            && ep.SetMute(v <= 0.001, std::ptr::null()).is_ok()
    })
    .unwrap_or(false);
    if !ok {
        let _ = with_audio_endpoint(true, |ep| unsafe {
            let _ = ep.SetMasterVolumeLevelScalar(v, std::ptr::null());
            let _ = ep.SetMute(v <= 0.001, std::ptr::null());
        });
    }
}

pub fn toggle_mute() -> (f32, bool) {
    let ok = with_audio_endpoint(false, |ep| unsafe {
        let muted = ep.GetMute().ok()?.as_bool();
        ep.SetMute(!muted, std::ptr::null()).ok()?;
        Some(())
    })
    .flatten()
    .is_some();
    if !ok {
        let _ = with_audio_endpoint(true, |ep| unsafe {
            let muted = ep.GetMute().map(|b| b.as_bool()).unwrap_or(false);
            let _ = ep.SetMute(!muted, std::ptr::null());
        });
    }
    read_volume()
}

// ---- Power & Battery

fn read_battery() -> (Option<u8>, bool) {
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

// ---- Network (Pure Win32 Native WLAN API — zero WinRT runtime load at idle)

struct WlanHandleGuard(HANDLE);

impl WlanHandleGuard {
    fn open() -> Option<Self> {
        unsafe {
            let mut negotiated = 0u32;
            let mut client = HANDLE::default();
            if WlanOpenHandle(2, None, &mut negotiated, &mut client) == 0 && !client.is_invalid() {
                Some(Self(client))
            } else {
                None
            }
        }
    }

    #[inline]
    fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for WlanHandleGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = WlanCloseHandle(self.0, None);
            }
            self.0 = HANDLE::default();
        }
    }
}

struct WlanNotifGuard {
    client: HANDLE,
    registered: bool,
}

impl Drop for WlanNotifGuard {
    fn drop(&mut self) {
        if self.registered && !self.client.is_invalid() {
            unsafe {
                let _ = WlanRegisterNotification(
                    self.client,
                    WLAN_NOTIFICATION_SOURCE_NONE,
                    true,
                    None,
                    None,
                    None,
                    None,
                );
            }
            self.registered = false;
        }
    }
}

struct WlanMemGuard(*mut c_void);

impl Drop for WlanMemGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { WlanFreeMemory(self.0 as *const c_void) };
            self.0 = std::ptr::null_mut();
        }
    }
}

const MAX_WLAN_NETWORKS: usize = 4096;
const MAX_CM_ID_LIST_CHARS: u32 = 1_048_576;

/// Iterate over strictly NUL-terminated UTF-16 entries in a Win32 `MULTI_SZ` buffer.
/// Each yielded slice includes its trailing `0u16`, so it is always safe to pass as `PCWSTR`.
/// Unterminated trailing garbage (no NUL before end-of-slice) is skipped safely.
fn iter_multi_sz_nul_terminated(buf: &[u16]) -> impl Iterator<Item = &[u16]> {
    let mut pos = 0usize;
    std::iter::from_fn(move || {
        if pos >= buf.len() || buf[pos] == 0 {
            return None;
        }
        let rel_nul = buf[pos..].iter().position(|&c| c == 0)?;
        let end_incl = pos + rel_nul;
        let slice = &buf[pos..=end_incl];
        pos = end_incl + 1;
        Some(slice)
    })
}

fn read_wifi_connection() -> (bool, String) {
    let Some(client) = WlanHandleGuard::open() else {
        return (false, "未连接".to_string());
    };
    unsafe {
        if let Some((guid, connected)) = first_wlan_interface(client.raw()) {
            if !connected {
                (false, "未连接".to_string())
            } else {
                let mut data_size = 0u32;
                let mut data_ptr: *mut c_void = std::ptr::null_mut();
                let rc = WlanQueryInterface(
                    client.raw(),
                    &guid,
                    wlan_intf_opcode_current_connection,
                    None,
                    &mut data_size,
                    &mut data_ptr,
                    None,
                );
                let _mem = WlanMemGuard(data_ptr);
                let name = if rc == 0
                    && !data_ptr.is_null()
                    && (data_size as usize) >= std::mem::size_of::<WLAN_CONNECTION_ATTRIBUTES>()
                {
                    let attrs = &*(data_ptr as *const WLAN_CONNECTION_ATTRIBUTES);
                    let raw = &attrs.strProfileName;
                    let len = raw.iter().position(|&c| c == 0).unwrap_or(raw.len());
                    let s = String::from_utf16_lossy(&raw[..len]).trim().to_string();
                    if s.is_empty() { "已连接".to_string() } else { s }
                } else {
                    "已连接".to_string()
                };
                (true, name)
            }
        } else {
            (false, "未连接".to_string())
        }
    }
}

fn first_wlan_interface(client: HANDLE) -> Option<(GUID, bool)> {
    unsafe {
        let mut list_ptr: *mut WLAN_INTERFACE_INFO_LIST = std::ptr::null_mut();
        let rc = WlanEnumInterfaces(client, None, &mut list_ptr);
        let _mem = WlanMemGuard(list_ptr as *mut c_void);
        if rc != 0 || list_ptr.is_null() {
            return None;
        }
        let count = (*list_ptr).dwNumberOfItems as usize;
        if count > 0 {
            let first = &*(*list_ptr).InterfaceInfo.as_ptr();
            Some((first.InterfaceGuid, first.isState == wlan_interface_state_connected))
        } else {
            None
        }
    }
}

unsafe fn read_wlan_networks_on_handle(client: HANDLE, iface_guid: &GUID) -> Vec<WifiNetwork> {
    let mut net_ptr: *mut WLAN_AVAILABLE_NETWORK_LIST = std::ptr::null_mut();
    let rc = WlanGetAvailableNetworkList(client, iface_guid, 0, None, &mut net_ptr);
    let _mem = WlanMemGuard(net_ptr as *mut c_void);
    let mut by_ssid: HashMap<String, WifiNetwork> = HashMap::new();
    if rc == 0 && !net_ptr.is_null() {
        let count = ((*net_ptr).dwNumberOfItems as usize).min(MAX_WLAN_NETWORKS);
        let slice = std::slice::from_raw_parts((*net_ptr).Network.as_ptr(), count);
        for n in slice {
            let len = (n.dot11Ssid.uSSIDLength as usize).min(n.dot11Ssid.ucSSID.len());
            if len == 0 {
                continue;
            }
            let ssid = String::from_utf8_lossy(&n.dot11Ssid.ucSSID[..len]).trim().to_string();
            if ssid.is_empty() {
                continue;
            }
            let plen = n.strProfileName.iter().position(|&c| c == 0).unwrap_or(n.strProfileName.len());
            let profile_name = String::from_utf16_lossy(&n.strProfileName[..plen]).trim().to_string();
            let connected = (n.dwFlags & WLAN_AVAILABLE_NETWORK_CONNECTED) != 0;
            let has_profile = (n.dwFlags & WLAN_AVAILABLE_NETWORK_HAS_PROFILE) != 0 || !profile_name.is_empty();
            let secured = n.bSecurityEnabled.as_bool();
            let signal = n.wlanSignalQuality.min(100) as u8;

            let entry = by_ssid.entry(ssid.clone()).or_insert(WifiNetwork {
                ssid,
                profile_name: profile_name.clone(),
                signal,
                connected,
                has_profile,
                secured,
            });
            entry.connected |= connected;
            if has_profile && !profile_name.is_empty() {
                entry.has_profile = true;
                entry.profile_name = profile_name;
            }
            if signal > entry.signal {
                entry.signal = signal;
            }
        }
    }

    let mut list: Vec<WifiNetwork> = by_ssid.into_values().collect();
    list.sort_by(|a, b| {
        b.connected
            .cmp(&a.connected)
            .then_with(|| b.has_profile.cmp(&a.has_profile))
            .then_with(|| b.signal.cmp(&a.signal))
            .then_with(|| a.ssid.cmp(&b.ssid))
    });
    list
}

/// Enumerate real available Wi-Fi networks via native `wlanapi.dll` (zero subprocess flash).
pub fn scan_wifi_networks(trigger_scan: bool) -> Vec<WifiNetwork> {
    let Some(client) = WlanHandleGuard::open() else {
        return Vec::new();
    };
    let Some((iface_guid, _)) = first_wlan_interface(client.raw()) else {
        return Vec::new();
    };
    unsafe {
        if trigger_scan {
            let _ = WlanScan(client.raw(), &iface_guid, None, None, None);
        }
        read_wlan_networks_on_handle(client.raw(), &iface_guid)
    }
}

/// Progressive event-driven Wi-Fi scan:
/// 1) Immediately pushes Windows' cached network list (<10ms).
/// 2) Registers `WLAN_NOTIFICATION_SOURCE_ACM` (`scan_complete` / `scan_fail` / `scan_list_refresh`)
///    and triggers `WlanScan`.
/// 3) Streams newly discovered APs progressively every ~350ms and exits early the instant
///    `scan_complete` arrives or Windows throttles a back-to-back scan with >=2 APs already populated.
pub fn scan_wifi_networks_progressive<F: FnMut(Vec<WifiNetwork>)>(
    timeout_ms: u64,
    mut on_update: F,
) -> Vec<WifiNetwork> {
    const WLAN_ACM_SCAN_LIST_REFRESH: i32 = 26;

    unsafe extern "system" fn on_wlan_notif(data: *mut L2_NOTIFICATION_DATA, ctx: *mut c_void) {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if data.is_null() || ctx.is_null() {
                return;
            }
            let code = (*data).NotificationCode as i32;
            if code == wlan_notification_acm_scan_complete.0
                || code == wlan_notification_acm_scan_fail.0
                || code == WLAN_ACM_SCAN_LIST_REFRESH
            {
                let pair = &*(ctx as *const (Mutex<bool>, Condvar));
                if let Ok(mut done) = pair.0.lock() {
                    *done = true;
                    pair.1.notify_all();
                }
            }
        }));
    }

    let Some(client) = WlanHandleGuard::open() else {
        return Vec::new();
    };
    let Some((iface_guid, _)) = first_wlan_interface(client.raw()) else {
        return Vec::new();
    };

    unsafe {
        let mut best = read_wlan_networks_on_handle(client.raw(), &iface_guid);
        let initial_len = best.len();
        if !best.is_empty() {
            on_update(best.clone());
        }

        // Strict LIFO drop order: `notif_guard` unregisters synchronously BEFORE `waiter` is freed
        // and BEFORE `client` (`WlanHandleGuard`) closes the handle — even if `on_update` panics.
        let waiter = Box::new((Mutex::new(false), Condvar::new()));
        let ctx_ptr = &*waiter as *const (Mutex<bool>, Condvar) as *const c_void;
        let reg_ok = WlanRegisterNotification(
            client.raw(),
            WLAN_NOTIFICATION_SOURCE_ACM,
            true,
            Some(on_wlan_notif),
            Some(ctx_ptr),
            None,
            None,
        ) == 0;
        let notif_guard = WlanNotifGuard {
            client: client.raw(),
            registered: reg_ok,
        };

        let scan_ok = WlanScan(client.raw(), &iface_guid, None, None, None) == 0;
        if scan_ok {
            let started = std::time::Instant::now();
            let deadline = started + std::time::Duration::from_millis(timeout_ms);
            let slice_ms = std::time::Duration::from_millis(350);
            loop {
                let rem = deadline.saturating_duration_since(std::time::Instant::now());
                if rem.is_zero() {
                    break;
                }
                let step = rem.min(slice_ms);
                let mut completed = false;
                if reg_ok {
                    if let Ok(done) = waiter.0.lock() {
                        if *done {
                            completed = true;
                        } else if let Ok((g, _)) = waiter.1.wait_timeout(done, step) {
                            completed = *g;
                        }
                    }
                } else {
                    std::thread::sleep(step);
                }

                let cur = read_wlan_networks_on_handle(client.raw(), &iface_guid);
                let changed = cur.len() != best.len()
                    || cur.iter().zip(best.iter()).any(|(a, b)| a.ssid != b.ssid || a.connected != b.connected);
                if changed && !cur.is_empty() {
                    best = cur;
                    on_update(best.clone());
                } else if !cur.is_empty() {
                    best = cur;
                }

                if completed {
                    break;
                }
                // If Windows WLAN AutoConfig throttles a repeated WlanScan, scan_complete won't fire;
                // exit promptly once we already have a populated neighbor list.
                let elapsed = started.elapsed().as_millis() as u64;
                if best.len() >= 2 && ((best.len() > initial_len && elapsed >= 650) || elapsed >= 850) {
                    break;
                }
            }
        }

        drop(notif_guard);
        drop(waiter);

        let final_list = read_wlan_networks_on_handle(client.raw(), &iface_guid);
        if !final_list.is_empty() {
            final_list
        } else {
            best
        }
    }
}

pub fn scan_wifi_networks_wait(timeout_ms: u64) -> Vec<WifiNetwork> {
    scan_wifi_networks_progressive(timeout_ms, |_| {})
}

/// Connect to a saved Wi-Fi profile natively via `WlanConnect`.
pub fn connect_wifi_profile(profile_name: &str) -> bool {
    if profile_name.is_empty() {
        return false;
    }
    let Some(client) = WlanHandleGuard::open() else {
        return false;
    };
    let Some((iface_guid, _)) = first_wlan_interface(client.raw()) else {
        return false;
    };
    unsafe {
        let wide: Vec<u16> = profile_name.encode_utf16().chain(Some(0)).collect();
        let params = WLAN_CONNECTION_PARAMETERS {
            wlanConnectionMode: wlan_connection_mode_profile,
            strProfile: PCWSTR(wide.as_ptr()),
            pDot11Ssid: std::ptr::null_mut(),
            pDesiredBssidList: std::ptr::null_mut(),
            dot11BssType: DOT11_BSS_TYPE(3), // dot11_BSS_type_any
            dwFlags: 0,
        };
        WlanConnect(client.raw(), &iface_guid, &params, None) == 0
    }
}

pub fn disconnect_wifi() -> bool {
    let Some(client) = WlanHandleGuard::open() else {
        return false;
    };
    let Some((iface_guid, _)) = first_wlan_interface(client.raw()) else {
        return false;
    };
    unsafe { WlanDisconnect(client.raw(), &iface_guid, None) == 0 }
}

// ---- Radios (Wi-Fi / Bluetooth) & Paired Bluetooth Device Enumeration (Classic + BLE)

fn find_radio(kind: RadioKind) -> Option<Radio> {
    let _ = Radio::RequestAccessAsync().and_then(|o| o.get());
    Radio::GetRadiosAsync()
        .and_then(|o| o.get())
        .ok()?
        .into_iter()
        .find(|r| r.Kind().is_ok_and(|k| k == kind))
}

fn read_radio_on(kind: RadioKind) -> Option<bool> {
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

fn classify_bt_device(name: &str, id: &str) -> BtCategory {
    let n = name.to_ascii_lowercase();
    let i = id.to_ascii_lowercase();
    if n.contains("mouse") || n.contains("aim") || n.contains("harpe") || n.contains("viper") || n.contains("logi") || n.contains("鼠标") {
        BtCategory::Mouse
    } else if n.contains("keyboard") || n.contains("kbd") || n.contains("aula") || n.contains("keychron") || n.contains("键盘") {
        BtCategory::Keyboard
    } else if n.contains("phone") || n.contains("iphone") || n.contains("galaxy") || n.contains("pixel") || n.contains("xiaomi") || n.contains("手机") {
        BtCategory::Phone
    } else if n.contains("tws")
        || n.contains("buds")
        || n.contains("pods")
        || n.contains("airpod")
        || n.contains("head")
        || n.contains("ear")
        || n.contains("space travel")
        || n.contains("audio")
        || n.contains("speaker")
        || n.contains("耳机")
        || n.contains("音箱")
        || i.contains("bth#")
    {
        BtCategory::Audio
    } else {
        BtCategory::Other
    }
}

fn extract_bt_mac_hex(s: &str) -> Option<String> {
    let lower = s.to_ascii_lowercase();
    // Match `dev_f17cb14bab40` or 12 consecutive hex digits (e.g. `f1:7c:b1:4b:ab:40` stripped)
    if let Some((_, rest)) = lower.split_once("dev_") {
        let hex: String = rest.chars().take_while(|c| c.is_ascii_hexdigit()).take(12).collect();
        if hex.len() == 12 {
            return Some(hex);
        }
    }
    // Match colon-separated MAC like `f1:7c:b1:4b:ab:40` in WinRT DeviceInformation.Id
    // Use the LAST match because WinRT IDs embed `<adapter_mac>-<device_mac>`.
    let bytes = lower.as_bytes();
    for i in (0..bytes.len().saturating_sub(16)).rev() {
        if bytes[i + 2] == b':'
            && bytes[i + 5] == b':'
            && bytes[i + 8] == b':'
            && bytes[i + 11] == b':'
            && bytes[i + 14] == b':'
        {
            let window = &bytes[i..i + 17];
            let mut hex = String::with_capacity(12);
            let mut all_hex = true;
            for (idx, &b) in window.iter().enumerate() {
                if idx == 2 || idx == 5 || idx == 8 || idx == 11 || idx == 14 {
                    continue;
                }
                if b.is_ascii_hexdigit() {
                    hex.push(b as char);
                } else {
                    all_hex = false;
                    break;
                }
            }
            if all_hex && hex.len() == 12 {
                return Some(hex);
            }
        }
    }
    None
}

/// Fast (<3ms) native `cfgmgr32` lookup of Windows PnP Bluetooth battery property
/// `{104EA319-6EE2-4701-BD47-8DDBF425BBE5} 2` across both `BTHLE` (mice/keyboards)
/// and `BTHENUM` (Classic HFP earbuds/headsets), keyed by `ContainerId` and 12-hex MAC.
fn read_bluetooth_battery_maps() -> (HashMap<GUID, u8>, HashMap<String, u8>) {
    use windows::Win32::Devices::DeviceAndDriverInstallation::{
        CM_Get_DevNode_PropertyW, CM_Get_Device_ID_ListW, CM_Get_Device_ID_List_SizeW, CM_Locate_DevNodeW,
        CM_GETIDLIST_FILTER_ENUMERATOR, CM_LOCATE_DEVNODE_PHANTOM, CR_SUCCESS,
    };
    use windows::Win32::Devices::Properties::{DEVPROPKEY, DEVPROPTYPE};

    const DEVPKEY_BT_BATTERY: DEVPROPKEY = DEVPROPKEY {
        fmtid: GUID::from_u128(0x104EA319_6EE2_4701_BD47_8DDBF425BBE5),
        pid: 2,
    };
    const DEVPKEY_CONTAINER_ID: DEVPROPKEY = DEVPROPKEY {
        fmtid: GUID::from_u128(0x8C7ED206_3F8A_4827_B3AB_AE9E1FAEFC6C),
        pid: 2,
    };

    let mut by_container = HashMap::<GUID, u8>::new();
    let mut by_mac = HashMap::<String, u8>::new();

    for enumerator in [w!("BTHLE"), w!("BTHENUM")] {
        unsafe {
            let mut len = 0u32;
            if CM_Get_Device_ID_List_SizeW(&mut len, enumerator, CM_GETIDLIST_FILTER_ENUMERATOR) != CR_SUCCESS
                || !(2..=MAX_CM_ID_LIST_CHARS).contains(&len)
            {
                continue;
            }
            let mut buf = vec![0u16; len as usize];
            if CM_Get_Device_ID_ListW(enumerator, &mut buf, CM_GETIDLIST_FILTER_ENUMERATOR) != CR_SUCCESS {
                continue;
            }
            for id_slice in iter_multi_sz_nul_terminated(&buf) {
                let mut devinst = 0u32;
                if CM_Locate_DevNodeW(&mut devinst, PCWSTR(id_slice.as_ptr()), CM_LOCATE_DEVNODE_PHANTOM) != CR_SUCCESS
                {
                    continue;
                }
                let mut prop_ty = DEVPROPTYPE(0);
                let mut bat_buf = [0u8; 4];
                let mut bat_sz = bat_buf.len() as u32;
                if CM_Get_DevNode_PropertyW(
                    devinst,
                    &DEVPKEY_BT_BATTERY,
                    &mut prop_ty,
                    Some(bat_buf.as_mut_ptr()),
                    &mut bat_sz,
                    0,
                ) != CR_SUCCESS
                    || bat_sz == 0
                {
                    continue;
                }
                let pct = bat_buf[0];
                if pct > 100 {
                    continue;
                }

                let mut cid_ty = DEVPROPTYPE(0);
                let mut cid = GUID::zeroed();
                let mut cid_sz = std::mem::size_of::<GUID>() as u32;
                if CM_Get_DevNode_PropertyW(
                    devinst,
                    &DEVPKEY_CONTAINER_ID,
                    &mut cid_ty,
                    Some((&mut cid as *mut GUID).cast::<u8>()),
                    &mut cid_sz,
                    0,
                ) == CR_SUCCESS
                    && cid_sz as usize == std::mem::size_of::<GUID>()
                    && cid != GUID::zeroed()
                {
                    by_container.insert(cid, pct);
                }

                let id_str = String::from_utf16_lossy(&id_slice[..id_slice.len().saturating_sub(1)]);
                if let Some(mac) = extract_bt_mac_hex(&id_str) {
                    by_mac.insert(mac, pct);
                }
            }
        }
    }
    (by_container, by_mac)
}

/// Enumerate all paired Classic Bluetooth & BLE devices in milliseconds via WinRT
/// `BluetoothDevice` + `BluetoothLEDevice` paired selectors (avoids 30s active AEP discovery stalls),
/// enriched with live Windows PnP Bluetooth battery percentages.
pub fn list_bluetooth_devices() -> Vec<BtDevice> {
    use std::collections::HashSet;
    use windows::core::Interface;
    use windows::Devices::Bluetooth::{BluetoothDevice, BluetoothLEDevice};

    let (bat_by_container, bat_by_mac) = read_bluetooth_battery_maps();
    let mut out = Vec::new();
    let mut seen = HashSet::<String>::new();
    let Ok(props) = IIterable::<HSTRING>::try_from(vec![
        HSTRING::from("System.Devices.Aep.IsConnected"),
        HSTRING::from("System.Devices.ContainerId"),
    ]) else {
        return out;
    };
    let conn_key = HSTRING::from("System.Devices.Aep.IsConnected");
    let cid_key = HSTRING::from("System.Devices.ContainerId");

    let selectors = [
        BluetoothDevice::GetDeviceSelectorFromPairingState(true).ok(),
        BluetoothLEDevice::GetDeviceSelectorFromPairingState(true).ok(),
    ];

    for sel in selectors.into_iter().flatten() {
        let Ok(op) = DeviceInformation::FindAllAsyncAqsFilterAndAdditionalProperties(&sel, &props) else {
            continue;
        };
        let Ok(coll) = op.get() else {
            continue;
        };
        for dev in coll {
            let Ok(name) = dev.Name().map(|s| s.to_string()) else { continue };
            let name = name.trim().to_string();
            if name.is_empty() || !seen.insert(name.to_ascii_lowercase()) {
                continue;
            }
            let id = dev.Id().map(|s| s.to_string()).unwrap_or_default();
            let connected = dev
                .Properties()
                .ok()
                .and_then(|p| p.Lookup(&conn_key).ok())
                .and_then(|v| {
                    v.cast::<windows::Foundation::IReference<bool>>()
                        .ok()
                        .and_then(|r| r.Value().ok())
                })
                .unwrap_or(false);
            let container_id = dev
                .Properties()
                .ok()
                .and_then(|p| p.Lookup(&cid_key).ok())
                .and_then(|v| {
                    v.cast::<windows::Foundation::IReference<GUID>>()
                        .ok()
                        .and_then(|r| r.Value().ok())
                });
            let battery_pct = container_id
                .and_then(|cid| bat_by_container.get(&cid).copied())
                .or_else(|| extract_bt_mac_hex(&id).and_then(|mac| bat_by_mac.get(&mac).copied()));
            let category = classify_bt_device(&name, &id);
            out.push(BtDevice {
                name,
                connected,
                battery_pct,
                category,
            });
        }
    }
    out.sort_by(|a, b| b.connected.cmp(&a.connected).then_with(|| a.name.cmp(&b.name)));
    out
}

// ---- Brightness (COM-initialized WMI + LCD IOCTL + ordered coalescing writer)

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

fn variant_to_u8_pct(v: &VARIANT) -> Option<u8> {
    const VT_UI1: u16 = 17;
    unsafe {
        let raw = &v.as_raw().Anonymous.Anonymous;
        if raw.vt == VT_UI1 {
            return Some(raw.Anonymous.bVal.min(100));
        }
    }
    i32::try_from(v)
        .or_else(|_| u32::try_from(v).map(|x| x as i32))
        .or_else(|_| i16::try_from(v).map(i32::from))
        .or_else(|_| u16::try_from(v).map(i32::from))
        .ok()
        .map(|x| x.clamp(0, 100) as u8)
}

fn read_brightness_ioctl() -> Option<u8> {
    const IOCTL_VIDEO_QUERY_DISPLAY_BRIGHTNESS: u32 = 0x0023_0498;
    let mut buf = [0u8; 3];
    let mut returned = 0u32;
    unsafe {
        let h = CreateFileW(
            w!("\\\\.\\LCD"),
            GENERIC_READ.0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            None,
            OPEN_EXISTING,
            FILE_FLAGS_AND_ATTRIBUTES(0),
            None,
        )
        .ok()?;
        let ok = DeviceIoControl(
            h,
            IOCTL_VIDEO_QUERY_DISPLAY_BRIGHTNESS,
            None,
            0,
            Some(buf.as_mut_ptr().cast()),
            buf.len() as u32,
            Some(&mut returned),
            None,
        )
        .is_ok();
        let _ = CloseHandle(h);
        if !ok || returned < 3 {
            return None;
        }
    }
    let policy = buf[0];
    let pct = match policy {
        1 => buf[1],
        2 => buf[2],
        _ => {
            let mut ps = SYSTEM_POWER_STATUS::default();
            if unsafe { GetSystemPowerStatus(&mut ps) }.is_ok() && ps.ACLineStatus == 0 {
                buf[2]
            } else {
                buf[1]
            }
        }
    };
    Some(pct.min(100))
}

pub fn read_brightness() -> Option<u8> {
    if let Some(pct) = read_brightness_ioctl() {
        return Some(pct);
    }
    let svc = connect_wmi()?;
    let obj = wmi_first(&svc, "SELECT CurrentBrightness FROM WmiMonitorBrightness")?;
    unsafe {
        let mut v = VARIANT::default();
        obj.Get(w!("CurrentBrightness"), 0, &mut v, None, None).ok()?;
        variant_to_u8_pct(&v)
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

fn set_brightness_wmi_on_svc(svc: &IWbemServices, pct: u8) -> bool {
    let Some(inst) = wmi_first(svc, "SELECT * FROM WmiMonitorBrightnessMethods") else {
        return false;
    };
    unsafe {
        let mut path = VARIANT::default();
        if inst.Get(w!("__PATH"), 0, &mut path, None, None).is_err() {
            return false;
        }
        let Ok(path) = BSTR::try_from(&path) else {
            return false;
        };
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
            return false;
        }
        let Some(class) = class else {
            return false;
        };
        let mut sig = None;
        if class
            .GetMethod(w!("WmiSetBrightness"), 0, &mut sig, std::ptr::null_mut())
            .is_err()
        {
            return false;
        }
        let Some(sig) = sig else {
            return false;
        };
        let Ok(params) = sig.SpawnInstance(0) else {
            return false;
        };
        let _ = params.Put(w!("Timeout"), 0, &VARIANT::from(0u32), 0);
        let _ = params.Put(w!("Brightness"), 0, &VARIANT::from(pct.min(100)), 0);
        svc.ExecMethod(
            &path,
            &BSTR::from("WmiSetBrightness"),
            WBEM_GENERIC_FLAG_TYPE(0),
            None,
            &params,
            None,
            None,
        )
        .is_ok()
    }
}

/// Synchronously apply display brightness (ensures COM is initialized for WMI on any thread).
#[cfg(test)]
fn set_brightness(pct: u8) -> bool {
    if set_brightness_ioctl(pct) {
        return true;
    }
    let _com = ComGuard::init_mta();
    connect_wmi().is_some_and(|svc| set_brightness_wmi_on_svc(&svc, pct))
}

struct BrightnessQueue {
    pair: (Mutex<Option<u8>>, Condvar),
}

static BRIGHTNESS_GEN: AtomicU64 = AtomicU64::new(0);

static BRIGHTNESS_WORKER: LazyLock<Arc<BrightnessQueue>> = LazyLock::new(|| {
    let q = Arc::new(BrightnessQueue {
        pair: (Mutex::new(None), Condvar::new()),
    });
    let worker_q = q.clone();
    let _ = std::thread::Builder::new()
        .name("winbar-brightness".into())
        .spawn(move || {
            let _com = ComGuard::init_mta();
            let mut cached_svc: Option<IWbemServices> = None;
            loop {
                let pct = {
                    let (lock, cvar) = &worker_q.pair;
                    let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
                    loop {
                        if let Some(pct) = g.take() {
                            break pct;
                        }
                        g = cvar.wait(g).unwrap_or_else(|e| e.into_inner());
                    }
                };
                if !set_brightness_ioctl(pct) {
                    let ok = cached_svc
                        .as_ref()
                        .is_some_and(|svc| set_brightness_wmi_on_svc(svc, pct));
                    if !ok {
                        cached_svc = connect_wmi();
                        if let Some(ref svc) = cached_svc {
                            let _ = set_brightness_wmi_on_svc(svc, pct);
                        }
                    }
                }
            }
        });
    q
});

/// Coalescing, ordered, non-blocking brightness setter (always applies the latest value on a COM-initialized worker).
pub fn enqueue_brightness(pct: u8) {
    BRIGHTNESS_GEN.fetch_add(1, Ordering::AcqRel);
    let (lock, cvar) = &BRIGHTNESS_WORKER.pair;
    if let Ok(mut g) = lock.lock() {
        *g = Some(pct.min(100));
        cvar.notify_one();
    }
}

// ---- Power mode (Better Battery vs Balanced overlay via powrprof)

const GUID_BETTER_BATTERY: GUID = GUID::from_u128(0x961cc777_2547_4f9d_8174_7d86181b8a7a);
const GUID_BALANCED: GUID = GUID::from_u128(0x00000000_0000_0000_0000_000000000000);

type GetOverlayFn = unsafe extern "system" fn(*mut GUID) -> u32;
type SetOverlayFn = unsafe extern "system" fn(*const GUID) -> u32;

static POWRPROF_FNS: LazyLock<(Option<GetOverlayFn>, Option<SetOverlayFn>)> = LazyLock::new(|| unsafe {
    let Ok(lib) = LoadLibraryExW(w!("powrprof.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) else {
        return (None, None);
    };
    let get_fn = GetProcAddress(lib, PCSTR(c"PowerGetEffectiveOverlayScheme".as_ptr().cast()))
        .map(|fp| std::mem::transmute::<_, GetOverlayFn>(fp));
    let set_fn = GetProcAddress(lib, PCSTR(c"PowerSetActiveOverlayScheme".as_ptr().cast()))
        .map(|fp| std::mem::transmute::<_, SetOverlayFn>(fp));
    if get_fn.is_none() && set_fn.is_none() {
        let _ = FreeLibrary(lib);
    }
    (get_fn, set_fn)
});

fn read_power_saver() -> bool {
    let Some(get_fn) = POWRPROF_FNS.0 else {
        return false;
    };
    unsafe {
        let mut g = GUID::zeroed();
        get_fn(&mut g) == 0 && g == GUID_BETTER_BATTERY
    }
}

pub fn set_power_saver(on: bool) {
    let Some(set_fn) = POWRPROF_FNS.1 else {
        return;
    };
    unsafe {
        let g = if on { GUID_BETTER_BATTERY } else { GUID_BALANCED };
        let _ = set_fn(&g);
    }
}

// ---- Windows Dark Theme

const THEME_KEY: windows::core::PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize");

fn read_dark_mode() -> bool {
    unsafe {
        let mut hk = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, THEME_KEY, 0, KEY_READ, &mut hk).is_err() {
            return false;
        }
        let mut val = 1u32;
        let mut reg_ty = REG_VALUE_TYPE(0);
        let mut size = std::mem::size_of::<u32>() as u32;
        let ok = RegQueryValueExW(
            hk,
            w!("AppsUseLightTheme"),
            None,
            Some(&mut reg_ty),
            Some(&mut val as *mut u32 as *mut u8),
            Some(&mut size),
        )
        .is_ok();
        let _ = RegCloseKey(hk);
        ok && reg_ty == REG_DWORD && size == std::mem::size_of::<u32>() as u32 && val == 0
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

static FULL_REFRESH_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

struct FullRefreshGuard;

impl Drop for FullRefreshGuard {
    fn drop(&mut self) {
        FULL_REFRESH_IN_FLIGHT.store(false, Ordering::Release);
    }
}

fn try_begin_full_refresh() -> Option<FullRefreshGuard> {
    FULL_REFRESH_IN_FLIGHT
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .ok()
        .map(|_| FullRefreshGuard)
}

/// Spawn an async worker refresh for slow WMI/Radio queries so the UI thread never stalls.
/// Preserves any user-modified brightness changed while this refresh was in flight.
/// Coalesces overlapping requests so slow WMI/WinRT queries cannot pile up unbounded threads.
pub fn spawn_full_refresh(slot: Arc<Mutex<SysState>>) {
    let Some(guard) = try_begin_full_refresh() else {
        return;
    };
    let start_b_gen = BRIGHTNESS_GEN.load(Ordering::Acquire);
    let _ = std::thread::Builder::new()
        .name("winbar-sys-refresh".into())
        .spawn(move || {
            let _guard = guard;
            let _com = ComGuard::init_mta();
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
                if BRIGHTNESS_GEN.load(Ordering::Acquire) == start_b_gen && brightness.is_some() {
                    s.brightness = brightness;
                }
                s.power_saver = power_saver;
                s.dark_mode = dark_mode;
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn com_hr_needs_uninit_matches_win32_com_contract() {
        use windows::Win32::Foundation::{E_FAIL, E_OUTOFMEMORY, RPC_E_CHANGED_MODE, S_FALSE, S_OK};
        assert!(com_hr_needs_uninit(S_OK), "S_OK must pair with CoUninitialize");
        assert!(com_hr_needs_uninit(S_FALSE), "S_FALSE increments COM refcount and must pair with CoUninitialize");
        assert!(
            !com_hr_needs_uninit(RPC_E_CHANGED_MODE),
            "RPC_E_CHANGED_MODE did not increment COM refcount and must NOT call CoUninitialize"
        );
        assert!(!com_hr_needs_uninit(E_OUTOFMEMORY));
        assert!(!com_hr_needs_uninit(E_FAIL));
    }

    #[test]
    fn full_refresh_guard_coalesces_overlapping_workers() {
        let g = try_begin_full_refresh().expect("first refresh should acquire");
        assert!(try_begin_full_refresh().is_none(), "overlapping refresh must be skipped");
        drop(g);
        let g2 = try_begin_full_refresh().expect("refresh should acquire after previous completes");
        drop(g2);
    }

    #[test]
    fn variant_to_u8_handles_wmi_vt_ui1_and_i32() {
        assert_eq!(variant_to_u8_pct(&VARIANT::from(54u8)), Some(54));
        assert_eq!(variant_to_u8_pct(&VARIANT::from(73i32)), Some(73));
        assert_eq!(variant_to_u8_pct(&VARIANT::from(100u32)), Some(100));
        assert_eq!(variant_to_u8_pct(&VARIANT::from(120i32)), Some(100));
    }

    #[test]
    fn bt_category_classifies_common_peripherals() {
        assert_eq!(classify_bt_device("Moondrop Space Travel", ""), BtCategory::Audio);
        assert_eq!(classify_bt_device("ROG HARPE ACE AIM LAB", ""), BtCategory::Mouse);
        assert_eq!(classify_bt_device("AULA-F87Pro 5.0", ""), BtCategory::Keyboard);
        assert_eq!(
            extract_bt_mac_hex(r"BTHLE\DEV_F17CB14BAB40\7&1489AB6A&0&F17CB14BAB40"),
            Some("f17cb14bab40".to_string())
        );
        assert_eq!(
            extract_bt_mac_hex("BluetoothLE#BluetoothLEa0:b1:c2:d3:e4:f5-f1:7c:b1:4b:ab:40"),
            Some("f17cb14bab40".to_string())
        );
        // Must never panic on multibyte UTF-8 characters adjacent to colons or dev_
        assert_eq!(extract_bt_mac_hex("蓝牙:耳机:测试:中文:设备:名称"), None);
        assert_eq!(extract_bt_mac_hex("蓝牙_DEV_中文🚀耳机"), None);
        assert_eq!(extract_bt_mac_hex("蓝牙_dev_a1b2c3"), None);
        assert_eq!(
            extract_bt_mac_hex("蓝牙🚀_DEV_F17CB14BAB40Extra99_耳机"),
            Some("f17cb14bab40".to_string())
        );
        assert_eq!(
            extract_bt_mac_hex("蓝牙-f1:7c:b1:4b:ab:40-耳机"),
            Some("f17cb14bab40".to_string())
        );
    }

    #[test]
    fn multi_sz_parser_enforces_nul_termination_and_skips_unterminated_tail() {
        let valid: Vec<u16> = [b'A' as u16, b'1' as u16, 0, b'B' as u16, 0, 0].to_vec();
        let items: Vec<&[u16]> = iter_multi_sz_nul_terminated(&valid).collect();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0], &[b'A' as u16, b'1' as u16, 0]);
        assert_eq!(items[1], &[b'B' as u16, 0]);

        // Unterminated trailing entry has no trailing NUL and must NOT be yielded to PCWSTR FFI
        let unterminated: Vec<u16> = [b'A' as u16, 0, b'X' as u16, b'Y' as u16].to_vec();
        let items2: Vec<&[u16]> = iter_multi_sz_nul_terminated(&unterminated).collect();
        assert_eq!(items2.len(), 1);
        assert_eq!(items2[0], &[b'A' as u16, 0]);

        assert_eq!(iter_multi_sz_nul_terminated(&[]).count(), 0);
        assert_eq!(iter_multi_sz_nul_terminated(&[0]).count(), 0);
    }

    #[test]
    #[ignore = "touches live monitor brightness (+1% then restores)"]
    fn live_hardware_brightness_wifi_bt_roundtrip() {
        let _com = ComGuard::init_mta();
        let orig = read_brightness().expect("read_brightness returned None");
        let probe = if orig >= 95 { orig - 1 } else { orig + 1 };
        let ok1 = set_brightness(probe);
        std::thread::sleep(std::time::Duration::from_millis(120));
        let after = read_brightness();
        let ok2 = set_brightness(orig);
        std::thread::sleep(std::time::Duration::from_millis(120));
        let restored = read_brightness();
        let t0 = std::time::Instant::now();
        let wifi_fast = scan_wifi_networks(false);
        let fast_ms = t0.elapsed().as_millis();
        let t1 = std::time::Instant::now();
        let wifi_wait = scan_wifi_networks_wait(2500);
        let wait_ms = t1.elapsed().as_millis();
        let bt = list_bluetooth_devices();
        println!("orig={orig} probe={probe} ok1={ok1} after={after:?} ok2={ok2} restored={restored:?}");
        println!("wifi_fast ({fast_ms}ms, {} nets)={wifi_fast:?}", wifi_fast.len());
        println!("wifi_wait ({wait_ms}ms, {} nets)={wifi_wait:?}", wifi_wait.len());
        println!("bt={bt:?}");
        assert!(ok1, "set_brightness(probe) failed");
        assert_eq!(after, Some(probe), "brightness did not apply to hardware");
        assert!(ok2, "set_brightness(orig) restore failed");
        assert_eq!(restored, Some(orig), "brightness did not restore");
    }
}
