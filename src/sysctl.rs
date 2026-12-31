//! Real Windows 11 system telemetry & controls: Core Audio volume, WMI/IOCTL/DDC brightness,
//! Wi-Fi/Bluetooth status, toggles, live Wi-Fi network scanning/connect (`wlanapi.dll`),
//! paired Classic + BLE Bluetooth enumeration (WinRT `DeviceInformation`), power saver, and dark mode.

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex};

use windows::core::{w, BSTR, GUID, HSTRING, PCSTR, PCWSTR};
use windows::Devices::Enumeration::DeviceInformation;
use windows::Devices::Radios::{Radio, RadioKind, RadioState};
use windows::Networking::Connectivity::{NetworkConnectivityLevel, NetworkInformation};
use windows::Win32::Foundation::{CloseHandle, DEVPROPKEY, GENERIC_READ, GENERIC_WRITE, HANDLE, LPARAM, WPARAM};
use windows::Win32::System::Variant::VARIANT;
use windows_collections::IIterable;
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::{eMultimedia, eRender, IMMDeviceEnumerator, MMDeviceEnumerator};
use windows::Win32::NetworkManagement::WiFi::{
    wlan_connection_mode_profile, wlan_interface_state_connected, wlan_notification_acm_scan_complete,
    wlan_notification_acm_scan_fail, WlanCloseHandle, WlanConnect, WlanDisconnect, WlanEnumInterfaces, WlanFreeMemory,
    WlanGetAvailableNetworkList, WlanOpenHandle, WlanRegisterNotification, WlanScan, DOT11_BSS_TYPE,
    L2_NOTIFICATION_DATA, WLAN_AVAILABLE_NETWORK, WLAN_AVAILABLE_NETWORK_CONNECTED,
    WLAN_AVAILABLE_NETWORK_HAS_PROFILE, WLAN_AVAILABLE_NETWORK_LIST, WLAN_CONNECTION_PARAMETERS,
    WLAN_INTERFACE_INFO, WLAN_INTERFACE_INFO_LIST, WLAN_NOTIFICATION_SOURCE_ACM, WLAN_NOTIFICATION_SOURCE_NONE,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoSetProxyBlanket, CoUninitialize, CLSCTX_ALL, CLSCTX_INPROC_SERVER,
    COINIT_MULTITHREADED, EOAC_NONE, RPC_C_AUTHN_LEVEL_CALL, RPC_C_IMP_LEVEL_IMPERSONATE,
};
use windows::Win32::System::IO::DeviceIoControl;
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32};
use windows::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
use windows::Win32::System::Registry::{
    RegCloseKey, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE,
    REG_DWORD,
};
use windows::Win32::System::Wmi::{
    IWbemClassObject, IWbemLocator, IWbemServices, WbemLocator, WBEM_FLAG_FORWARD_ONLY,
    WBEM_FLAG_RETURN_IMMEDIATELY, WBEM_GENERIC_FLAG_TYPE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    SendMessageTimeoutW, HWND_BROADCAST, SMTO_ABORTIFHUNG, WM_SETTINGCHANGE,
};

const WMI_NEXT_TIMEOUT_MS: i32 = 3_000;

static WIFI_GEN: AtomicU64 = AtomicU64::new(0);
static BT_GEN: AtomicU64 = AtomicU64::new(0);
static POWER_SAVER_GEN: AtomicU64 = AtomicU64::new(0);
static DARK_MODE_GEN: AtomicU64 = AtomicU64::new(0);
static REFRESH_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

struct ComMtaGuard(bool);

impl ComMtaGuard {
    fn init() -> Self {
        let ok = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() };
        Self(ok)
    }
}

impl Drop for ComMtaGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

struct FlagResetGuard(&'static AtomicBool);

impl Drop for FlagResetGuard {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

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

// ---- Network (WinRT + Native WLAN API)

pub fn read_wifi_connection() -> (bool, String) {
    let Ok(profile) = NetworkInformation::GetInternetConnectionProfile() else {
        return (false, "未连接".to_string());
    };
    let level = profile.GetNetworkConnectivityLevel().ok();
    let connected = matches!(
        level,
        Some(NetworkConnectivityLevel::InternetAccess | NetworkConnectivityLevel::LocalAccess)
    );
    let is_wlan = profile.IsWlanConnectionProfile().unwrap_or(false);
    let name = profile
        .ProfileName()
        .map(|s| s.to_string())
        .unwrap_or_else(|_| if is_wlan { "Wi-Fi".to_string() } else { "以太网".to_string() });
    if !is_wlan {
        return (false, if connected { name } else { "未连接".to_string() });
    }
    (connected, name)
}

fn first_wlan_interface(client: HANDLE) -> Option<(GUID, bool)> {
    unsafe {
        let mut list_ptr: *mut WLAN_INTERFACE_INFO_LIST = std::ptr::null_mut();
        if WlanEnumInterfaces(client, None, &mut list_ptr) != 0 || list_ptr.is_null() {
            return None;
        }
        let count = (*list_ptr).dwNumberOfItems as usize;
        let out = if count > 0 {
            let base = std::ptr::addr_of!((*list_ptr).InterfaceInfo) as *const WLAN_INTERFACE_INFO;
            let ifaces = std::slice::from_raw_parts(base, count);
            let chosen = ifaces
                .iter()
                .find(|i| i.isState == wlan_interface_state_connected)
                .unwrap_or(&ifaces[0]);
            Some((chosen.InterfaceGuid, chosen.isState == wlan_interface_state_connected))
        } else {
            None
        };
        WlanFreeMemory(list_ptr as *const c_void);
        out
    }
}

unsafe fn read_wlan_networks_on_handle(client: HANDLE, iface_guid: &GUID) -> Vec<WifiNetwork> {
    let mut net_ptr: *mut WLAN_AVAILABLE_NETWORK_LIST = std::ptr::null_mut();
    let rc = WlanGetAvailableNetworkList(client, iface_guid, 0, None, &mut net_ptr);
    let mut by_ssid: HashMap<String, WifiNetwork> = HashMap::new();
    if rc == 0 && !net_ptr.is_null() {
        let count = (*net_ptr).dwNumberOfItems as usize;
        // Derive slice from field raw pointer (preserving full allocation provenance beyond [T; 1]).
        let first_ptr = std::ptr::addr_of!((*net_ptr).Network) as *const WLAN_AVAILABLE_NETWORK;
        let slice = std::slice::from_raw_parts(first_ptr, count);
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
        WlanFreeMemory(net_ptr as *const c_void);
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
    unsafe {
        let mut neg_ver = 0u32;
        let mut client = HANDLE::default();
        if WlanOpenHandle(2, None, &mut neg_ver, &mut client) != 0 {
            return Vec::new();
        }
        let Some((iface_guid, _)) = first_wlan_interface(client) else {
            let _ = WlanCloseHandle(client, None);
            return Vec::new();
        };
        if trigger_scan {
            let _ = WlanScan(client, &iface_guid, None, None, None);
        }
        let list = read_wlan_networks_on_handle(client, &iface_guid);
        let _ = WlanCloseHandle(client, None);
        list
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
    }

    struct WlanScanGuard {
        client: HANDLE,
        reg_ok: bool,
        waiter: Option<Arc<(Mutex<bool>, Condvar)>>,
    }

    impl Drop for WlanScanGuard {
        fn drop(&mut self) {
            unsafe {
                let mut safe_to_drop_waiter = true;
                if self.reg_ok {
                    let rc = WlanRegisterNotification(
                        self.client,
                        WLAN_NOTIFICATION_SOURCE_NONE,
                        true,
                        None,
                        None,
                        None,
                        None,
                    );
                    if rc != 0 {
                        // Never free the callback context if Windows refused to unregister.
                        safe_to_drop_waiter = false;
                    }
                }
                let _ = WlanCloseHandle(self.client, None);
                if let Some(w) = self.waiter.take() {
                    if !safe_to_drop_waiter {
                        std::mem::forget(w);
                    }
                }
            }
        }
    }

    unsafe {
        let mut neg_ver = 0u32;
        let mut client = HANDLE::default();
        if WlanOpenHandle(2, None, &mut neg_ver, &mut client) != 0 {
            return Vec::new();
        }
        let waiter = Arc::new((Mutex::new(false), Condvar::new()));
        let mut guard = WlanScanGuard {
            client,
            reg_ok: false,
            waiter: Some(waiter.clone()),
        };
        let Some((iface_guid, _)) = first_wlan_interface(guard.client) else {
            return Vec::new();
        };

        let mut best = read_wlan_networks_on_handle(guard.client, &iface_guid);
        let initial_len = best.len();
        if !best.is_empty() {
            on_update(best.clone());
        }

        let ctx_ptr = Arc::as_ptr(&waiter) as *const c_void;
        guard.reg_ok = WlanRegisterNotification(
            guard.client,
            WLAN_NOTIFICATION_SOURCE_ACM,
            true,
            Some(on_wlan_notif),
            Some(ctx_ptr),
            None,
            None,
        ) == 0;

        let scan_ok = WlanScan(guard.client, &iface_guid, None, None, None) == 0;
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
                if guard.reg_ok {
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

                let cur = read_wlan_networks_on_handle(guard.client, &iface_guid);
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
                let elapsed = started.elapsed().as_millis() as u64;
                if best.len() >= 2 && ((best.len() > initial_len && elapsed >= 650) || elapsed >= 850) {
                    break;
                }
            }
        }

        let final_list = read_wlan_networks_on_handle(guard.client, &iface_guid);
        drop(guard);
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
    unsafe {
        let mut neg_ver = 0u32;
        let mut client = HANDLE::default();
        if WlanOpenHandle(2, None, &mut neg_ver, &mut client) != 0 {
            return false;
        }
        let ok = if let Some((iface_guid, _)) = first_wlan_interface(client) {
            let wide: Vec<u16> = profile_name.encode_utf16().chain(Some(0)).collect();
            let params = WLAN_CONNECTION_PARAMETERS {
                wlanConnectionMode: wlan_connection_mode_profile,
                strProfile: PCWSTR(wide.as_ptr()),
                pDot11Ssid: std::ptr::null_mut(),
                pDesiredBssidList: std::ptr::null_mut(),
                dot11BssType: DOT11_BSS_TYPE(3), // dot11_BSS_type_any
                dwFlags: 0,
            };
            WlanConnect(client, &iface_guid, &params, None) == 0
        } else {
            false
        };
        let _ = WlanCloseHandle(client, None);
        ok
    }
}

pub fn disconnect_wifi() -> bool {
    unsafe {
        let mut neg_ver = 0u32;
        let mut client = HANDLE::default();
        if WlanOpenHandle(2, None, &mut neg_ver, &mut client) != 0 {
            return false;
        }
        let ok = if let Some((iface_guid, _)) = first_wlan_interface(client) {
            WlanDisconnect(client, &iface_guid, None) == 0
        } else {
            false
        };
        let _ = WlanCloseHandle(client, None);
        ok
    }
}

// ---- Radios (Wi-Fi / Bluetooth) & Paired Bluetooth Device Enumeration (Classic + BLE)

fn find_radio(kind: RadioKind) -> Option<Radio> {
    let _ = Radio::RequestAccessAsync().and_then(|o| o.join());
    Radio::GetRadiosAsync()
        .and_then(|o| o.join())
        .ok()?
        .into_iter()
        .find(|r| r.Kind().is_ok_and(|k| k == kind))
}

pub fn read_radio_on(kind: RadioKind) -> Option<bool> {
    let r = find_radio(kind)?;
    Some(r.State().ok() == Some(RadioState::On))
}

pub fn set_radio_on(kind: RadioKind, on: bool) {
    match kind {
        RadioKind::WiFi => {
            WIFI_GEN.fetch_add(1, Ordering::AcqRel);
        }
        RadioKind::Bluetooth => {
            BT_GEN.fetch_add(1, Ordering::AcqRel);
        }
        _ => {}
    }
    let _com = ComMtaGuard::init();
    if let Some(r) = find_radio(kind) {
        let _ = r
            .SetStateAsync(if on { RadioState::On } else { RadioState::Off })
            .and_then(|o| o.join());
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
    if let Some(pos) = lower.find("dev_") {
        let rest = &lower[pos + 4..];
        let hex: String = rest.chars().take_while(|c| c.is_ascii_hexdigit()).collect();
        if hex.len() >= 12 {
            return Some(hex[..12].to_string());
        }
    }
    // Match colon-separated MAC like `f1:7c:b1:4b:ab:40` purely on ASCII bytes (UTF-8 boundary safe).
    // Scan from the end because WinRT IDs embed `<adapter_mac>-<device_mac>`.
    let bytes = lower.as_bytes();
    if bytes.len() < 17 {
        return None;
    }
    for i in (0..=bytes.len() - 17).rev() {
        let w = &bytes[i..i + 17];
        if w[2] == b':' && w[5] == b':' && w[8] == b':' && w[11] == b':' && w[14] == b':' {
            let mut hex = String::with_capacity(12);
            let mut all_hex = true;
            for (idx, &b) in w.iter().enumerate() {
                if matches!(idx, 2 | 5 | 8 | 11 | 14) {
                    continue;
                }
                if !b.is_ascii_hexdigit() {
                    all_hex = false;
                    break;
                }
                hex.push(b as char);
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
    use windows::Win32::Devices::Properties::DEVPROPTYPE;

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
                || len < 2
            {
                continue;
            }
            let mut buf = vec![0u16; len as usize];
            if CM_Get_Device_ID_ListW(enumerator, &mut buf, CM_GETIDLIST_FILTER_ENUMERATOR) != CR_SUCCESS {
                continue;
            }
            let mut pos = 0usize;
            while pos < buf.len() && buf[pos] != 0 {
                let end = buf[pos..].iter().position(|&c| c == 0).map(|o| pos + o).unwrap_or(buf.len());
                let id_slice = &buf[pos..=end.min(buf.len() - 1)];
                pos = end + 1;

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
    use windows::core::Interface;
    use windows::Devices::Bluetooth::{BluetoothDevice, BluetoothLEDevice};

    let _com = ComMtaGuard::init();
    let (bat_by_container, bat_by_mac) = read_bluetooth_battery_maps();
    let mut out: Vec<BtDevice> = Vec::new();
    let mut idx_by_name = HashMap::<String, usize>::new();
    let props = IIterable::<HSTRING>::from(vec![
        HSTRING::from("System.Devices.Aep.IsConnected"),
        HSTRING::from("System.Devices.ContainerId"),
    ]);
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
        let Ok(coll) = op.join() else {
            continue;
        };
        for dev in coll {
            let Ok(name) = dev.Name().map(|s| s.to_string()) else { continue };
            let name = name.trim().to_string();
            if name.is_empty() {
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
            let key = name.to_ascii_lowercase();
            if let Some(&idx) = idx_by_name.get(&key) {
                // Merge dual-mode Classic + BLE entries so connected status & battery are never dropped
                out[idx].connected |= connected;
                if out[idx].battery_pct.is_none() {
                    out[idx].battery_pct = battery_pct;
                }
                continue;
            }
            let category = classify_bt_device(&name, &id);
            idx_by_name.insert(key, out.len());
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
        if en.Next(WMI_NEXT_TIMEOUT_MS, &mut objs, &mut n).is_ok() && n > 0 {
            objs[0].take()
        } else {
            None
        }
    }
}

fn variant_to_u8_pct(v: &VARIANT) -> Option<u8> {
    unsafe {
        let raw = &v.Anonymous.Anonymous;
        if raw.vt == windows::Win32::System::Variant::VT_UI1 {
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

pub fn read_brightness() -> Option<u8> {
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
        let mut bytes_returned = 0u32;
        let ok = DeviceIoControl(
            h,
            IOCTL_VIDEO_SET_DISPLAY_BRIGHTNESS,
            Some(buf.as_ptr().cast()),
            buf.len() as u32,
            None,
            0,
            Some(&mut bytes_returned),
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

/// Synchronously apply display brightness (test helper).
#[cfg(test)]
fn set_brightness(pct: u8) -> bool {
    if set_brightness_ioctl(pct) {
        return true;
    }
    let _com = ComMtaGuard::init();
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
    std::thread::spawn(move || {
        let _com = ComMtaGuard::init();
        let mut cached_svc = connect_wmi();
        loop {
            let pct = {
                let (lock, cvar) = &worker_q.pair;
                let mut g = lock.lock().unwrap_or_else(|e| e.into_inner());
                while g.is_none() {
                    g = cvar.wait(g).unwrap_or_else(|e| e.into_inner());
                }
                g.take().unwrap()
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

struct PowrprofApi {
    get: Option<GetOverlayFn>,
    set: Option<SetOverlayFn>,
}

fn powrprof_api() -> &'static PowrprofApi {
    static API: std::sync::OnceLock<PowrprofApi> = std::sync::OnceLock::new();
    API.get_or_init(|| unsafe {
        let Ok(lib) = LoadLibraryExW(w!("powrprof.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) else {
            return PowrprofApi { get: None, set: None };
        };
        let get = GetProcAddress(lib, PCSTR(b"PowerGetEffectiveOverlayScheme\0".as_ptr()))
            .map(|fp| std::mem::transmute::<unsafe extern "system" fn() -> isize, GetOverlayFn>(fp));
        let set = GetProcAddress(lib, PCSTR(b"PowerSetActiveOverlayScheme\0".as_ptr()))
            .map(|fp| std::mem::transmute::<unsafe extern "system" fn() -> isize, SetOverlayFn>(fp));
        PowrprofApi { get, set }
    })
}

pub fn read_power_saver() -> bool {
    let Some(get_fn) = powrprof_api().get else {
        return false;
    };
    let mut g = GUID::zeroed();
    unsafe { get_fn(&mut g) == 0 && g == GUID_BETTER_BATTERY }
}

pub fn set_power_saver(on: bool) {
    POWER_SAVER_GEN.fetch_add(1, Ordering::AcqRel);
    let Some(set_fn) = powrprof_api().set else { return };
    let g = if on { GUID_BETTER_BATTERY } else { GUID_BALANCED };
    unsafe {
        let _ = set_fn(&g);
    }
}

// ---- Windows Dark Theme

const THEME_KEY: windows::core::PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize");

pub fn read_dark_mode() -> bool {
    unsafe {
        let mut hk = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, THEME_KEY, Some(0), KEY_READ, &mut hk).is_err() {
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
    DARK_MODE_GEN.fetch_add(1, Ordering::AcqRel);
    unsafe {
        let mut hk = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, THEME_KEY, Some(0), KEY_SET_VALUE, &mut hk).is_err() {
            return;
        }
        let light: u32 = if dark { 0 } else { 1 };
        let bytes = light.to_le_bytes();
        let _ = RegSetValueExW(hk, w!("AppsUseLightTheme"), Some(0), REG_DWORD, Some(&bytes));
        let _ = RegSetValueExW(hk, w!("SystemUsesLightTheme"), Some(0), REG_DWORD, Some(&bytes));
        let _ = RegCloseKey(hk);
    }
    // Broadcast theme change off the UI thread so unresponsive top-level windows never stall GPUI.
    let _ = std::thread::Builder::new()
        .name("macdock-theme-bcast".into())
        .spawn(|| unsafe {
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
        });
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
/// Bounded to a single in-flight worker and preserves any user-modified toggles changed while in flight.
pub fn spawn_full_refresh(slot: Arc<Mutex<SysState>>) {
    if REFRESH_IN_FLIGHT
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    let start_b_gen = BRIGHTNESS_GEN.load(Ordering::Acquire);
    let start_wifi_gen = WIFI_GEN.load(Ordering::Acquire);
    let start_bt_gen = BT_GEN.load(Ordering::Acquire);
    let start_ps_gen = POWER_SAVER_GEN.load(Ordering::Acquire);
    let start_dark_gen = DARK_MODE_GEN.load(Ordering::Acquire);

    let spawn_res = std::thread::Builder::new()
        .name("macdock-sys-refresh".into())
        .spawn(move || {
            let _flag = FlagResetGuard(&REFRESH_IN_FLIGHT);
            let _com = ComMtaGuard::init();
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
                s.wifi_name = wifi_name;
                if WIFI_GEN.load(Ordering::Acquire) == start_wifi_gen {
                    s.wifi_on = wifi_on;
                }
                if BT_GEN.load(Ordering::Acquire) == start_bt_gen {
                    s.bt_available = bt_opt.is_some();
                    s.bt_on = bt_opt.unwrap_or(false);
                }
                if BRIGHTNESS_GEN.load(Ordering::Acquire) == start_b_gen && brightness.is_some() {
                    s.brightness = brightness;
                }
                if POWER_SAVER_GEN.load(Ordering::Acquire) == start_ps_gen {
                    s.power_saver = power_saver;
                }
                if DARK_MODE_GEN.load(Ordering::Acquire) == start_dark_gen {
                    s.dark_mode = dark_mode;
                }
            }
        });
    if spawn_res.is_err() {
        REFRESH_IN_FLIGHT.store(false, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        // Must never panic on multi-byte UTF-8 characters adjacent to colons
        assert_eq!(extract_bt_mac_hex("蓝牙设备：a:b:c:d:e:f中文"), None);
        assert_eq!(
            extract_bt_mac_hex("蓝牙耳机_aa:bb:cc:dd:ee:ff_测试"),
            Some("aabbccddeeff".to_string())
        );
    }

    #[test]
    #[ignore = "touches live monitor brightness (+1% then restores)"]
    fn live_hardware_brightness_wifi_bt_roundtrip() {
        let com = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() };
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
        if com {
            unsafe { CoUninitialize() };
        }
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
