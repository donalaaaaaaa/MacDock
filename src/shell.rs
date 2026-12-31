//! Windows Shell integration: pinned apps, running windows, high-DPI icon extraction,
//! window focus/minimize/close, and native Win11 Start Menu / Notification Center triggers.

use std::collections::HashMap;
use std::ffi::c_void;
use std::mem::size_of;
use std::time::{Duration, Instant};

use tiny_skia::{IntSize, Pixmap};
use windows::core::{w, Interface, BOOL, PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, GENERIC_READ, HWND, LPARAM, PROPERTYKEY, SIZE, WPARAM};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GdiFlush, GetDIBits, GetObjectW, SelectObject,
    BITMAP, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBITMAP,
};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_WICPixelFormat32bppPBGRA, IWICImagingFactory, WICBitmapDitherTypeNone,
    WICBitmapInterpolationModeHighQualityCubic, WICBitmapPaletteTypeCustom, WICDecodeMetadataCacheOnDemand,
};
use windows::Win32::Storage::Packaging::Appx::GetApplicationUserModelId;
use windows::Win32::System::Com::StructuredStorage::PropVariantToStringAlloc;
use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_INPROC_SERVER};
use windows::Win32::System::Power::SetSuspendState;
use windows::Win32::System::Registry::{
    RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ, REG_VALUE_TYPE,
};
use windows::Win32::System::Shutdown::LockWorkStation;
use windows::Win32::System::Threading::{
    AttachThreadInput, GetCurrentThreadId, OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, VIRTUAL_KEY, VK_LWIN, VK_N, VK_R,
};
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::PropertiesSystem::{IPropertyStore, SHGetPropertyStoreForWindow};
use windows::Win32::UI::Shell::{
    BHID_PropertyStore, BHID_SFUIObject, IExtractIconW, IShellItem, IShellItemImageFactory,
    SHCreateItemFromIDList, SHCreateItemFromParsingName, SHDefExtractIconW, ShellExecuteW, GIL_NOTFILENAME,
    SIGDN_DESKTOPABSOLUTEPARSING, SIGDN_FILESYSPATH, SIGDN_NORMALDISPLAY, SIIGBF_BIGGERSIZEOK, SIIGBF_ICONONLY,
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

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

pub fn from_wide(b: &[u16]) -> String {
    let n = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    String::from_utf16_lossy(&b[..n])
}

pub fn window_pid(h: HWND) -> u32 {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(h, Some(&mut pid)) };
    pid
}

/// Reject remote UNC/device paths (`\\server\share`, `//server/share`, `\\?\UNC\...`) to prevent
/// automatic outbound NTLM credential leaks and network hangs. Local extended drive paths
/// (`\\?\C:\...`) are still permitted.
pub(crate) fn is_unc_path(s: &str) -> bool {
    let t = s.trim();
    if t.starts_with(r"\\") || t.starts_with("//") {
        if let Some(rest) = t.strip_prefix(r"\\?\").or_else(|| t.strip_prefix(r"\\.\")) {
            let b = rest.as_bytes();
            if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
                return false;
            }
        }
        return true;
    }
    false
}

/// Validate that a raw serialized PIDL byte slice has well-formed `SHITEMID` length framing
/// so `SHCreateItemFromIDList` can never over-read past the buffer.
pub(crate) fn validate_pidl_bytes(bytes: &[u8]) -> bool {
    if bytes.len() < 2 || bytes.len() > 65_536 {
        return false;
    }
    let mut pos = 0usize;
    let mut items = 0usize;
    while pos + 2 <= bytes.len() {
        let cb = u16::from_le_bytes([bytes[pos], bytes[pos + 1]]) as usize;
        if cb == 0 {
            return items > 0;
        }
        if cb < 2 || pos.checked_add(cb).is_none_or(|end| end > bytes.len()) {
            return false;
        }
        pos += cb;
        items += 1;
    }
    items > 0 && pos == bytes.len()
}

fn store_string(store: &IPropertyStore, key: &PROPERTYKEY) -> Option<String> {
    unsafe {
        let pv = store.GetValue(key).ok()?;
        let p = PropVariantToStringAlloc(&pv).ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const c_void));
        s.filter(|s| !s.is_empty())
    }
}

pub fn link_target(parsing: &str) -> Option<String> {
    if is_unc_path(parsing) {
        return None;
    }
    unsafe {
        let w = wide(parsing);
        let item: IShellItem = SHCreateItemFromParsingName(PCWSTR(w.as_ptr()), None).ok()?;
        let store: IPropertyStore = item.BindToHandler(None, &BHID_PropertyStore).ok()?;
        store_string(&store, &PKEY_LINK_TARGET).filter(|s| !is_unc_path(s))
    }
}

pub fn link_arguments(parsing: &str) -> Option<String> {
    if is_unc_path(parsing) {
        return None;
    }
    unsafe {
        let w = wide(parsing);
        let item: IShellItem = SHCreateItemFromParsingName(PCWSTR(w.as_ptr()), None).ok()?;
        let store: IPropertyStore = item.BindToHandler(None, &BHID_PropertyStore).ok()?;
        store_string(&store, &PKEY_LINK_ARGUMENTS)
    }
}

/// Safely normalize a dropped or pinned `.lnk` shortcut:
/// 1) Only convert to `shell:AppsFolder\<AUMID>` if Windows actually resolves that entry (both name & icon),
///    so Win32/Electron shortcuts carrying custom AUMIDs (e.g. `com.deepseek.dsh`) never turn into broken grey boxes.
/// 2) If the `.lnk` launches a plain existing `.exe` with no arguments, resolve directly to the `.exe`
///    so the pin survives even if the desktop shortcut is moved or deleted.
/// 3) Otherwise keep the original `.lnk` path so custom CLI arguments or custom `.ico` stay intact.
pub fn normalize_shortcut_target(path: &str) -> String {
    if is_unc_path(path) || !path.to_ascii_lowercase().ends_with(".lnk") {
        return path.to_string();
    }
    if let Some(aumid) = item_aumid(path) {
        let apps = format!(r"shell:AppsFolder\{aumid}");
        if display_name(&apps).is_some() && extract_icon(&apps, 32).is_some() {
            return apps;
        }
    }
    let has_args = link_arguments(path).is_some_and(|a| !a.trim().is_empty());
    if !has_args {
        if let Some(exe) = link_target(path)
            .filter(|e| !is_unc_path(e) && std::path::Path::new(e).is_file())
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

pub fn item_aumid(parsing: &str) -> Option<String> {
    if is_unc_path(parsing) {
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
    if is_unc_path(parsing) {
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
pub fn parse_taskband_favorites_blobs(bytes: &[u8]) -> Vec<&[u8]> {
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
        if len < 2 || pos + 5 + len > bytes.len() {
            break;
        }
        if tag == 0x00 {
            out.push(&bytes[pos + 5..pos + 5 + len]);
        }
        pos += 5 + len;
    }
    out
}

fn read_taskband_favorites_raw() -> Option<Vec<u8>> {
    unsafe {
        let mut hk = HKEY::default();
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            w!(r"Software\Microsoft\Windows\CurrentVersion\Explorer\Taskband"),
            Some(0),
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
        if q1.is_err() || len == 0 {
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
            buf.truncate(len as usize);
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
    for chunk in padded.chunks_exact(2) {
        aligned.push(u16::from_le_bytes([chunk[0], chunk[1]]));
    }
    unsafe {
        let item: IShellItem = SHCreateItemFromIDList(aligned.as_ptr() as *const ITEMIDLIST).ok()?;
        // 1. Check file path (for .lnk shortcuts in User Pinned\TaskBar)
        if let Ok(p) = item.GetDisplayName(SIGDN_FILESYSPATH) {
            let s = p.to_string().ok();
            CoTaskMemFree(Some(p.0 as *const c_void));
            if let Some(path) =
                s.filter(|s| !s.is_empty() && !is_unc_path(s) && std::path::Path::new(s).exists())
            {
                return Some(normalize_shortcut_target(&path));
            }
        }
        // 2. Check PropertyStore AUMID (for MSIX / Store / UWP pinned apps like ChatGPT/Codex)
        if let Ok(store) = item.BindToHandler::<_, IPropertyStore>(None, &BHID_PropertyStore) {
            if let Some(aumid) = store_string(&store, &PKEY_AUMID) {
                let apps = format!(r"shell:AppsFolder\{aumid}");
                if display_name(&apps).is_some() {
                    return Some(apps);
                }
            }
        }
        // 3. Fallback: desktop absolute parsing name (e.g. shell:AppsFolder\...)
        if let Ok(p) = item.GetDisplayName(SIGDN_DESKTOPABSOLUTEPARSING) {
            let s = p.to_string().ok();
            CoTaskMemFree(Some(p.0 as *const c_void));
            if let Some(spec) = s.filter(|s| !s.is_empty() && !is_unc_path(s)) {
                let lower = spec.to_ascii_lowercase();
                if let Some(rest) = lower
                    .strip_prefix(r"::{4234d49b-0245-4df3-b780-3893943456e1}\")
                    .and_then(|_| spec.split_once('\\').map(|(_, r)| r))
                {
                    let apps = format!(r"shell:AppsFolder\{rest}");
                    if display_name(&apps).is_some() {
                        return Some(apps);
                    }
                }
                if lower.starts_with("shell:") || std::path::Path::new(&spec).exists() {
                    return Some(spec);
                }
                if spec.contains('!') || spec.contains('.') {
                    let apps = format!(r"shell:AppsFolder\{spec}");
                    if display_name(&apps).is_some() {
                        return Some(apps);
                    }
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
            r"shell:AppsFolder\Microsoft.Windows.Explorer",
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
    procs: HashMap<u32, (Option<String>, Option<String>, Instant)>,
}

impl ShellTracker {
    pub fn process_info(&mut self, pid: u32) -> (Option<String>, Option<String>) {
        let now = Instant::now();
        if let Some((exe, aumid, ts)) = self.procs.get(&pid) {
            let ttl = if exe.is_some() || aumid.is_some() {
                Duration::from_secs(15)
            } else {
                Duration::from_secs(2)
            };
            if now.duration_since(*ts) < ttl {
                return (exe.clone(), aumid.clone());
            }
        }
        if self.procs.len() > 400 {
            self.procs
                .retain(|_, (_, _, ts)| now.duration_since(*ts) < Duration::from_secs(15));
            if self.procs.len() > 400 {
                self.procs.clear();
            }
        }
        let mut r = (None, None);
        unsafe {
            if let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
                let mut buf = [0u16; 1024];
                let mut n = buf.len() as u32;
                if QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut n).is_ok() {
                    r.0 = Some(from_wide(&buf[..n as usize]));
                }
                let mut ab = [0u16; 512];
                let mut len = ab.len() as u32;
                if GetApplicationUserModelId(h, &mut len, Some(PWSTR(ab.as_mut_ptr()))).is_ok() {
                    r.1 = Some(from_wide(&ab));
                }
                let _ = CloseHandle(h);
            }
        }
        self.procs.insert(pid, (r.0.clone(), r.1.clone(), now));
        r
    }

    pub fn app_windows(&mut self, own_pid: u32) -> Vec<AppWindow> {
        let fg = unsafe { GetForegroundWindow() };
        let mut all = Vec::<HWND>::new();
        unsafe extern "system" fn collect(h: HWND, l: LPARAM) -> BOOL {
            (*(l.0 as *mut Vec<HWND>)).push(h);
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
                let title = String::from_utf16_lossy(&tb[..tn as usize]);
                let cn = GetClassNameW(h, &mut cls) as usize;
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
                    SHGetPropertyStoreForWindow::<IPropertyStore>(h)
                        .ok()
                        .and_then(|s| store_string(&s, &PKEY_AUMID))
                } else {
                    None
                };
                let mut aumid = waumid.or(paumid);
                if class == "ApplicationFrameWindow" {
                    let mut inner = (pid, 0u32);
                    unsafe extern "system" fn each_child(c: HWND, l: LPARAM) -> BOOL {
                        let st = &mut *(l.0 as *mut (u32, u32));
                        let cp = window_pid(c);
                        if cp != 0 && cp != st.0 {
                            st.1 = cp;
                            return false.into();
                        }
                        true.into()
                    }
                    let _ = EnumChildWindows(Some(h), Some(each_child), LPARAM(&mut inner as *mut _ as isize));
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
        if let Some(n) = display_name(&format!(r"shell:AppsFolder\{a}")) {
            return n;
        }
    }
    if let Some(e) = exe {
        if let Some(n) = display_name(e) {
            return n.trim_end_matches(".exe").to_string();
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

pub(crate) fn aumid_matches_exe_stem(aumid: &str, exe_stem: &str) -> bool {
    let stem = exe_stem.trim().to_ascii_lowercase();
    if stem.len() < 4 {
        return false;
    }
    if matches!(
        stem.as_str(),
        "app" | "host" | "main" | "client" | "launcher" | "update" | "runtime" | "helper" | "shell" | "windows"
    ) {
        return false;
    }
    let a = aumid.to_ascii_lowercase();
    a == stem
        || a.split(|c: char| !c.is_ascii_alphanumeric())
            .any(|tok| !tok.is_empty() && tok == stem)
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
            // Token-anchored match for Electron / Squirrel / Edge AUMIDs against exe stems
            if let (Some(ref a1), Some(n2)) = (&self.aumid, file_name_lower(we)) {
                let stem = n2.trim_end_matches(".exe");
                if aumid_matches_exe_stem(a1, stem) {
                    return true;
                }
            }
        }
        false
    }
}

// ---- Actions & Native Win11 Panel Triggers

fn system32_tool_path(name: &str) -> String {
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_string());
    let cand = std::path::PathBuf::from(&root).join("System32").join(name);
    if cand.is_file() {
        return cand.to_string_lossy().into_owned();
    }
    let win_cand = std::path::PathBuf::from(&root).join(name);
    if win_cand.is_file() {
        return win_cand.to_string_lossy().into_owned();
    }
    let fallback = std::path::PathBuf::from(r"C:\Windows\System32").join(name);
    if fallback.is_file() {
        return fallback.to_string_lossy().into_owned();
    }
    name.to_string()
}

pub(crate) fn resolve_safe_launch(target: &str) -> Option<(String, Option<String>)> {
    let t = target.trim();
    if t.is_empty() || is_unc_path(t) || t.chars().any(|c| c.is_control()) {
        return None;
    }
    let lower = t.to_ascii_lowercase();
    if lower.starts_with("shell:") {
        if t.contains('"')
            || t.contains(';')
            || t.contains('&')
            || t.contains('|')
            || t.contains('<')
            || t.contains('>')
            || t.contains('`')
        {
            return None;
        }
        let explorer = system32_tool_path("explorer.exe");
        return Some((explorer, Some(format!("\"{t}\""))));
    }
    if lower.starts_with("ms-settings:") {
        if t.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, ':' | '-' | '_' | '/' | '?' | '=' | '&'))
        {
            return Some((t.to_string(), None));
        }
        return None;
    }
    if !t.contains(['\\', '/', ':']) {
        match lower.as_str() {
            "explorer.exe" | "taskmgr.exe" | "devmgmt.msc" | "diskmgmt.msc" | "shutdown.exe" => {
                return Some((system32_tool_path(&lower), None));
            }
            "wt.exe" => {
                if let Ok(local) = std::env::var("LOCALAPPDATA") {
                    let wt = std::path::PathBuf::from(local)
                        .join("Microsoft")
                        .join("WindowsApps")
                        .join("wt.exe");
                    if wt.is_file() {
                        return Some((wt.to_string_lossy().into_owned(), None));
                    }
                }
                return Some(("wt.exe".to_string(), None));
            }
            _ => {}
        }
    }
    if std::path::Path::new(t).exists() {
        return Some((t.to_string(), None));
    }
    None
}

pub fn launch(target: &str) {
    let Some((file, args)) = resolve_safe_launch(target) else {
        return;
    };
    unsafe {
        let open = wide("open");
        let f = wide(&file);
        let a = args.as_deref().map(wide);
        ShellExecuteW(
            None,
            PCWSTR(open.as_ptr()),
            PCWSTR(f.as_ptr()),
            a.as_ref().map_or(PCWSTR::null(), |v| PCWSTR(v.as_ptr())),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
    }
}

pub fn launch_elevated(target: &str) {
    let Some((file, args)) = resolve_safe_launch(target) else {
        return;
    };
    unsafe {
        let verb = wide("runas");
        let f = wide(&file);
        let a = args.as_deref().map(wide);
        ShellExecuteW(
            None,
            PCWSTR(verb.as_ptr()),
            PCWSTR(f.as_ptr()),
            a.as_ref().map_or(PCWSTR::null(), |v| PCWSTR(v.as_ptr())),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
    }
}

fn raise_window(h: HWND) {
    unsafe {
        let _ = SetWindowPos(
            h,
            Some(HWND_TOP),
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
            let _ = PostMessageW(Some(h), WM_SYSCOMMAND, WPARAM(SC_MINIMIZE as usize), LPARAM(0));
            return;
        }
        if IsIconic(h).as_bool() {
            if !ShowWindowAsync(h, SW_RESTORE).as_bool() {
                let _ = PostMessageW(Some(h), WM_SYSCOMMAND, WPARAM(SC_RESTORE as usize), LPARAM(0));
            }
        }
        focus_window_reliable(h);
    }
}

pub fn close_window(h: HWND) {
    unsafe {
        let _ = PostMessageW(Some(h), WM_CLOSE, WPARAM(0), LPARAM(0));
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

pub fn launch_with_args(exe: &str, args: &str) {
    let exe_t = exe.trim();
    if exe_t.is_empty() || is_unc_path(exe_t) || exe_t.chars().any(|c| c.is_control()) {
        return;
    }
    let resolved = if !exe_t.contains(['\\', '/', ':']) {
        system32_tool_path(exe_t)
    } else {
        exe_t.to_string()
    };
    unsafe {
        let open = wide("open");
        let e = wide(&resolved);
        let a = wide(args);
        ShellExecuteW(
            None,
            PCWSTR(open.as_ptr()),
            PCWSTR(e.as_ptr()),
            PCWSTR(a.as_ptr()),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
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
    launch_with_args(&system32_tool_path("shutdown.exe"), "/r /t 0");
}

pub fn shutdown_pc() {
    launch_with_args(&system32_tool_path("shutdown.exe"), "/s /t 0");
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

const MAX_LNK_ICON_DEPTH: u8 = 3;

/// Extract crisp premultiplied BGRA app icon at exact physical size `target_px` via single-pass Lanczos-3 resampling.
pub fn extract_icon(parsing: &str, target_px: u32) -> Option<Pixmap> {
    if is_unc_path(parsing) {
        return None;
    }
    // Request native 256px frame so .exe/.ico files yield their original PNG layer instead of GDI-upscaled 48px
    let raw = extract_icon_hi_res(parsing, target_px.max(256), 0)?;
    if raw.width() == target_px && raw.height() == target_px {
        return Some(raw);
    }
    crate::draw::resize_lanczos3(&raw, target_px, target_px).or(Some(raw))
}

fn extract_icon_hi_res(parsing: &str, ask_px: u32, depth: u8) -> Option<Pixmap> {
    if depth > MAX_LNK_ICON_DEPTH || is_unc_path(parsing) {
        return None;
    }
    unsafe {
        let w = wide(parsing);
        let item: IShellItem = SHCreateItemFromParsingName(PCWSTR(w.as_ptr()), None).ok()?;
        if let Some(pm) = resource_icon(&item, parsing, ask_px) {
            return Some(pm);
        }
        if depth < MAX_LNK_ICON_DEPTH && parsing.to_ascii_lowercase().ends_with(".lnk") {
            if let Some(exe) = link_target(parsing).filter(|e| {
                !is_unc_path(e)
                    && !e.eq_ignore_ascii_case(parsing)
                    && std::path::Path::new(e).is_file()
            }) {
                if let Some(pm) = extract_icon_hi_res(&exe, ask_px, depth + 1) {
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
        let _ = DeleteObject(hbm.into());
        pm
    }
}

unsafe fn resource_icon(item: &IShellItem, parsing: &str, max_px: u32) -> Option<Pixmap> {
    let x: IExtractIconW = item.BindToHandler(None, &BHID_SFUIObject).ok()?;
    let mut buf = [0u16; 1024];
    let (mut idx, mut flags) = (0i32, 0u32);
    x.GetIconLocation(0, &mut buf, &mut idx, &mut flags).ok()?;
    let loc = from_wide(&buf);
    if is_unc_path(&loc) {
        return None;
    }
    let lower = loc.to_ascii_lowercase();
    if let Some(cut) = lower.rfind(".png") {
        let base = &loc[..cut + 4];
        if let Some(best) = best_mrt_png(base, max_px).or_else(|| std::path::Path::new(base).is_file().then(|| base.to_string())) {
            return decode_image_file(&best, max_px);
        }
    }
    if !(lower.ends_with(".exe") || lower.ends_with(".dll") || lower.ends_with(".ico")) {
        return None;
    }
    if (flags & GIL_NOTFILENAME) != 0 {
        let target = parsing.strip_prefix(r"shell:AppsFolder\").unwrap_or(parsing);
        if !lower.ends_with(".exe")
            || !(loc.eq_ignore_ascii_case(target)
                || link_target(parsing).is_some_and(|exe| loc.eq_ignore_ascii_case(&exe)))
        {
            return None;
        }
        idx = 0;
    }
    let px = max_px.clamp(32, 256);
    let mut hicon = HICON::default();
    let res = SHDefExtractIconW(PCWSTR(buf.as_ptr()), idx, 0, Some(&mut hicon), None, px);
    if hicon.0.is_null() {
        return None;
    }
    let pm = res.ok().ok().and_then(|_| hicon_native_pixmap(hicon, px));
    let _ = DestroyIcon(hicon);
    pm
}

fn best_mrt_png(png: &str, want: u32) -> Option<String> {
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
        let quals = n.get(stem.len() + 1..n.len() - 4).unwrap_or("");
        let parse_num = |key: &str| -> Option<u32> {
            let i = quals.find(key)? + key.len();
            quals[i..].chars().take_while(|c| c.is_ascii_digit()).collect::<String>().parse().ok()
        };
        let sz = parse_num("targetsize-").or_else(|| parse_num("scale-").map(|s| 44 * s / 100)).unwrap_or(44);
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
    if is_unc_path(path) || max_px == 0 {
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
        if w == 0 || h == 0 || w > 16_384 || h > 16_384 {
            return None;
        }
        let s = (max_px.min(2048) as f64 / w.max(h) as f64).min(1.0);
        let dw = ((w as f64 * s).round() as u32).clamp(1, 2048);
        let dh = ((h as f64 * s).round() as u32).clamp(1, 2048);
        let stride = dw.checked_mul(4)?;
        let total = (dw as usize).checked_mul(dh as usize)?.checked_mul(4)?;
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
        let mut v = vec![0u8; total];
        cv.CopyPixels(std::ptr::null(), stride, &mut v).ok()?;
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
            if GetObjectW(color.into(), size_of::<BITMAP>() as i32, Some(&mut bm as *mut _ as *mut c_void)) != 0
                && bm.bmWidth > 0
                && bm.bmHeight != 0
                && bm.bmBitsPixel == 32
            {
                let w = bm.bmWidth as u32;
                let ht = bm.bmHeight.unsigned_abs();
                if w <= 256 && ht <= 256 {
                    let dc = CreateCompatibleDC(None);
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
                        let mut raw = vec![0u8; (w * ht * 4) as usize];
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
                        if lines > 0 && raw.chunks_exact(4).any(|p| p[3] != 0) {
                            // Convert straight BGRA to premultiplied BGRA cleanly
                            for p in raw.chunks_exact_mut(4) {
                                let a = p[3] as u32;
                                p[0] = ((p[0] as u32 * a + 127) / 255) as u8;
                                p[1] = ((p[1] as u32 * a + 127) / 255) as u8;
                                p[2] = ((p[2] as u32 * a + 127) / 255) as u8;
                            }
                            Pixmap::from_vec(raw, IntSize::from_wh(w, ht)?)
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
            let _ = DeleteObject(color.into());
        }
        if !mask.is_invalid() {
            let _ = DeleteObject(mask.into());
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
                if GetObjectW(ii.hbmColor.into(), size_of::<BITMAP>() as i32, Some(&mut bm as *mut _ as *mut c_void)) != 0
                    && bm.bmWidth > 0
                    && bm.bmHeight != 0
                {
                    dims = Some((bm.bmWidth as u32, bm.bmHeight.unsigned_abs()));
                }
            }
            if !ii.hbmColor.is_invalid() {
                let _ = DeleteObject(ii.hbmColor.into());
            }
            if !ii.hbmMask.is_invalid() {
                let _ = DeleteObject(ii.hbmMask.into());
            }
            dims
        } else {
            None
        }
    }
    .unwrap_or((fallback, fallback));
    hicon_to_pixmap(h, w.clamp(16, 256), ht.clamp(16, 256))
}

pub fn hicon_to_pixmap(h: HICON, w: u32, ht: u32) -> Option<Pixmap> {
    if h.0.is_null() || w == 0 || ht == 0 || w > 1024 || ht > 1024 {
        return None;
    }
    let byte_len = (w as usize).checked_mul(ht as usize)?.checked_mul(4)?;
    let draw = |bg: u8| -> Option<Vec<u8>> {
        unsafe {
            let dc = CreateCompatibleDC(None);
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
            let Ok(bmp) = CreateDIBSection(Some(dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) else {
                let _ = DeleteDC(dc);
                return None;
            };
            if bits.is_null() {
                let _ = DeleteObject(bmp.into());
                let _ = DeleteDC(dc);
                return None;
            }
            let old = SelectObject(dc, bmp.into());
            let v = if !old.is_invalid() {
                std::ptr::write_bytes(bits as *mut u8, bg, byte_len);
                let ok = DrawIconEx(dc, 0, 0, h, w as i32, ht as i32, 0, None, DI_NORMAL).is_ok();
                let _ = GdiFlush();
                let buf = std::slice::from_raw_parts(bits as *const u8, byte_len).to_vec();
                SelectObject(dc, old);
                ok.then_some(buf)
            } else {
                None
            };
            let _ = DeleteObject(bmp.into());
            let _ = DeleteDC(dc);
            v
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
    let mut bm = BITMAP::default();
    if GetObjectW(hbm.into(), size_of::<BITMAP>() as i32, Some(&mut bm as *mut _ as *mut c_void)) == 0
        || bm.bmWidth <= 0
        || bm.bmHeight == 0
    {
        return None;
    }
    let w = bm.bmWidth as usize;
    let h = bm.bmHeight.unsigned_abs() as usize;
    if w > 4096 || h > 4096 {
        return None;
    }
    let row_bytes = w.checked_mul(4)?;
    let total_bytes = row_bytes.checked_mul(h)?;
    let mut v = vec![0u8; total_bytes];

    if !bm.bmBits.is_null() && bm.bmBitsPixel == 32 && bm.bmWidthBytes > 0 {
        let stride = bm.bmWidthBytes as usize;
        if stride < row_bytes || stride.checked_mul(h).is_none() {
            return None;
        }
        let src = bm.bmBits as *const u8;
        for y in 0..h {
            let sy = if bm.bmHeight > 0 { h - 1 - y } else { y };
            std::ptr::copy_nonoverlapping(src.add(sy * stride), v.as_mut_ptr().add(y * row_bytes), row_bytes);
        }
    } else {
        // Fallback for device-dependent or non-32bpp HBITMAPs via GetDIBits
        let dc = CreateCompatibleDC(None);
        if dc.0.is_null() {
            return None;
        }
        let mut bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w as i32,
                biHeight: -(h as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let lines = GetDIBits(
            dc,
            hbm,
            0,
            h as u32,
            Some(v.as_mut_ptr() as *mut c_void),
            &mut bmi,
            DIB_RGB_COLORS,
        );
        let _ = DeleteDC(dc);
        if lines <= 0 {
            return None;
        }
    }

    let has_alpha = v.chunks_exact(4).any(|p| p[3] != 0);
    let has_rgb = v.chunks_exact(4).any(|p| p[0] != 0 || p[1] != 0 || p[2] != 0);
    if !has_alpha && has_rgb {
        for p in v.chunks_exact_mut(4) {
            p[3] = 255;
        }
    } else {
        for p in v.chunks_exact_mut(4) {
            let a = p[3];
            p[0] = p[0].min(a);
            p[1] = p[1].min(a);
            p[2] = p[2].min(a);
        }
    }
    Pixmap::from_vec(v, IntSize::from_wh(w as u32, h as u32)?)
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn unc_path_filter_blocks_remote_shares_but_allows_local_extended_paths() {
        assert!(is_unc_path(r"\\evil.example\share\app.exe"));
        assert!(is_unc_path("//evil.example/share/app.exe"));
        assert!(is_unc_path(r"\\?\UNC\evil.example\share\app.exe"));
        assert!(!is_unc_path(r"\\?\C:\Program Files\App\app.exe"));
        assert!(!is_unc_path(r"C:\Windows\System32\notepad.exe"));
        assert!(!is_unc_path(r"shell:AppsFolder\Microsoft.Windows.Explorer"));
    }

    #[test]
    fn pidl_validator_accepts_well_formed_and_rejects_truncated_buffers() {
        // Two valid SHITEMID records (len 4 + len 6) + 2-byte zero terminator
        let valid = [4, 0, 0xAA, 0xBB, 6, 0, 1, 2, 3, 4, 0, 0];
        assert!(validate_pidl_bytes(&valid));
        // Empty / terminator-only
        assert!(!validate_pidl_bytes(&[]));
        assert!(!validate_pidl_bytes(&[0, 0]));
        // Truncated item length claims 20 bytes inside a 4-byte slice
        assert!(!validate_pidl_bytes(&[20, 0, 0xAA, 0xBB]));
        // Invalid cb == 1 (smaller than 2-byte header)
        assert!(!validate_pidl_bytes(&[1, 0, 0, 0]));
    }

    #[test]
    fn aumid_stem_matching_is_token_anchored() {
        assert!(aumid_matches_exe_stem("com.squirrel.Discord.Discord", "Discord"));
        assert!(aumid_matches_exe_stem("SpotifyAB.SpotifyMusic_zpdnekdrzrea0!Spotify", "spotify"));
        assert!(aumid_matches_exe_stem("MSEdge", "msedge"));
        // Reject unanchored substrings and generic/short stems
        assert!(!aumid_matches_exe_stem("WhatsAppDesktop", "app"));
        assert!(!aumid_matches_exe_stem("com.example.VSCodium", "code"));
        assert!(!aumid_matches_exe_stem("Microsoft.WindowsTerminal", "win"));
    }

    #[test]
    fn safe_launch_blocks_unc_and_arg_injection_while_resolving_system_tools() {
        assert!(resolve_safe_launch(r"\\attacker\share\evil.exe").is_none());
        assert!(resolve_safe_launch("shell:AppsFolder\\App\" & calc.exe").is_none());
        assert!(resolve_safe_launch("ms-settings:wifi;calc").is_none());
        assert_eq!(
            resolve_safe_launch("ms-settings:network-wifi"),
            Some(("ms-settings:network-wifi".to_string(), None))
        );
        let (exp, arg) = resolve_safe_launch(r"shell:AppsFolder\Microsoft.Windows.Explorer").unwrap();
        assert!(exp.to_ascii_lowercase().ends_with("explorer.exe"));
        assert_eq!(arg.as_deref(), Some(r#""shell:AppsFolder\Microsoft.Windows.Explorer""#));
    }
}
