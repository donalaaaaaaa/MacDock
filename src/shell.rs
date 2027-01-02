//! Windows Shell integration: pinned apps, running windows, high-DPI icon extraction,
//! window focus/minimize/close, and native Win11 Start Menu / Notification Center triggers.

use std::collections::HashMap;
use std::ffi::c_void;
use std::mem::size_of;
use std::path::{Path, PathBuf};

use tiny_skia::{IntSize, Pixmap};
use windows::core::{w, Interface, PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, BOOL, GENERIC_READ, HINSTANCE, HWND, LPARAM, SIZE, WPARAM};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GdiFlush, GetDIBits, GetObjectW, SelectObject,
    BITMAP, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBITMAP, HBRUSH, HDC,
};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_WICPixelFormat32bppPBGRA, IWICImagingFactory, WICBitmapDitherTypeNone,
    WICBitmapInterpolationModeHighQualityCubic, WICBitmapPaletteTypeCustom, WICDecodeMetadataCacheOnDemand,
};
use windows::Win32::Storage::FileSystem::{
    GetFileAttributesW, FILE_ATTRIBUTE_REPARSE_POINT, INVALID_FILE_ATTRIBUTES,
};
use windows::Win32::Storage::Packaging::Appx::GetApplicationUserModelId;
use windows::Win32::System::Com::StructuredStorage::PropVariantToStringAlloc;
use windows::Win32::System::Com::{
    CoCreateInstance, CoTaskMemFree, IPersistFile, CLSCTX_INPROC_SERVER, STGM_READ,
};
use windows::Win32::System::Power::SetSuspendState;
use windows::Win32::System::Registry::{
    RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ, REG_VALUE_TYPE,
};
use windows::Win32::System::Shutdown::LockWorkStation;
use windows::Win32::System::SystemInformation::GetSystemWindowsDirectoryW;
use windows::Win32::System::Threading::{
    AttachThreadInput, GetCurrentThreadId, OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, VIRTUAL_KEY, VK_LWIN, VK_N, VK_R,
};
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::PropertiesSystem::{IPropertyStore, SHGetPropertyStoreForWindow, PROPERTYKEY};
use windows::Win32::UI::Shell::{
    BHID_PropertyStore, BHID_SFUIObject, IExtractIconW, IShellItem, IShellItemImageFactory,
    IShellLinkW, SHCreateItemFromIDList, SHCreateItemFromParsingName, SHDefExtractIconW,
    SHEmptyRecycleBinW, SHFileOperationW, SHQueryRecycleBinW, ShellExecuteW, ShellLink,
    FOF_ALLOWUNDO, FOF_WANTNUKEWARNING, FO_DELETE, GIL_NOTFILENAME, SHFILEOPSTRUCTW,
    SHQUERYRBINFO, SIGDN_DESKTOPABSOLUTEPARSING, SIGDN_FILESYSPATH, SIGDN_NORMALDISPLAY,
    SIIGBF_BIGGERSIZEOK, SIIGBF_ICONONLY, SLGP_RAWPATH,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, DestroyIcon, DrawIconEx, EnumChildWindows, EnumWindows, GetClassNameW,
    GetForegroundWindow, GetIconInfo, GetWindow, GetWindowLongPtrW, GetWindowTextW, GetWindowThreadProcessId,
    IsHungAppWindow, IsIconic, IsWindowVisible, PostMessageW, SetForegroundWindow, SetWindowPos, ShowWindowAsync,
    DI_NORMAL, GWL_EXSTYLE, GW_OWNER, HICON, HWND_TOP, ICONINFO, SC_MINIMIZE, SC_RESTORE, SWP_ASYNCWINDOWPOS,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SW_RESTORE, SW_SHOWNORMAL, WM_CLOSE, WM_SYSCOMMAND, WS_EX_APPWINDOW,
    WS_EX_TOOLWINDOW,
};

const PKEY_LINK_TARGET: PROPERTYKEY = PROPERTYKEY {
    fmtid: windows::core::GUID::from_u128(0xB9B4B3FC_2B51_4A42_B5D8_324146AFCF25),
    pid: 2,
};
const PKEY_LINK_ARGUMENTS: PROPERTYKEY = PROPERTYKEY {
    fmtid: windows::core::GUID::from_u128(0x436F2667_14E2_4FEB_B30A_146C53B5B674),
    pid: 100,
};
const PKEY_AUMID: PROPERTYKEY = PROPERTYKEY {
    fmtid: windows::core::GUID::from_u128(0x9F4C2855_9F79_4B39_A8D0_E1D42DE1D5F3),
    pid: 5,
};
const WINDOWS_EXPLORER_APP: &str = r"shell:AppsFolder\Microsoft.Windows.Explorer";

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn from_wide(b: &[u16]) -> String {
    let n = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    String::from_utf16_lossy(&b[..n])
}

pub(crate) fn window_pid(h: HWND) -> u32 {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(h, Some(&mut pid)) };
    pid
}

fn store_string(store: &IPropertyStore, key: &PROPERTYKEY) -> Option<String> {
    store_string_allow_empty(store, key).filter(|s| !s.is_empty())
}

fn store_string_allow_empty(store: &IPropertyStore, key: &PROPERTYKEY) -> Option<String> {
    unsafe {
        let pv = store.GetValue(key).ok()?;
        if pv.is_empty() {
            return Some(String::new());
        }
        let p = PropVariantToStringAlloc(&pv).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const c_void));
        s
    }
}

fn is_unsafe_shortcut_components(raw_target: Option<&str>, raw_icon: Option<&str>) -> bool {
    raw_target.is_some_and(crate::config::is_unc_or_device_path)
        || raw_icon.is_some_and(crate::config::is_unc_or_device_path)
}

/// Inspect a local `.lnk` shortcut without resolving network paths (`IPersistFile::Load` +
/// `SLGP_RAWPATH` + `GetIconLocation`) and return `true` if its target or icon location points to
/// a remote UNC (`\\server\share`) or Windows device path that could trigger outbound SMB/NTLM auth.
pub fn has_unsafe_shortcut_reference(parsing: &str) -> bool {
    if crate::config::is_unc_or_device_path(parsing) {
        return true;
    }
    if !parsing.to_ascii_lowercase().ends_with(".lnk") {
        return false;
    }
    unsafe {
        let Ok(link) = CoCreateInstance::<_, IShellLinkW>(&ShellLink, None, CLSCTX_INPROC_SERVER) else {
            return false;
        };
        let Ok(file) = link.cast::<IPersistFile>() else {
            return false;
        };
        let w = wide(parsing);
        if file.Load(PCWSTR(w.as_ptr()), STGM_READ).is_err() {
            return false;
        }
        let mut target_buf = [0u16; 1024];
        let raw_target = link
            .GetPath(&mut target_buf, std::ptr::null_mut(), SLGP_RAWPATH.0 as u32)
            .ok()
            .map(|_| from_wide(&target_buf))
            .filter(|s| !s.is_empty());
        let mut icon_buf = [0u16; 1024];
        let mut icon_idx = 0i32;
        let raw_icon = link
            .GetIconLocation(&mut icon_buf, &mut icon_idx)
            .ok()
            .map(|_| from_wide(&icon_buf))
            .filter(|s| !s.is_empty());
        if is_unsafe_shortcut_components(raw_target.as_deref(), raw_icon.as_deref()) {
            return true;
        }
        let mut wd_buf = [0u16; 1024];
        if link.GetWorkingDirectory(&mut wd_buf).is_ok() {
            let wd = from_wide(&wd_buf);
            if !wd.is_empty() && crate::config::is_unc_or_device_path(&wd) {
                return true;
            }
        }
        if let Ok(store) = link.cast::<IPropertyStore>() {
            if let Some(prop_target) = store_string(&store, &PKEY_LINK_TARGET) {
                if crate::config::is_unc_or_device_path(&prop_target) {
                    return true;
                }
            }
        }
    }
    false
}

fn link_target(parsing: &str) -> Option<String> {
    if has_unsafe_shortcut_reference(parsing) {
        return None;
    }
    unsafe {
        let w = wide(parsing);
        let item: IShellItem = SHCreateItemFromParsingName(PCWSTR(w.as_ptr()), None).ok()?;
        let store: IPropertyStore = item.BindToHandler(None, &BHID_PropertyStore).ok()?;
        store_string(&store, &PKEY_LINK_TARGET).filter(|t| !crate::config::is_unc_or_device_path(t))
    }
}

fn link_arguments(parsing: &str) -> Option<String> {
    if has_unsafe_shortcut_reference(parsing) {
        return None;
    }
    unsafe {
        let w = wide(parsing);
        let item: IShellItem = SHCreateItemFromParsingName(PCWSTR(w.as_ptr()), None).ok()?;
        let store: IPropertyStore = item.BindToHandler(None, &BHID_PropertyStore).ok()?;
        // An empty argument list is distinct from a failed property read.
        store_string_allow_empty(&store, &PKEY_LINK_ARGUMENTS)
    }
}

fn is_explorer_path_or_app(target: &str) -> bool {
    let path = target.replace('/', r"\");
    path.eq_ignore_ascii_case(WINDOWS_EXPLORER_APP)
        || path.eq_ignore_ascii_case(&system_root_exe("explorer.exe"))
}

/// Route only a plain Windows Explorer launch. A shortcut may specify a folder or /select.
pub fn is_windows_explorer_target(target: &str) -> bool {
    if !crate::config::is_safe_pinned_target(target) {
        return false;
    }
    if target.to_ascii_lowercase().ends_with(".lnk") {
        return link_target(target).is_some_and(|exe| is_explorer_path_or_app(&exe))
            && link_arguments(target).is_some_and(|args| args.trim().is_empty());
    }
    is_explorer_path_or_app(target)
}

fn pinned_apps_folder_target(path: &str) -> Option<String> {
    let apps = format!(r"shell:AppsFolder\{}", item_aumid(path)?);
    // Importing only the AUMID would discard a shortcut's specific destination.
    if apps.eq_ignore_ascii_case(WINDOWS_EXPLORER_APP) && !is_windows_explorer_target(path) {
        return None;
    }
    Some(apps)
}

/// Safely normalize a dropped or pinned `.lnk` shortcut:
/// 1) Only convert to `shell:AppsFolder\<AUMID>` if Windows actually resolves that entry (both name & icon),
///    so Win32/Electron shortcuts carrying custom AUMIDs (e.g. `com.deepseek.dsh`) never turn into broken grey boxes.
/// 2) If the `.lnk` launches a plain existing `.exe` with no arguments, resolve directly to the `.exe`
///    so the pin survives even if the desktop shortcut is moved or deleted.
/// 3) Otherwise keep the original `.lnk` path so custom CLI arguments or custom `.ico` stay intact.
pub fn normalize_shortcut_target(path: &str) -> String {
    if crate::config::is_unc_or_device_path(path) || !path.to_ascii_lowercase().ends_with(".lnk") {
        return path.to_string();
    }
    if let Some(apps) = pinned_apps_folder_target(path) {
        if crate::config::is_safe_pinned_target(&apps)
            && display_name(&apps).is_some()
            && extract_icon(&apps, 32).is_some()
        {
            return apps;
        }
    }
    if link_arguments(path).is_some_and(|args| args.trim().is_empty()) {
        if let Some(exe) = link_target(path)
            .filter(|e| !crate::config::is_unc_or_device_path(e) && std::path::Path::new(e).is_file())
        {
            return exe;
        }
    }
    path.to_string()
}

fn find_lnk_by_aumid_in(dir: &std::path::Path, wanted_aumid: &str, depth: usize) -> Option<String> {
    let rd = std::fs::read_dir(dir).ok()?;
    for entry in rd.flatten() {
        let p = entry.path();
        if p.is_dir() && depth > 0 {
            if let Some(found) = find_lnk_by_aumid_in(&p, wanted_aumid, depth - 1) {
                return Some(found);
            }
        } else if p
            .extension()
            .and_then(|s| s.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("lnk"))
        {
            let s = p.to_string_lossy().into_owned();
            if item_aumid(&s).is_some_and(|a| a.eq_ignore_ascii_case(wanted_aumid)) {
                return Some(s);
            }
        }
    }
    None
}

/// Auto-heal any broken `shell:AppsFolder\<aumid>` entries saved by older builds by locating their
/// real Start Menu or Desktop `.lnk` shortcut and re-normalizing cleanly.
pub fn heal_broken_pinned_targets(pinned: &mut [String]) -> bool {
    let mut changed = false;
    let mut search_dirs: Vec<std::path::PathBuf> = Vec::new();
    if let Ok(appdata) = std::env::var("APPDATA") {
        search_dirs.push(std::path::PathBuf::from(&appdata).join(r"Microsoft\Windows\Start Menu\Programs"));
    }
    if let Ok(progdata) = std::env::var("ProgramData") {
        search_dirs.push(std::path::PathBuf::from(&progdata).join(r"Microsoft\Windows\Start Menu\Programs"));
    }
    if let Ok(profile) = std::env::var("USERPROFILE") {
        search_dirs.push(std::path::PathBuf::from(&profile).join("Desktop"));
    }
    if let Ok(public) = std::env::var("PUBLIC") {
        search_dirs.push(std::path::PathBuf::from(&public).join("Desktop"));
    }

    for entry in pinned.iter_mut() {
        let Some(aumid) = entry
            .strip_prefix(r"shell:AppsFolder\")
            .or_else(|| entry.strip_prefix("shell:AppsFolder/"))
        else {
            continue;
        };
        if display_name(entry).is_some() {
            continue;
        }
        for dir in &search_dirs {
            if let Some(lnk) = find_lnk_by_aumid_in(dir, aumid, 2) {
                let fixed = normalize_shortcut_target(&lnk);
                if fixed != *entry {
                    *entry = fixed;
                    changed = true;
                }
                break;
            }
        }
    }
    changed
}

fn item_aumid(parsing: &str) -> Option<String> {
    if has_unsafe_shortcut_reference(parsing) {
        return None;
    }
    unsafe {
        let w = wide(parsing);
        let item: IShellItem = SHCreateItemFromParsingName(PCWSTR(w.as_ptr()), None).ok()?;
        let store: IPropertyStore = item.BindToHandler(None, &BHID_PropertyStore).ok()?;
        store_string(&store, &PKEY_AUMID)
    }
}

pub fn display_name(parsing: &str) -> Option<String> {
    if has_unsafe_shortcut_reference(parsing) {
        return None;
    }
    unsafe {
        let w = wide(parsing);
        let item: IShellItem = SHCreateItemFromParsingName(PCWSTR(w.as_ptr()), None).ok()?;
        let p = item.GetDisplayName(SIGDN_NORMALDISPLAY).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const c_void));
        s.filter(|s| !s.is_empty())
    }
}

/// Parse Windows 11 `Taskband\Favorites` binary stream into raw serialized PIDL slices in exact user order.
/// Format: repeated `[tag: u8 == 0x00][len: u32 LE][pidl bytes: len]`, terminated by `0xFF`.
fn parse_taskband_favorites_blobs(bytes: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < bytes.len() {
        let tag = bytes[pos];
        if tag == 0xFF {
            break;
        }
        if pos + 5 > bytes.len() {
            break;
        }
        let len = u32::from_le_bytes([
            bytes[pos + 1],
            bytes[pos + 2],
            bytes[pos + 3],
            bytes[pos + 4],
        ]) as usize;
        let Some(end) = pos.checked_add(5).and_then(|n| n.checked_add(len)) else {
            break;
        };
        if len < 2 || end > bytes.len() {
            break;
        }
        if tag == 0x00 {
            out.push(&bytes[pos + 5..end]);
        }
        pos = end;
    }
    out
}

const MAX_TASKBAND_FAVORITES_BYTES: u32 = 4 * 1024 * 1024;

/// Validate that a raw PIDL byte slice forms a well-formed `SHITEMID` chain
/// terminated by a 2-byte zero `cb` marker within bounds, preventing out-of-bounds
/// reads inside `SHCreateItemFromIDList`.
fn validate_pidl_bytes(pidl_bytes: &[u8]) -> bool {
    let mut off = 0usize;
    while let Some(hdr) = pidl_bytes.get(off..off + 2) {
        let cb = u16::from_le_bytes([hdr[0], hdr[1]]) as usize;
        if cb == 0 {
            return off > 0;
        }
        if cb < 2 {
            return false;
        }
        let Some(next) = off.checked_add(cb) else {
            return false;
        };
        if next > pidl_bytes.len() {
            return false;
        }
        off = next;
    }
    false
}

fn read_taskband_favorites_raw() -> Option<Vec<u8>> {
    unsafe {
        let mut hk = HKEY::default();
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            w!(r"Software\Microsoft\Windows\CurrentVersion\Explorer\Taskband"),
            0,
            KEY_READ,
            &mut hk,
        )
        .is_err()
        {
            return None;
        }
        let mut ty = REG_VALUE_TYPE(0);
        let mut len = 0u32;
        let q1 = RegQueryValueExW(hk, w!("Favorites"), None, Some(&mut ty), None, Some(&mut len));
        if q1.is_err() || len == 0 || len > MAX_TASKBAND_FAVORITES_BYTES {
            let _ = RegCloseKey(hk);
            return None;
        }
        let mut buf = vec![0u8; len as usize];
        let q2 = RegQueryValueExW(
            hk,
            w!("Favorites"),
            None,
            Some(&mut ty),
            Some(buf.as_mut_ptr()),
            Some(&mut len),
        );
        let _ = RegCloseKey(hk);
        if q2.is_ok() {
            buf.truncate((len as usize).min(buf.len()));
            Some(buf)
        } else {
            None
        }
    }
}

fn resolve_pidl_to_target(pidl_bytes: &[u8]) -> Option<String> {
    if !validate_pidl_bytes(pidl_bytes) {
        return None;
    }
    // Copy into an aligned buffer with guaranteed 2-byte zero terminator for SHCreateItemFromIDList
    let mut aligned = Vec::<u16>::with_capacity(pidl_bytes.len().div_ceil(2) + 2);
    let mut padded = pidl_bytes.to_vec();
    padded.extend_from_slice(&[0u8, 0u8, 0u8, 0u8]);
    for chunk in padded.as_chunks::<2>().0 {
        aligned.push(u16::from_le_bytes([chunk[0], chunk[1]]));
    }
    unsafe {
        let item: IShellItem = SHCreateItemFromIDList(aligned.as_ptr() as *const ITEMIDLIST).ok()?;
        // 1. Check file path (for .lnk shortcuts in User Pinned\TaskBar)
        if let Ok(p) = item.GetDisplayName(SIGDN_FILESYSPATH) {
            let s = p.to_string().ok();
            CoTaskMemFree(Some(p.0 as *const c_void));
            if let Some(path) = s.filter(|s| {
                !s.is_empty()
                    && !crate::config::is_unc_or_device_path(s)
                    && std::path::Path::new(s).exists()
            }) {
                return Some(pinned_apps_folder_target(&path).unwrap_or(path));
            }
        }
        // 2. Check PropertyStore AUMID (for MSIX / Store / UWP pinned apps like ChatGPT/Codex)
        if let Ok(store) = item.BindToHandler::<_, IPropertyStore>(None, &BHID_PropertyStore) {
            if let Some(aumid) = store_string(&store, &PKEY_AUMID) {
                return Some(format!(r"shell:AppsFolder\{aumid}"));
            }
        }
        // 3. Fallback: desktop absolute parsing name (e.g. shell:AppsFolder\...)
        if let Ok(p) = item.GetDisplayName(SIGDN_DESKTOPABSOLUTEPARSING) {
            let s = p.to_string().ok();
            CoTaskMemFree(Some(p.0 as *const c_void));
            if let Some(spec) = s.filter(|s| !s.is_empty() && !crate::config::is_unc_or_device_path(s)) {
                let lower = spec.to_ascii_lowercase();
                if let Some(rest) = lower
                    .strip_prefix(r"::{4234d49b-0245-4df3-b780-3893943456e1}\")
                    .and_then(|_| spec.split_once('\\').map(|(_, r)| r))
                {
                    return Some(format!(r"shell:AppsFolder\{rest}"));
                }
                if lower.starts_with("shell:") || std::path::Path::new(&spec).exists() {
                    return Some(spec);
                }
                if spec.contains('!') || spec.contains('.') {
                    return Some(format!(r"shell:AppsFolder\{spec}"));
                }
            }
        }
    }
    None
}

fn push_unique_pinned(out: &mut Vec<String>, seen: &mut std::collections::HashSet<String>, target: String) {
    let lower = target.to_ascii_lowercase();
    if lower.contains("macdock") || lower.contains("winbar") {
        return;
    }
    let id = resolve_target_identity(&target);
    if seen.insert(id.key) {
        out.push(target);
    }
}

/// Discover user's pinned Windows 11 taskbar apps in original order:
/// 1) Parses `HKCU\...\Explorer\Taskband\Favorites` (captures MSIX/UWP apps & exact order),
/// 2) Supplements any remaining `.lnk` items from `User Pinned\TaskBar`.
pub fn discover_pinned_apps() -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();

    if let Some(raw) = read_taskband_favorites_raw() {
        for pidl in parse_taskband_favorites_blobs(&raw) {
            if let Some(target) = resolve_pidl_to_target(pidl) {
                push_unique_pinned(&mut out, &mut seen, target);
            }
        }
    }

    if let Ok(appdata) = std::env::var("APPDATA") {
        let dir = format!(r"{appdata}\Microsoft\Internet Explorer\Quick Launch\User Pinned\TaskBar");
        if let Ok(rd) = std::fs::read_dir(&dir) {
            let mut entries: Vec<_> = rd
                .flatten()
                .filter(|e| {
                    e.path()
                        .extension()
                        .and_then(|s| s.to_str())
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("lnk"))
                })
                .collect();
            entries.sort_by_key(|e| e.file_name());
            for e in entries {
                let p = e.path().to_string_lossy().into_owned();
                let target = normalize_shortcut_target(&p);
                push_unique_pinned(&mut out, &mut seen, target);
            }
        }
    }

    if out.is_empty() {
        for cand in [
            WINDOWS_EXPLORER_APP,
            r"shell:AppsFolder\MSEdge",
            r"shell:AppsFolder\Microsoft.WindowsTerminal_8wekyb3d8bbwe!App",
            r"shell:AppsFolder\windows.immersivecontrolpanel_cw5n1h2txyewy!microsoft.windows.immersivecontrolpanel",
        ] {
            out.push(cand.to_string());
        }
    }
    out
}

#[derive(Clone, Debug)]
pub struct AppWindow {
    pub hwnd: HWND,
    pub exe: Option<String>,
    pub aumid: Option<String>,
    pub title: String,
    pub active: bool,
}

#[derive(Default)]
pub struct ShellTracker {
    procs: HashMap<u32, (Option<String>, Option<String>)>,
}

impl ShellTracker {
    pub fn process_info(&mut self, pid: u32) -> (Option<String>, Option<String>) {
        if let Some(c) = self.procs.get(&pid) {
            return c.clone();
        }
        if self.procs.len() > 400 {
            self.procs.clear();
        }
        let mut r = (None, None);
        unsafe {
            if let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
                let mut buf = [0u16; 1024];
                let mut n = buf.len() as u32;
                if QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut n).is_ok() {
                    let n = (n as usize).min(buf.len());
                    r.0 = Some(from_wide(&buf[..n]));
                }
                let mut ab = [0u16; 512];
                let mut len = ab.len() as u32;
                if GetApplicationUserModelId(h, &mut len, PWSTR(ab.as_mut_ptr())).is_ok() {
                    r.1 = Some(from_wide(&ab));
                }
                let _ = CloseHandle(h);
            }
        }
        self.procs.insert(pid, r.clone());
        r
    }

    pub fn app_windows(&mut self, own_pid: u32) -> Vec<AppWindow> {
        let fg = unsafe { GetForegroundWindow() };
        let mut all = Vec::<HWND>::new();
        unsafe extern "system" fn collect(h: HWND, l: LPARAM) -> BOOL {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                if l.0 != 0 {
                    (*(l.0 as *mut Vec<HWND>)).push(h);
                }
            }));
            true.into()
        }
        unsafe {
            let _ = EnumWindows(Some(collect), LPARAM(&mut all as *mut _ as isize));
        }

        let mut out = Vec::new();
        let mut cls = [0u16; 128];
        for h in all {
            unsafe {
                if !IsWindowVisible(h).as_bool() {
                    continue;
                }
                let ex = GetWindowLongPtrW(h, GWL_EXSTYLE) as u32;
                let app_win = (ex & WS_EX_APPWINDOW.0) != 0;
                let owned = GetWindow(h, GW_OWNER).map(|o| !o.is_invalid()).unwrap_or(false);
                if !app_win && ((ex & WS_EX_TOOLWINDOW.0) != 0 || owned) {
                    continue;
                }
                let mut cloaked = 0u32;
                if DwmGetWindowAttribute(h, DWMWA_CLOAKED, &mut cloaked as *mut _ as *mut c_void, 4).is_ok()
                    && cloaked != 0
                {
                    continue;
                }
                let mut tb = [0u16; 256];
                let tn = GetWindowTextW(h, &mut tb);
                if tn <= 0 {
                    continue;
                }
                let title = String::from_utf16_lossy(&tb[..(tn as usize).min(tb.len())]);
                let cn = (GetClassNameW(h, &mut cls) as usize).min(cls.len());
                let class = String::from_utf16_lossy(&cls[..cn]);
                if matches!(
                    class.as_str(),
                    "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd" | "Windows.UI.Core.CoreWindow"
                ) {
                    continue;
                }
                let pid = window_pid(h);
                if pid == 0 || pid == own_pid {
                    continue;
                }
                let (mut exe, paumid) = self.process_info(pid);
                let waumid = if !IsHungAppWindow(h).as_bool() {
                    SHGetPropertyStoreForWindow::<_, IPropertyStore>(h)
                        .ok()
                        .and_then(|s| store_string(&s, &PKEY_AUMID))
                } else {
                    None
                };
                let mut aumid = waumid.or(paumid);
                if class == "ApplicationFrameWindow" {
                    let mut inner = (pid, 0u32);
                    unsafe extern "system" fn each_child(c: HWND, l: LPARAM) -> BOOL {
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            if l.0 == 0 {
                                return false.into();
                            }
                            let st = &mut *(l.0 as *mut (u32, u32));
                            let cp = window_pid(c);
                            if cp != 0 && cp != st.0 {
                                st.1 = cp;
                                return false.into();
                            }
                            true.into()
                        }))
                        .unwrap_or_else(|_| false.into())
                    }
                    let _ = EnumChildWindows(h, Some(each_child), LPARAM(&mut inner as *mut _ as isize));
                    if inner.1 != 0 {
                        let ip = self.process_info(inner.1);
                        exe = ip.0;
                        aumid = aumid.or(ip.1);
                    }
                    if aumid.is_none() {
                        continue;
                    }
                }
                out.push(AppWindow {
                    hwnd: h,
                    exe,
                    aumid,
                    title,
                    active: h == fg,
                });
            }
        }
        out
    }
}

pub fn friendly_name(exe: Option<&str>, aumid: Option<&str>, fallback: &str) -> String {
    if let Some(a) = aumid {
        let apps = format!(r"shell:AppsFolder\{a}");
        if crate::config::is_safe_pinned_target(&apps) {
            if let Some(n) = display_name(&apps) {
                return n;
            }
        }
    }
    if let Some(e) = exe {
        if !crate::config::is_unc_or_device_path(e) {
            if let Some(n) = display_name(e) {
                return n.trim_end_matches(".exe").to_string();
            }
        }
        if let Some(stem) = std::path::Path::new(e).file_stem() {
            return stem.to_string_lossy().into_owned();
        }
    }
    fallback.to_string()
}

#[derive(Clone, Debug, Default)]
pub struct AppIdentity {
    pub key: String,
    pub aumid: Option<String>,
    pub exe: Option<String>,
    pub exe_name: Option<String>,
}

fn file_name_lower(path: &str) -> Option<String> {
    let name = path.rsplit(['\\', '/']).next()?.trim();
    (!name.is_empty()).then(|| name.to_ascii_lowercase())
}

/// Resolve multi-anchor identity (AUMID + target exe + filename) so Electron / Squirrel / UWP
/// pinned shortcuts always merge cleanly with their running windows without duplicates.
pub fn resolve_target_identity(target: &str) -> AppIdentity {
    let lower = target.to_ascii_lowercase();
    if crate::config::is_unc_or_device_path(target) {
        return AppIdentity {
            key: format!("blocked:{lower}"),
            aumid: None,
            exe: None,
            exe_name: None,
        };
    }
    if let Some(rest) = target
        .strip_prefix(r"shell:AppsFolder\")
        .or_else(|| target.strip_prefix("shell:AppsFolder/"))
    {
        let a = rest.to_ascii_lowercase();
        return AppIdentity {
            key: format!("aumid:{a}"),
            aumid: Some(a),
            exe: None,
            exe_name: None,
        };
    }
    if lower.ends_with(".lnk") {
        let aumid = item_aumid(target).map(|s| s.to_ascii_lowercase());
        let exe = link_target(target).map(|s| s.to_ascii_lowercase());
        let exe_name = exe.as_deref().and_then(file_name_lower);
        let key = if let Some(ref e) = exe {
            format!("exe:{e}")
        } else if let Some(ref a) = aumid {
            format!("aumid:{a}")
        } else {
            format!("lnk:{lower}")
        };
        return AppIdentity {
            key,
            aumid,
            exe,
            exe_name,
        };
    }
    let exe_name = file_name_lower(target);
    AppIdentity {
        key: format!("exe:{lower}"),
        aumid: None,
        exe: Some(lower),
        exe_name,
    }
}

pub fn app_identity_key(target: &str) -> String {
    resolve_target_identity(target).key
}

impl AppIdentity {
    pub fn matches_window(&self, w: &AppWindow) -> bool {
        if let (Some(ref a1), Some(ref a2)) = (&self.aumid, &w.aumid) {
            if a1.eq_ignore_ascii_case(a2) {
                return true;
            }
        }
        if let Some(ref we) = w.exe {
            if let Some(ref e1) = self.exe {
                if we.eq_ignore_ascii_case(e1) {
                    return true;
                }
            }
            if let (Some(ref n1), Some(n2)) = (&self.exe_name, file_name_lower(we)) {
                if n1 == &n2 {
                    return true;
                }
            }
            // Also match Electron / Chrome / Edge AUMID shortcuts whose name contains the exe stem
            if let (Some(ref a1), Some(n2)) = (&self.aumid, file_name_lower(we)) {
                let stem = n2.trim_end_matches(".exe");
                if stem.len() >= 3 && a1.contains(stem) {
                    return true;
                }
            }
        }
        false
    }
}

// ---- Actions & Native Win11 Panel Triggers

fn system_root_dir() -> String {
    let mut buf = [0u16; 260];
    let n = unsafe { GetSystemWindowsDirectoryW(Some(&mut buf)) } as usize;
    if n >= 2 && n < buf.len() {
        let dir = String::from_utf16_lossy(&buf[..n]);
        let trimmed = dir.trim();
        if !trimmed.is_empty() && !crate::config::is_unc_or_device_path(trimmed) {
            return trimmed.to_string();
        }
    }
    std::env::var("SystemRoot")
        .or_else(|_| std::env::var("WINDIR"))
        .ok()
        .filter(|s| !s.trim().is_empty() && !crate::config::is_unc_or_device_path(s))
        .unwrap_or_else(|| r"C:\Windows".to_string())
}

fn system_root_exe(name: &str) -> String {
    let root = system_root_dir();
    format!("{}\\{name}", root.trim_end_matches(['\\', '/']))
}

fn system32_exe(name: &str) -> String {
    let root = system_root_dir();
    format!("{}\\System32\\{name}", root.trim_end_matches(['\\', '/']))
}

/// Win32 `ShellExecuteW` returns an `HINSTANCE` whose integer value is strictly greater than 32 on
/// success; values `<= 32` are `SE_ERR_*` / Win32 error codes (never check `!= 0`).
fn is_shell_execute_success(code: isize) -> bool {
    code > 32
}

fn shell_execute_result(h: HINSTANCE) -> Result<(), isize> {
    let code = h.0 as isize;
    if is_shell_execute_success(code) {
        Ok(())
    } else {
        Err(code)
    }
}

fn strip_verbatim_drive_prefix_str(s: &str) -> &str {
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        let b = rest.as_bytes();
        if b.len() >= 3
            && b[0].is_ascii_alphabetic()
            && b[1] == b':'
            && (b[2] == b'\\' || b[2] == b'/')
        {
            return rest;
        }
    }
    s
}

/// Validate that a working-directory candidate is a syntactically safe local Windows drive path
/// (not empty, no control/NUL chars or quotes, not UNC/device/`\\?\UNC\`, no NTFS ADS / URI
/// scheme, and no `..` traversal components).
fn is_valid_local_dir_syntax(path: &str) -> bool {
    if path.is_empty() || path.len() > 2048 || path.chars().any(|c| c.is_control() || c == '"') {
        return false;
    }
    let clean = strip_verbatim_drive_prefix_str(path.trim());
    if clean.is_empty() || crate::config::is_unc_or_device_path(clean) {
        return false;
    }
    let b = clean.as_bytes();
    let is_drive = b.len() >= 3
        && b[0].is_ascii_alphabetic()
        && b[1] == b':'
        && (b[2] == b'\\' || b[2] == b'/');
    if !is_drive || clean.get(2..).is_none_or(|rest| rest.contains(':')) {
        return false;
    }
    if clean.split(['\\', '/']).any(|seg| seg == "..") {
        return false;
    }
    true
}

/// Validate `path` as a local, existing, non-reparse directory whose ancestors above the volume
/// root are also free of symlinks/junctions (`FILE_ATTRIBUTE_REPARSE_POINT`).
fn validate_working_dir_with(
    path: &Path,
    is_dir: impl Fn(&Path) -> bool,
    is_reparse: impl Fn(&Path) -> bool,
) -> Option<PathBuf> {
    let raw = path.to_str()?;
    if !is_valid_local_dir_syntax(raw) {
        return None;
    }
    let clean = strip_verbatim_drive_prefix_str(raw.trim());
    let clean_path = PathBuf::from(clean);
    if !is_dir(&clean_path) {
        return None;
    }
    let drive_prefix = clean.get(..3)?;
    let rest = clean.get(3..).unwrap_or("");
    let mut current = String::from(drive_prefix);
    for seg in rest.split(['\\', '/']).filter(|s| !s.is_empty()) {
        if !current.ends_with(['\\', '/']) {
            current.push('\\');
        }
        current.push_str(seg);
        if is_reparse(Path::new(&current)) {
            return None;
        }
    }
    Some(clean_path)
}

fn is_reparse_point(path: &Path) -> bool {
    let w = wide(&path.to_string_lossy());
    let attrs = unsafe { GetFileAttributesW(PCWSTR(w.as_ptr())) };
    attrs != INVALID_FILE_ATTRIBUTES && (attrs & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0
}

fn validated_local_working_dir(dir: &Path) -> Option<PathBuf> {
    validate_working_dir_with(dir, |p| p.is_dir(), is_reparse_point)
}

/// Return a validated local non-reparse system working directory (`%SystemRoot%\System32`,
/// falling back to `%SystemRoot%`) so child and elevated processes never inherit an untrusted
/// or UNC current working directory.
pub(crate) fn safe_system_working_dir() -> Option<PathBuf> {
    let root = system_root_dir();
    let trimmed = root.trim_end_matches(['\\', '/']);
    let sys32 = PathBuf::from(format!("{trimmed}\\System32"));
    validated_local_working_dir(&sys32)
        .or_else(|| validated_local_working_dir(Path::new(trimmed)))
}

fn safe_working_dir_for_target(target: &str) -> Option<PathBuf> {
    let t = target.trim();
    let lower = t.to_ascii_lowercase();
    if lower.starts_with("ms-settings:")
        || lower.starts_with("shell:")
        || lower.ends_with(".lnk")
        || lower.ends_with(".msc")
    {
        return safe_system_working_dir();
    }
    if let Some(parent) = Path::new(t).parent() {
        if let Some(valid) = validated_local_working_dir(parent) {
            return Some(valid);
        }
    }
    safe_system_working_dir()
}

fn shell_execute_checked(verb: &str, file: &str, params: Option<&str>, cwd: Option<&Path>) -> bool {
    let w_verb = wide(verb);
    let w_file = wide(file);
    let w_params = params.map(wide);
    let w_dir = cwd.map(|d| wide(&d.to_string_lossy()));
    let h = unsafe {
        ShellExecuteW(
            HWND::default(),
            PCWSTR(w_verb.as_ptr()),
            PCWSTR(w_file.as_ptr()),
            w_params.as_ref().map_or(PCWSTR::null(), |v| PCWSTR(v.as_ptr())),
            w_dir.as_ref().map_or(PCWSTR::null(), |v| PCWSTR(v.as_ptr())),
            SW_SHOWNORMAL,
        )
    };
    match shell_execute_result(h) {
        Ok(()) => true,
        Err(code) => {
            eprintln!("WinBarA: ShellExecuteW({verb}) failed (code {code})");
            false
        }
    }
}

/// Validate a target passed to `ShellExecuteW` (`launch`) against UNC/NTLM leaks,
/// dangerous URI schemes (`ms-msdt:`, `search-ms:`, `http:`, `javascript:`, etc.),
/// arbitrary `shell:` namespaces, control characters, and embedded quotes.
/// Permits safe local paths / `shell:AppsFolder\<AUMID>` plus Windows `ms-settings:` deep links.
fn is_safe_launch_target(target: &str) -> bool {
    if target.chars().any(|c| c.is_control()) {
        return false;
    }
    let t = target.trim();
    if crate::config::is_safe_pinned_target(t) {
        return true;
    }
    let lower = t.to_ascii_lowercase();
    if let Some(rest) = t.get("ms-settings:".len()..).filter(|_| {
        t.len() <= 256 && lower.starts_with("ms-settings:")
    }) {
        return rest.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'/' | b'?' | b'=' | b'&' | b':')
        });
    }
    false
}

pub fn launch(target: &str) {
    if !is_safe_launch_target(target) {
        return;
    }
    let target = target.trim();
    if has_unsafe_shortcut_reference(target) {
        return;
    }
    if target.to_ascii_lowercase().starts_with("shell:") {
        let exe = system_root_exe("explorer.exe");
        let cwd = safe_system_working_dir();
        let _ = shell_execute_checked("open", &exe, Some(target), cwd.as_deref());
    } else {
        let cwd = safe_working_dir_for_target(target);
        let _ = shell_execute_checked("open", target, None, cwd.as_deref());
    }
}

pub fn launch_elevated(target: &str) {
    if !crate::config::is_safe_pinned_target(target) {
        return;
    }
    let target = target.trim();
    if target.to_ascii_lowercase().starts_with("shell:") || has_unsafe_shortcut_reference(target) {
        return;
    }
    // Always pin elevated processes to a verified system directory rather than inheriting CWD.
    let cwd = safe_system_working_dir();
    let _ = shell_execute_checked("runas", target, None, cwd.as_deref());
}

fn raise_window(h: HWND) {
    unsafe {
        let _ = SetWindowPos(
            h,
            HWND_TOP,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
        );
    }
}

/// Reliably activate and foreground `h` even when called from a `WS_EX_NOACTIVATE` dock window.
pub fn focus_window_reliable(h: HWND) {
    unsafe {
        let pid = window_pid(h);
        if pid != 0 {
            let _ = AllowSetForegroundWindow(pid);
        }
        if SetForegroundWindow(h).as_bool() {
            raise_window(h);
            return;
        }
        // Empty input refreshes our process's input token so Windows grants foreground activation.
        let _ = SendInput(&[INPUT::default()], size_of::<INPUT>() as i32);
        if SetForegroundWindow(h).as_bool() {
            raise_window(h);
            return;
        }
        let fg = GetForegroundWindow();
        if fg.0.is_null() || IsHungAppWindow(fg).as_bool() {
            raise_window(h);
            return;
        }
        let fg_tid = GetWindowThreadProcessId(fg, None);
        let me = GetCurrentThreadId();
        if fg_tid != 0 && fg_tid != me {
            let _ = AttachThreadInput(me, fg_tid, true);
            let _ = SetForegroundWindow(h);
            raise_window(h);
            let _ = AttachThreadInput(me, fg_tid, false);
        } else {
            raise_window(h);
        }
    }
}

pub fn focus_or_toggle_minimize(h: HWND) {
    unsafe {
        let fg = GetForegroundWindow();
        if fg == h && !IsIconic(h).as_bool() {
            let _ = PostMessageW(h, WM_SYSCOMMAND, WPARAM(SC_MINIMIZE as usize), LPARAM(0));
            return;
        }
        if IsIconic(h).as_bool() && !ShowWindowAsync(h, SW_RESTORE).as_bool() {
            let _ = PostMessageW(h, WM_SYSCOMMAND, WPARAM(SC_RESTORE as usize), LPARAM(0));
        }
        focus_window_reliable(h);
    }
}

pub fn close_window(h: HWND) {
    unsafe {
        let _ = PostMessageW(h, WM_CLOSE, WPARAM(0), LPARAM(0));
    }
}

/// Trigger native Windows 11 Start Menu cleanly via single VK_LWIN tap.
pub fn open_native_start_menu() {
    let inputs = [kbd(VK_LWIN, false), kbd(VK_LWIN, true)];
    unsafe {
        let _ = SendInput(&inputs, size_of::<INPUT>() as i32);
    }
}

/// Trigger native Windows 11 Notification Center & Calendar via Win+N.
pub fn open_native_calendar_notifications() {
    let inputs = [kbd(VK_LWIN, false), kbd(VK_N, false), kbd(VK_N, true), kbd(VK_LWIN, true)];
    unsafe {
        let _ = SendInput(&inputs, size_of::<INPUT>() as i32);
    }
}

/// Open Windows Run dialog via Win+R.
pub fn open_run_dialog() {
    let inputs = [kbd(VK_LWIN, false), kbd(VK_R, false), kbd(VK_R, true), kbd(VK_LWIN, true)];
    unsafe {
        let _ = SendInput(&inputs, size_of::<INPUT>() as i32);
    }
}

fn launch_with_args(exe: &str, args: &str) {
    if !crate::config::is_safe_pinned_target(exe) || args.chars().any(|c| c.is_control()) {
        return;
    }
    let exe = exe.trim();
    if exe.to_ascii_lowercase().starts_with("shell:") || has_unsafe_shortcut_reference(exe) {
        return;
    }
    let cwd = safe_working_dir_for_target(exe);
    let _ = shell_execute_checked("open", exe, Some(args), cwd.as_deref());
}

/// Fast direct `CreateProcessW` launcher for local companion `.exe` binaries (avoids `ShellExecuteW`
/// Shell/DDE/association latency). Falls back to `ShellExecuteW` only if direct spawn fails.
pub fn spawn_exe_direct(exe: &str, raw_args: Option<&str>) {
    use std::os::windows::process::CommandExt;
    if !crate::config::is_safe_pinned_target(exe)
        || raw_args.is_some_and(|a| a.chars().any(|c| c.is_control()))
    {
        return;
    }
    let exe = exe.trim();
    if exe.to_ascii_lowercase().starts_with("shell:") || has_unsafe_shortcut_reference(exe) {
        return;
    }
    let mut cmd = std::process::Command::new(exe);
    if let Some(cwd) = safe_working_dir_for_target(exe) {
        cmd.current_dir(cwd);
    }
    if let Some(a) = raw_args.filter(|s| !s.is_empty()) {
        cmd.raw_arg(a);
    }
    if cmd.spawn().is_ok() {
        return;
    }
    if let Some(a) = raw_args.filter(|s| !s.is_empty()) {
        launch_with_args(exe, a);
    } else {
        launch(exe);
    }
}

pub fn lock_workstation() {
    unsafe {
        let _ = LockWorkStation();
    }
}

pub fn sleep_pc() {
    unsafe {
        let _ = SetSuspendState(false, false, false);
    }
}

pub fn restart_pc() {
    let shutdown = system32_exe("shutdown.exe");
    launch_with_args(&shutdown, "/r /t 0");
}

pub fn shutdown_pc() {
    let shutdown = system32_exe("shutdown.exe");
    launch_with_args(&shutdown, "/s /t 0");
}

fn kbd(vk: VIRTUAL_KEY, up: bool) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                dwFlags: if up { KEYEVENTF_KEYUP } else { Default::default() },
                ..Default::default()
            },
        },
    }
}

// ---- Icon Extraction (Premultiplied BGRA Pixmap)

/// Validate icon/bitmap dimensions and compute `(row_stride_u32, total_bgra_bytes)` with
/// overflow-checked arithmetic so untrusted/malformed bitmaps never overflow or OOM.
fn checked_icon_rgba_len(w: u32, h: u32, max_dim: u32) -> Option<(u32, usize)> {
    if w == 0 || h == 0 || w > max_dim || h > max_dim {
        return None;
    }
    let row_bytes = w.checked_mul(4)?;
    let total = (w as usize).checked_mul(h as usize)?.checked_mul(4)?;
    Some((row_bytes, total))
}

/// Extract crisp premultiplied BGRA app icon at exact physical size `target_px` via single-pass Lanczos-3 resampling.
pub fn extract_icon(parsing: &str, target_px: u32) -> Option<Pixmap> {
    if crate::config::is_unc_or_device_path(parsing) || target_px == 0 {
        return None;
    }
    // Request native 256px frame so .exe/.ico files yield their original PNG layer instead of GDI-upscaled 48px
    let raw = extract_icon_hi_res(parsing, target_px.max(256))?;
    if raw.width() == target_px && raw.height() == target_px {
        return Some(raw);
    }
    crate::draw::resize_lanczos3(&raw, target_px, target_px).or(Some(raw))
}

enum ResourceIconResult {
    Found(Pixmap),
    NotFound,
    BlockedUnc,
}

fn extract_icon_hi_res(parsing: &str, ask_px: u32) -> Option<Pixmap> {
    if has_unsafe_shortcut_reference(parsing) {
        return None;
    }
    unsafe {
        let w = wide(parsing);
        let item: IShellItem = SHCreateItemFromParsingName(PCWSTR(w.as_ptr()), None).ok()?;
        match resource_icon(&item, parsing, ask_px) {
            ResourceIconResult::Found(pm) => return Some(pm),
            ResourceIconResult::BlockedUnc => return None,
            ResourceIconResult::NotFound => {}
        }
        if parsing.to_ascii_lowercase().ends_with(".lnk") {
            if let Some(exe) = link_target(parsing)
                .filter(|e| !crate::config::is_unc_or_device_path(e) && std::path::Path::new(e).is_file())
            {
                if let Some(pm) = extract_icon_hi_res(&exe, ask_px) {
                    return Some(pm);
                }
            }
        }
        let factory: IShellItemImageFactory = item.cast().ok()?;
        let ask = ask_px.clamp(64, 256) as i32;
        let hbm = factory
            .GetImage(SIZE { cx: ask, cy: ask }, SIIGBF_ICONONLY | SIIGBF_BIGGERSIZEOK)
            .ok()?;
        let pm = hbitmap_pixels(hbm);
        let _ = DeleteObject(hbm);
        pm
    }
}

fn extract_png_resource_base(loc: &str) -> Option<&str> {
    let lower = loc.to_ascii_lowercase();
    let cut = lower.rfind(".png")?;
    loc.get(..cut + 4)
}

fn parse_mrt_qualifier_num(quals: &str, key: &str) -> Option<u32> {
    let (_, tail) = quals.split_once(key)?;
    tail.chars().take_while(|c| c.is_ascii_digit()).collect::<String>().parse().ok()
}

unsafe fn resource_icon(item: &IShellItem, parsing: &str, max_px: u32) -> ResourceIconResult {
    let Ok(x) = item.BindToHandler::<_, IExtractIconW>(None, &BHID_SFUIObject) else {
        return ResourceIconResult::NotFound;
    };
    let mut buf = [0u16; 1024];
    let (mut idx, mut flags) = (0i32, 0u32);
    if x.GetIconLocation(0, &mut buf, &mut idx, &mut flags).is_err() {
        return ResourceIconResult::NotFound;
    }
    let loc = from_wide(&buf);
    if crate::config::is_unc_or_device_path(&loc) {
        return ResourceIconResult::BlockedUnc;
    }
    let lower = loc.to_ascii_lowercase();
    if let Some(base) = extract_png_resource_base(&loc) {
        if let Some(best) = best_mrt_png(base, max_px).or_else(|| std::path::Path::new(base).is_file().then(|| base.to_string())) {
            return match decode_image_file(&best, max_px) {
                Some(pm) => ResourceIconResult::Found(pm),
                None => ResourceIconResult::NotFound,
            };
        }
    }
    if !(lower.ends_with(".exe") || lower.ends_with(".dll") || lower.ends_with(".ico")) {
        return ResourceIconResult::NotFound;
    }
    if (flags & GIL_NOTFILENAME) != 0 {
        let target = parsing.strip_prefix(r"shell:AppsFolder\").unwrap_or(parsing);
        if !lower.ends_with(".exe")
            || !(loc.eq_ignore_ascii_case(target)
                || link_target(parsing).is_some_and(|exe| loc.eq_ignore_ascii_case(&exe)))
        {
            return ResourceIconResult::NotFound;
        }
        idx = 0;
    }
    let px = max_px.clamp(32, 256);
    let mut hicon = HICON::default();
    let res = SHDefExtractIconW(PCWSTR(buf.as_ptr()), idx, 0, Some(&mut hicon), None, px);
    if hicon.0.is_null() {
        return ResourceIconResult::NotFound;
    }
    let pm = res.ok().ok().and_then(|_| hicon_native_pixmap(hicon, px));
    let _ = DestroyIcon(hicon);
    match pm {
        Some(pm) => ResourceIconResult::Found(pm),
        None => ResourceIconResult::NotFound,
    }
}

fn best_mrt_png(png: &str, want: u32) -> Option<String> {
    if crate::config::is_unc_or_device_path(png) {
        return None;
    }
    let path = std::path::Path::new(png);
    let dir = path.parent()?;
    let stem = path.file_stem()?.to_str()?.to_ascii_lowercase();
    let mut best: Option<(bool, bool, u32, String)> = None;
    for e in std::fs::read_dir(dir).ok()?.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        let n = name.to_ascii_lowercase();
        if !n.ends_with(".png") || !n.starts_with(&format!("{stem}.")) || n.contains("contrast") || n.contains("lightunplated") {
            continue;
        }
        let quals = n
            .strip_prefix(&format!("{stem}."))
            .and_then(|s| s.strip_suffix(".png"))
            .unwrap_or("");
        let sz = parse_mrt_qualifier_num(quals, "targetsize-")
            .or_else(|| parse_mrt_qualifier_num(quals, "scale-").map(|s| 44 * s / 100))
            .unwrap_or(44);
        let unplated = quals.contains("unplated") && sz >= 32;
        let cand = (unplated, sz >= want, sz, e.path().to_string_lossy().to_string());
        let better = match &best {
            None => true,
            Some(b) => match (cand.0, b.0) {
                (true, false) => true,
                (false, true) => false,
                _ => match (cand.1, b.1) {
                    (true, false) => true,
                    (false, true) => false,
                    (true, true) => cand.2 < b.2,
                    (false, false) => cand.2 > b.2,
                },
            },
        };
        if better {
            best = Some(cand);
        }
    }
    best.map(|b| b.3)
}

fn decode_image_file(path: &str, max_px: u32) -> Option<Pixmap> {
    if crate::config::is_unc_or_device_path(path) {
        return None;
    }
    unsafe {
        let f: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
        let wp = wide(path);
        let dec = f
            .CreateDecoderFromFilename(PCWSTR(wp.as_ptr()), None, GENERIC_READ, WICDecodeMetadataCacheOnDemand)
            .ok()?;
        let frame = dec.GetFrame(0).ok()?;
        let (mut w, mut h) = (0u32, 0u32);
        frame.GetSize(&mut w, &mut h).ok()?;
        if w == 0 || h == 0 {
            return None;
        }
        let s = (max_px as f64 / w.max(h) as f64).min(1.0);
        let dw = ((w as f64 * s).round() as u32).max(1);
        let dh = ((h as f64 * s).round() as u32).max(1);
        let sc = f.CreateBitmapScaler().ok()?;
        sc.Initialize(&frame, dw, dh, WICBitmapInterpolationModeHighQualityCubic).ok()?;
        let cv = f.CreateFormatConverter().ok()?;
        cv.Initialize(
            &sc,
            &GUID_WICPixelFormat32bppPBGRA,
            WICBitmapDitherTypeNone,
            None,
            0.0,
            WICBitmapPaletteTypeCustom,
        )
        .ok()?;
        let (row_bytes, total_bytes) = checked_icon_rgba_len(dw, dh, 4096)?;
        let mut v = vec![0u8; total_bytes];
        cv.CopyPixels(std::ptr::null(), row_bytes, &mut v).ok()?;
        Pixmap::from_vec(v, IntSize::from_wh(dw, dh)?)
    }
}

/// Try lossless 1:1 32-bit BGRA extraction directly from `HICON`'s `hbmColor` via `GetDIBits`.
/// Preserves exact alpha & sub-pixel icon edges without GDI `DrawIconEx` compositing quantization.
fn hicon_direct_32bpp_pixmap(h: HICON) -> Option<Pixmap> {
    unsafe {
        let mut ii = ICONINFO::default();
        GetIconInfo(h, &mut ii).ok()?;
        let color = ii.hbmColor;
        let mask = ii.hbmMask;
        let out = if !color.is_invalid() {
            let mut bm = BITMAP::default();
            if GetObjectW(color, size_of::<BITMAP>() as i32, Some(&mut bm as *mut _ as *mut c_void)) != 0
                && bm.bmWidth > 0
                && bm.bmHeight != 0
                && bm.bmBitsPixel == 32
            {
                let w = bm.bmWidth as u32;
                let ht = bm.bmHeight.unsigned_abs();
                if let Some((_, byte_len)) = checked_icon_rgba_len(w, ht, 256) {
                    let dc = CreateCompatibleDC(HDC::default());
                    if !dc.0.is_null() {
                        let mut bmi = BITMAPINFO {
                            bmiHeader: BITMAPINFOHEADER {
                                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                                biWidth: w as i32,
                                biHeight: -(ht as i32),
                                biPlanes: 1,
                                biBitCount: 32,
                                biCompression: BI_RGB.0,
                                ..Default::default()
                            },
                            ..Default::default()
                        };
                        let mut raw = vec![0u8; byte_len];
                        let lines = GetDIBits(
                            dc,
                            color,
                            0,
                            ht,
                            Some(raw.as_mut_ptr() as *mut c_void),
                            &mut bmi,
                            DIB_RGB_COLORS,
                        );
                        let _ = DeleteDC(dc);
                        if lines > 0 && raw.as_chunks::<4>().0.iter().any(|p| p[3] != 0) {
                            // Convert straight BGRA to premultiplied BGRA cleanly
                            for p in raw.as_chunks_mut::<4>().0 {
                                let a = p[3] as u32;
                                p[0] = ((p[0] as u32 * a + 127) / 255) as u8;
                                p[1] = ((p[1] as u32 * a + 127) / 255) as u8;
                                p[2] = ((p[2] as u32 * a + 127) / 255) as u8;
                            }
                            IntSize::from_wh(w, ht).and_then(|sz| Pixmap::from_vec(raw, sz))
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };
        if !color.is_invalid() {
            let _ = DeleteObject(color);
        }
        if !mask.is_invalid() {
            let _ = DeleteObject(mask);
        }
        out
    }
}

pub fn hicon_native_pixmap(h: HICON, fallback: u32) -> Option<Pixmap> {
    if let Some(direct) = hicon_direct_32bpp_pixmap(h) {
        return Some(direct);
    }
    let (w, ht) = unsafe {
        let mut ii = ICONINFO::default();
        if GetIconInfo(h, &mut ii).is_ok() {
            let mut dims = None;
            if !ii.hbmColor.is_invalid() {
                let mut bm = BITMAP::default();
                if GetObjectW(ii.hbmColor, size_of::<BITMAP>() as i32, Some(&mut bm as *mut _ as *mut c_void)) != 0
                    && bm.bmWidth > 0
                    && bm.bmHeight != 0
                {
                    dims = Some((bm.bmWidth as u32, bm.bmHeight.unsigned_abs()));
                }
            }
            if !ii.hbmColor.is_invalid() {
                let _ = DeleteObject(ii.hbmColor);
            }
            if !ii.hbmMask.is_invalid() {
                let _ = DeleteObject(ii.hbmMask);
            }
            dims
        } else {
            None
        }
    }
    .unwrap_or((fallback, fallback));
    hicon_to_pixmap(h, w.clamp(16, 256), ht.clamp(16, 256))
}

fn hicon_to_pixmap(h: HICON, w: u32, ht: u32) -> Option<Pixmap> {
    if h.0.is_null() {
        return None;
    }
    let (_, byte_len) = checked_icon_rgba_len(w, ht, 512)?;
    let draw = |bg: u8| -> Option<Vec<u8>> {
        unsafe {
            let dc = CreateCompatibleDC(HDC::default());
            if dc.0.is_null() {
                return None;
            }
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w as i32,
                    biHeight: -(ht as i32),
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits = std::ptr::null_mut();
            let Ok(bmp) = CreateDIBSection(dc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0) else {
                let _ = DeleteDC(dc);
                return None;
            };
            if bits.is_null() {
                let _ = DeleteObject(bmp);
                let _ = DeleteDC(dc);
                return None;
            }
            let old = SelectObject(dc, bmp);
            std::ptr::write_bytes(bits as *mut u8, bg, byte_len);
            let ok = DrawIconEx(dc, 0, 0, h, w as i32, ht as i32, 0, HBRUSH::default(), DI_NORMAL).is_ok();
            let _ = GdiFlush();
            let v = std::slice::from_raw_parts(bits as *const u8, byte_len).to_vec();
            SelectObject(dc, old);
            let _ = DeleteObject(bmp);
            let _ = DeleteDC(dc);
            ok.then_some(v)
        }
    };
    let (b, wh) = (draw(0)?, draw(255)?);
    let mut out = vec![0u8; b.len()];
    for i in (0..b.len()).step_by(4) {
        let d = (0..3).map(|k| wh[i + k] as i32 - b[i + k] as i32).max().unwrap_or(0);
        let a = (255 - d).clamp(0, 255) as u8;
        for k in 0..3 {
            out[i + k] = b[i + k].min(a);
        }
        out[i + 3] = a;
    }
    Pixmap::from_vec(out, IntSize::from_wh(w, ht)?)
}

unsafe fn hbitmap_pixels(hbm: HBITMAP) -> Option<Pixmap> {
    if hbm.is_invalid() {
        return None;
    }
    let mut bm = BITMAP::default();
    if GetObjectW(hbm, size_of::<BITMAP>() as i32, Some(&mut bm as *mut _ as *mut c_void)) == 0
        || bm.bmBits.is_null()
        || bm.bmBitsPixel != 32
        || bm.bmWidth <= 0
        || bm.bmHeight == 0
        || bm.bmWidthBytes <= 0
    {
        return None;
    }
    let w = bm.bmWidth as u32;
    let h = bm.bmHeight.unsigned_abs();
    let (row_bytes_u32, total_bytes) = checked_icon_rgba_len(w, h, 4096)?;
    let row_bytes = row_bytes_u32 as usize;
    let stride = bm.bmWidthBytes as usize;
    if stride < row_bytes {
        return None;
    }
    let h_usize = h as usize;
    let _ = h_usize.checked_mul(stride)?;
    let mut v = vec![0u8; total_bytes];
    let src = bm.bmBits as *const u8;
    for y in 0..h_usize {
        let sy = if bm.bmHeight > 0 { h_usize - 1 - y } else { y };
        std::ptr::copy_nonoverlapping(src.add(sy * stride), v.as_mut_ptr().add(y * row_bytes), row_bytes);
    }
    for p in v.as_chunks_mut::<4>().0 {
        let a = p[3];
        p[0] = p[0].min(a);
        p[1] = p[1].min(a);
        p[2] = p[2].min(a);
    }
    Pixmap::from_vec(v, IntSize::from_wh(w, h)?)
}

/// Query aggregate Windows Recycle Bin item count and byte size across all local drives (<0.2 ms).
pub fn query_recycle_bin() -> (u64, u64) {
    let mut info = SHQUERYRBINFO {
        cbSize: size_of::<SHQUERYRBINFO>() as u32,
        i64Size: 0,
        i64NumItems: 0,
    };
    let ok = unsafe { SHQueryRecycleBinW(PCWSTR::null(), &mut info).is_ok() };
    if !ok {
        return (0, 0);
    }
    (info.i64NumItems.max(0) as u64, info.i64Size.max(0) as u64)
}

/// Format a human-readable Dock hover tooltip for the Recycle Bin icon.
pub fn format_recycle_tooltip(items: u64, bytes: u64) -> String {
    if items == 0 {
        return "回收站（空）".to_string();
    }
    let size_s = if bytes >= 1024 * 1024 * 1024 {
        format!("{:.1} GB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
    } else if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    };
    format!("回收站（{items} 项 · {size_s}）")
}

/// Move local files/folders dragged onto the Dock Trash icon into the Windows Recycle Bin (`FOF_ALLOWUNDO`).
pub fn move_paths_to_recycle_bin(hwnd: HWND, paths: &[String]) -> Result<bool, String> {
    move_paths_to_recycle_bin_with(hwnd, paths, |op| unsafe { SHFileOperationW(op) })
}

fn move_paths_to_recycle_bin_with(
    hwnd: HWND,
    paths: &[String],
    operate: impl FnOnce(&mut SHFILEOPSTRUCTW) -> i32,
) -> Result<bool, String> {
    if paths.is_empty() {
        return Ok(false);
    }
    let mut zz: Vec<u16> = Vec::new();
    for p in paths {
        // FOF_ALLOWUNDO needs full paths. Reject the whole drop before acting on a subset.
        if !std::path::Path::new(p).is_absolute()
            || p.contains(['*', '?'])
            || p.chars().any(|c| c.is_control())
            || crate::config::is_unc_or_device_path(p)
        {
            return Err("请拖入带有完整本地路径的文件或文件夹。".into());
        }
        zz.extend(p.encode_utf16());
        zz.push(0);
    }
    zz.push(0);

    let mut op = SHFILEOPSTRUCTW {
        hwnd,
        wFunc: FO_DELETE,
        pFrom: PCWSTR(zz.as_ptr()),
        pTo: PCWSTR::null(),
        fFlags: (FOF_ALLOWUNDO | FOF_WANTNUKEWARNING).0 as u16,
        ..Default::default()
    };
    let rc = operate(&mut op);
    if op.fAnyOperationsAborted.as_bool() {
        Ok(false)
    } else if rc != 0 {
        Err(format!("移动到回收站失败（错误码 {rc}）"))
    } else {
        Ok(true)
    }
}

/// Empty the Windows Recycle Bin using Windows' standard confirmation dialog (zero accidental loss).
pub fn empty_recycle_bin_with_confirm(hwnd: HWND) -> bool {
    unsafe { SHEmptyRecycleBinW(hwnd, PCWSTR::null(), 0).is_ok() }
}

/// Escape hatch: open the native Windows Recycle Bin in stock `explorer.exe`.
pub fn open_native_recycle_bin() {
    let exe = system_root_exe("explorer.exe");
    let cwd = safe_system_working_dir();
    let _ = shell_execute_checked("open", &exe, Some("shell:RecycleBinFolder"), cwd.as_deref());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_target_validation_blocks_dangerous_uris_and_allows_settings_and_apps() {
        assert!(is_safe_launch_target(r"C:\Windows\notepad.exe"));
        assert!(is_safe_launch_target("devmgmt.msc"));
        assert!(is_safe_launch_target("ms-settings:"));
        assert!(is_safe_launch_target("ms-settings:network-wifi"));
        assert!(is_safe_launch_target("ms-settings:bluetooth"));
        assert!(is_safe_launch_target(r"shell:AppsFolder\Microsoft.WindowsCalculator_8wekyb3d8bbwe!App"));

        // Reject dangerous URI schemes, UNC paths, arbitrary shell: namespaces, quotes, and control chars
        assert!(!is_safe_launch_target("ms-msdt:/id PCWDiagnostic"));
        assert!(!is_safe_launch_target("search-ms:query=test"));
        assert!(!is_safe_launch_target("https://evil.example/payload.exe"));
        assert!(!is_safe_launch_target("javascript:alert(1)"));
        assert!(!is_safe_launch_target(r"\\attacker\share\evil.exe"));
        assert!(!is_safe_launch_target("shell:startup"));
        assert!(!is_safe_launch_target("ms-settings:network-wifi\" /c calc"));
        assert!(!is_safe_launch_target("ms-settings:network\r\n-wifi"));
    }

    #[test]
    fn explorer_target_matches_only_the_system_path_or_exact_apps_folder_id() {
        let explorer = system_root_exe("explorer.exe");
        assert!(is_windows_explorer_target(&explorer));
        assert!(is_windows_explorer_target(&explorer.to_ascii_uppercase().replace('\\', "/")));
        assert!(is_windows_explorer_target(r"shell:AppsFolder\Microsoft.Windows.Explorer"));
        assert!(is_windows_explorer_target("SHELL:AppsFolder/microsoft.windows.explorer"));
        assert!(!is_windows_explorer_target("explorer.exe"));
        assert!(!is_windows_explorer_target(r"C:\Apps\explorer.exe"));
        assert!(!is_windows_explorer_target(r"shell:AppsFolder\Microsoft.Windows.Explorer.Other"));
        assert!(!is_windows_explorer_target(&format!("{explorer} /select,x")));
    }

    #[test]
    fn explorer_shortcuts_keep_their_specific_target_even_with_an_explorer_aumid() {
        use windows::Win32::System::Com::IPersistFile;
        use windows::Win32::UI::Shell::{IShellLinkW, ShellLink};

        let dir = std::env::temp_dir().join(format!("macdock_links_{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let explorer = system_root_exe("explorer.exe");
        let other = dir.join("explorer.exe");
        std::fs::write(&other, []).unwrap();
        let _com = crate::sysctl::ComGuard::init_sta();
        assert!(!is_windows_explorer_target(dir.join("missing.lnk").to_str().unwrap()));
        for (name, target, args, expected) in [
            ("plain.lnk", explorer.as_str(), "", true),
            ("folder.lnk", explorer.as_str(), r"/select,C:\sample", false),
            ("other.lnk", other.to_str().unwrap(), "", false),
        ] {
            let path = dir.join(name);
            let path = path.to_str().unwrap();
            unsafe {
                let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).unwrap();
                link.SetPath(PCWSTR(wide(target).as_ptr())).unwrap();
                if !args.is_empty() {
                    link.SetArguments(PCWSTR(wide(args).as_ptr())).unwrap();
                }
                let store: IPropertyStore = link.cast().unwrap();
                let id = windows::core::PROPVARIANT::from("Microsoft.Windows.Explorer");
                store.SetValue(&PKEY_AUMID, &id).unwrap();
                let file: IPersistFile = link.cast().unwrap();
                file.Save(PCWSTR(wide(path).as_ptr()), true).unwrap();
            }
            assert_eq!(item_aumid(path).as_deref(), Some("Microsoft.Windows.Explorer"));
            assert_eq!(is_windows_explorer_target(path), expected, "{name}");
            assert_eq!(pinned_apps_folder_target(path).is_some(), expected, "{name}");
            if !args.is_empty() {
                assert_eq!(normalize_shortcut_target(path), path);
            }
        }
        drop(_com);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn recycle_drop_requests_permanent_delete_warning_and_reports_incomplete_operations() {
        let paths = [r"C:\drop\one.txt".into(), r"C:\drop\two".into()];
        for (rc, aborted, success) in [(0, false, true), (0, true, false), (5, false, false)] {
            let result = move_paths_to_recycle_bin_with(HWND::default(), &paths, |op| {
                assert_eq!(op.wFunc, FO_DELETE);
                assert_eq!(op.fFlags, (FOF_ALLOWUNDO | FOF_WANTNUKEWARNING).0 as u16);
                op.fAnyOperationsAborted = BOOL::from(aborted);
                rc
            });
            assert_eq!(result.is_err(), rc != 0);
            assert_eq!(result.unwrap_or(false), success);
        }
    }

    #[test]
    fn recycle_drop_rejects_invalid_batches_before_submitting_any_files() {
        for invalid in ["", "relative.txt", r"\\host\share\x", r"C:\drop\*", "C:\\drop\\x\0y"] {
            let paths = [r"C:\drop\one.txt".into(), invalid.into()];
            let result = move_paths_to_recycle_bin_with(HWND::default(), &paths, |_| panic!("unexpected delete"));
            assert!(result.is_err());
        }
    }

    #[test]
    fn format_recycle_tooltip_handles_empty_and_units() {
        assert_eq!(format_recycle_tooltip(0, 0), "回收站（空）");
        assert_eq!(format_recycle_tooltip(1, 512), "回收站（1 项 · 512 B）");
        assert_eq!(format_recycle_tooltip(3, 2048), "回收站（3 项 · 2.0 KB）");
        assert_eq!(format_recycle_tooltip(12, 5 * 1024 * 1024), "回收站（12 项 · 5.0 MB）");
        assert_eq!(format_recycle_tooltip(2, 2 * 1024 * 1024 * 1024), "回收站（2 项 · 2.0 GB）");
    }

    #[test]
    fn parses_taskband_favorites_framed_blobs_in_order() {
        let mut raw = Vec::new();
        // Entry 0: 4 bytes
        raw.push(0x00);
        raw.extend_from_slice(&4u32.to_le_bytes());
        raw.extend_from_slice(&[0x11, 0x22, 0x00, 0x00]);
        // Entry 1: 6 bytes
        raw.push(0x00);
        raw.extend_from_slice(&6u32.to_le_bytes());
        raw.extend_from_slice(&[0xAA, 0xBB, 0xCC, 0xDD, 0x00, 0x00]);
        // Terminator
        raw.push(0xFF);
        let blobs = parse_taskband_favorites_blobs(&raw);
        assert_eq!(blobs.len(), 2);
        assert_eq!(blobs[0], &[0x11, 0x22, 0x00, 0x00]);
        assert_eq!(blobs[1], &[0xAA, 0xBB, 0xCC, 0xDD, 0x00, 0x00]);
    }

    #[test]
    fn checked_icon_rgba_len_rejects_zero_and_oversized_dimensions() {
        assert_eq!(checked_icon_rgba_len(0, 32, 256), None);
        assert_eq!(checked_icon_rgba_len(32, 0, 256), None);
        assert_eq!(checked_icon_rgba_len(257, 32, 256), None);
        assert_eq!(checked_icon_rgba_len(u32::MAX, u32::MAX, u32::MAX), None);
        assert_eq!(checked_icon_rgba_len(64, 64, 256), Some((256, 64 * 64 * 4)));
    }

    #[test]
    fn unc_and_device_paths_are_rejected_in_shortcut_and_icon_helpers() {
        assert!(is_unsafe_shortcut_components(Some(r"\\attacker\share\evil.exe"), None));
        assert!(is_unsafe_shortcut_components(None, Some(r"\\attacker\share\evil.ico")));
        assert!(is_unsafe_shortcut_components(Some(r"\\?\UNC\attacker\share\a.exe"), None));
        assert!(is_unsafe_shortcut_components(Some(r"\??\C:\evil.exe"), None));
        assert!(!is_unsafe_shortcut_components(
            Some(r"C:\Windows\notepad.exe"),
            Some(r"C:\Windows\notepad.exe"),
        ));
        assert!(has_unsafe_shortcut_reference(r"\\attacker\share\evil.lnk"));
        assert!(has_unsafe_shortcut_reference(r"//attacker/share/evil.exe"));
        assert!(extract_icon(r"\\attacker\share\evil.exe", 32).is_none());
        assert!(best_mrt_png(r"\\attacker\share\icon.png", 32).is_none());
        let id = resolve_target_identity(r"\\attacker\share\evil.lnk");
        assert!(id.key.starts_with("blocked:"));
        assert!(id.exe.is_none());
        assert!(id.aumid.is_none());
    }

    #[test]
    fn validate_pidl_bytes_rejects_truncated_unterminated_and_corrupt_chains() {
        // Valid 1-item PIDL: cb=4, 2 payload bytes, then cb=0 terminator
        assert!(validate_pidl_bytes(&[4, 0, 0xAA, 0xBB, 0, 0]));
        // Valid 2-item PIDL
        assert!(validate_pidl_bytes(&[4, 0, 1, 2, 6, 0, 3, 4, 5, 6, 0, 0]));
        // Empty or bare terminator (no items)
        assert!(!validate_pidl_bytes(&[]));
        assert!(!validate_pidl_bytes(&[0, 0]));
        // Missing terminator
        assert!(!validate_pidl_bytes(&[4, 0, 0xAA, 0xBB]));
        // Invalid cb == 1 (smaller than 2-byte header)
        assert!(!validate_pidl_bytes(&[1, 0, 0, 0]));
        // cb overflows slice bounds
        assert!(!validate_pidl_bytes(&[0xFF, 0x00, 0, 0]));

        // Taskband favorites parser handles overflowing u32::MAX length safely
        let mut bad_fav = vec![0x00];
        bad_fav.extend_from_slice(&u32::MAX.to_le_bytes());
        bad_fav.extend_from_slice(&[0u8; 8]);
        assert!(parse_taskband_favorites_blobs(&bad_fav).is_empty());
    }

    #[test]
    fn mrt_and_resource_png_helpers_handle_multibyte_unicode_paths() {
        assert_eq!(
            extract_png_resource_base(r"C:\程序\图标🚀\AppLogo.PNG,0"),
            Some(r"C:\程序\图标🚀\AppLogo.PNG")
        );
        assert_eq!(extract_png_resource_base(r"C:\程序\无后缀中文"), None);
        assert_eq!(parse_mrt_qualifier_num("中文.targetsize-48_altform-unplated", "targetsize-"), Some(48));
        assert_eq!(parse_mrt_qualifier_num("图标🚀.scale-200", "scale-"), Some(200));
        assert_eq!(parse_mrt_qualifier_num("targetsize-中文", "targetsize-"), None);
    }

    #[test]
    fn shell_execute_status_classification_requires_strictly_greater_than_32() {
        assert!(!is_shell_execute_success(-1));
        assert!(!is_shell_execute_success(0));
        assert!(!is_shell_execute_success(2)); // ERROR_FILE_NOT_FOUND
        assert!(!is_shell_execute_success(5)); // SE_ERR_ACCESSDENIED
        assert!(!is_shell_execute_success(31)); // SE_ERR_NOASSOC
        assert!(!is_shell_execute_success(32)); // SE_ERR_DLLNOTFOUND boundary
        assert!(is_shell_execute_success(33));
        assert!(is_shell_execute_success(42));
        assert!(is_shell_execute_success(0x1000_0000));

        assert_eq!(shell_execute_result(HINSTANCE(32 as *mut c_void)), Err(32));
        assert_eq!(shell_execute_result(HINSTANCE(33 as *mut c_void)), Ok(()));
    }

    #[test]
    fn working_dir_validation_rejects_unc_traversal_reparse_and_control_chars() {
        let ok = validate_working_dir_with(
            Path::new(r"C:\Windows\System32"),
            |_| true,
            |_| false,
        );
        assert_eq!(ok, Some(PathBuf::from(r"C:\Windows\System32")));

        let verbatim_ok = validate_working_dir_with(
            Path::new(r"\\?\C:\Program Files\MacDock"),
            |_| true,
            |_| false,
        );
        assert_eq!(verbatim_ok, Some(PathBuf::from(r"C:\Program Files\MacDock")));

        // Reject non-directories
        assert!(validate_working_dir_with(Path::new(r"C:\Windows\System32"), |_| false, |_| false).is_none());

        // Reject reparse point on target or any ancestor
        assert!(validate_working_dir_with(
            Path::new(r"C:\Users\alice\Link\App"),
            |_| true,
            |p| p == Path::new(r"C:\Users\alice\Link"),
        )
        .is_none());
        assert!(validate_working_dir_with(
            Path::new(r"C:\Users\alice\App"),
            |_| true,
            |p| p == Path::new(r"C:\Users\alice\App"),
        )
        .is_none());

        // Reject UNC, verbatim UNC, device paths, relative paths, traversal, ADS, quotes, control/NUL chars
        for bad in [
            "",
            r"\\attacker\share\dir",
            r"//attacker/share/dir",
            r"\\?\UNC\attacker\share\dir",
            r"\??\C:\Windows",
            r"file://attacker/share",
            r"relative\dir",
            r"C:\Windows\..\Temp",
            r"C:\Windows:ads",
            "C:\\Windows\\System32\0",
            "C:\\Windows\\System32\r\n",
            "C:\\Windows\\\"System32",
        ] {
            assert!(
                validate_working_dir_with(Path::new(bad), |_| true, |_| false).is_none(),
                "expected invalid working dir: {bad:?}"
            );
        }
    }

    #[test]
    fn launch_target_validation_rejects_nul_control_chars_and_dangerous_schemes() {
        for bad in [
            "C:\\Windows\\notepad.exe\0",
            "C:\\Windows\\notepad.exe\r\n",
            "\nC:\\Windows\\notepad.exe",
            "ms-settings:network-wifi\0",
            "ms-settings:network-wifi\r\n",
            "\tms-settings:bluetooth",
            "vbscript:msgbox(1)",
            "file:///C:/Windows/System32/calc.exe",
            r"file:\\attacker\share\evil.exe",
            "ms-officecmd:ofe|u|https://evil.example/doc",
            r"\\?\UNC\attacker\share\evil.exe",
            r"\??\C:\Windows\System32\cmd.exe",
            "shell:::{20D04FE0-3AEA-1069-A2D8-08002B30309D}",
        ] {
            assert!(
                !is_safe_launch_target(bad),
                "expected dangerous launch target to be rejected: {bad:?}"
            );
        }
    }
}
