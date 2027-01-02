//! Process control & on-demand UAC elevation helpers (asInvoker-safe with clean AccessDenied feedback).

use std::collections::{HashMap, HashSet};
use std::fs;
use std::os::windows::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::sync::LazyLock;

use windows::core::{w, GUID, HRESULT, PCSTR, PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_INVALID_PARAMETER, FILETIME, HANDLE};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, DeleteDC, DeleteObject, GetDIBits, BITMAP, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS,
};
use windows::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows::Win32::System::Registry::{
    RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_LOCAL_MACHINE, KEY_READ, KEY_WOW64_32KEY, KEY_WOW64_64KEY,
    REG_EXPAND_SZ, REG_SAM_FLAGS, REG_SZ, REG_VALUE_TYPE,
};
use windows::Win32::System::SystemInformation::{
    GetSystemWindowsDirectoryW, GlobalMemoryStatusEx, MEMORYSTATUSEX,
};
use windows::Win32::System::Threading::{
    CreateProcessW, GetCurrentProcess, GetPriorityClass, GetProcessTimes, OpenProcess, OpenProcessToken,
    ProcessPowerThrottling, QueryFullProcessImageNameW, ResumeThread, SetPriorityClass, SetProcessAffinityMask,
    SetProcessInformation, TerminateProcess, ABOVE_NORMAL_PRIORITY_CLASS, BELOW_NORMAL_PRIORITY_CLASS,
    CREATE_SUSPENDED, DEBUG_ONLY_THIS_PROCESS, HIGH_PRIORITY_CLASS, IDLE_PRIORITY_CLASS, NORMAL_PRIORITY_CLASS,
    PROCESS_ACCESS_RIGHTS, PROCESS_CREATION_FLAGS, PROCESS_INFORMATION, PROCESS_NAME_WIN32,
    PROCESS_POWER_THROTTLING_CURRENT_VERSION, PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
    PROCESS_POWER_THROTTLING_STATE, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SET_INFORMATION, PROCESS_SET_QUOTA,
    PROCESS_SUSPEND_RESUME, PROCESS_TERMINATE, REALTIME_PRIORITY_CLASS, STARTUPINFOW,
};
use windows::Win32::UI::Shell::{
    FOLDERID_ProgramFiles, FOLDERID_ProgramFilesX64, FOLDERID_ProgramFilesX86, SHGetFileInfoW, SHGetKnownFolderPath,
    ShellExecuteW, KF_FLAG_DEFAULT, SHFILEINFOW, SHGFI_ICON, SHGFI_SMALLICON,
};
use windows::Win32::UI::WindowsAndMessaging::{DestroyIcon, GetIconInfo, ICONINFO, SW_SHOWNORMAL};

const CF_UNICODETEXT: u32 = 13;
const GMEM_MOVEABLE: u32 = 0x0002;

#[link(name = "kernel32")]
extern "system" {
    fn DebugSetProcessKillOnExit(kill_on_exit: i32) -> i32;
    fn DebugActiveProcessStop(dw_process_id: u32) -> i32;
    fn GlobalAlloc(u_flags: u32, dw_bytes: usize) -> *mut core::ffi::c_void;
    fn GlobalLock(h_mem: *mut core::ffi::c_void) -> *mut core::ffi::c_void;
    fn GlobalUnlock(h_mem: *mut core::ffi::c_void) -> i32;
    fn GlobalFree(h_mem: *mut core::ffi::c_void) -> *mut core::ffi::c_void;
}

#[link(name = "user32")]
extern "system" {
    fn OpenClipboard(hwnd_new_owner: *mut core::ffi::c_void) -> i32;
    fn EmptyClipboard() -> i32;
    fn SetClipboardData(u_format: u32, h_mem: *mut core::ffi::c_void) -> *mut core::ffi::c_void;
    fn CloseClipboard() -> i32;
}

use crate::process::{is_windows_system_process, ProcessEntry};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActionResult {
    Ok,
    AccessDenied,
    NotFound,
    Failed,
}

fn wide_z(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// Returns `true` if the current process already holds an elevated administrator token.
pub fn is_elevated() -> bool {
    unsafe {
        let mut tok = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut tok).is_err() {
            return false;
        }
        let mut elev = TOKEN_ELEVATION::default();
        let mut ret = 0u32;
        let ok = GetTokenInformation(
            tok,
            TokenElevation,
            Some(&mut elev as *mut _ as *mut _),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret,
        )
        .is_ok();
        let _ = CloseHandle(tok);
        ok && elev.TokenIsElevated != 0
    }
}

/// `ShellExecuteW` indicates success when its returned `HINSTANCE` cast to `isize` is strictly `> 32`.
pub(crate) fn shell_execute_succeeded(ret: isize) -> bool {
    ret > 32
}

/// Returns `true` when `h` is neither null nor `INVALID_HANDLE_VALUE`.
pub(crate) fn is_valid_win32_handle(h: HANDLE) -> bool {
    !h.is_invalid() && !h.0.is_null()
}

/// Resolve a trusted, non-user-writable working directory (`%SystemRoot%\System32`) under `system_root`.
pub(crate) fn resolve_safe_working_dir(system_root: &Path) -> PathBuf {
    system_root.join("System32")
}

/// Resolve the process-safe working directory (`%SystemRoot%\System32`) so launched children never
/// inherit an untrusted CWD (e.g. Downloads or Temp).
pub(crate) fn safe_working_dir() -> PathBuf {
    resolve_safe_working_dir(&resolve_system_root())
}

/// RAII guard ensuring `PROCESS_INFORMATION` handles (`hThread`, `hProcess`) are closed on every path.
struct ProcessInfoGuard(PROCESS_INFORMATION);

impl Drop for ProcessInfoGuard {
    fn drop(&mut self) {
        unsafe {
            if is_valid_win32_handle(self.0.hThread) {
                let _ = CloseHandle(self.0.hThread);
            }
            if is_valid_win32_handle(self.0.hProcess) {
                let _ = CloseHandle(self.0.hProcess);
            }
        }
    }
}

/// Relaunch the current binary elevated via UAC (`runas`). Returns `true` if elevation launch succeeded.
pub fn relaunch_elevated(extra_args: &str) -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let wexe = wide_z(&exe.to_string_lossy());
    let wargs = wide_z(extra_args);
    let wdir = wide_z(&safe_working_dir().to_string_lossy());
    let r = unsafe {
        ShellExecuteW(
            None,
            w!("runas"),
            PCWSTR(wexe.as_ptr()),
            if extra_args.is_empty() {
                PCWSTR::null()
            } else {
                PCWSTR(wargs.as_ptr())
            },
            PCWSTR(wdir.as_ptr()),
            SW_SHOWNORMAL,
        )
    };
    shell_execute_succeeded(r.0 as isize)
}

/// Resolve `%SystemRoot%` via `GetSystemWindowsDirectoryW` with safe fallback.
fn resolve_system_root() -> PathBuf {
    let mut buf = [0u16; 260];
    let len = unsafe { GetSystemWindowsDirectoryW(Some(&mut buf)) } as usize;
    if len > 0 && len < buf.len() {
        return PathBuf::from(String::from_utf16_lossy(&buf[..len]));
    }
    if let Some(root) = std::env::var_os("SystemRoot") {
        if !root.is_empty() {
            return PathBuf::from(root);
        }
    }
    PathBuf::from(r"C:\Windows")
}

/// Join a system-relative executable path under `system_root` (e.g. `System32\taskmgr.exe`).
pub(crate) fn resolve_windows_exe(system_root: &Path, rel: &str) -> PathBuf {
    system_root.join(rel)
}

const TASKMGR_IFEO_SUBKEY: PCWSTR =
    w!(r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\Image File Execution Options\Taskmgr.exe");
const IFEO_DEBUGGER_VALUE: PCWSTR = w!("Debugger");
const TRUSTED_IFEO_SHIM_FILENAME: &str = "macdock-ifeo-shim.exe";
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;

/// Microsoft's documented anti-recursion creation flags for launching an IFEO-intercepted binary:
/// spawn suspended with `DEBUG_ONLY_THIS_PROCESS`, detach debugger, then resume.
pub(crate) const ANTI_RECURSION_CREATION_FLAGS: PROCESS_CREATION_FLAGS =
    PROCESS_CREATION_FLAGS(CREATE_SUSPENDED.0 | DEBUG_ONLY_THIS_PROCESS.0);

fn read_taskmgr_ifeo_debugger_in_view(view: REG_SAM_FLAGS) -> Option<String> {
    const MAX_DEBUGGER_BYTES: u32 = 64 * 1024;
    unsafe {
        let mut hk = HKEY::default();
        if RegOpenKeyExW(HKEY_LOCAL_MACHINE, TASKMGR_IFEO_SUBKEY, 0, KEY_READ | view, &mut hk).is_err() {
            return None;
        }
        let mut val_type = REG_VALUE_TYPE::default();
        let mut byte_len = 0u32;
        let query_sz = RegQueryValueExW(
            hk,
            IFEO_DEBUGGER_VALUE,
            None,
            Some(&mut val_type),
            None,
            Some(&mut byte_len),
        );
        let result = if query_sz.is_ok()
            && (val_type == REG_SZ || val_type == REG_EXPAND_SZ)
            && (2..=MAX_DEBUGGER_BYTES).contains(&byte_len)
        {
            let mut buf = vec![0u16; (byte_len as usize).div_ceil(2)];
            let mut actual_len = (buf.len() * 2) as u32;
            if RegQueryValueExW(
                hk,
                IFEO_DEBUGGER_VALUE,
                None,
                Some(&mut val_type),
                Some(buf.as_mut_ptr().cast::<u8>()),
                Some(&mut actual_len),
            )
            .is_ok()
                && (val_type == REG_SZ || val_type == REG_EXPAND_SZ)
            {
                let u16_len = (actual_len as usize / 2).min(buf.len());
                buf.truncate(u16_len);
                while buf.last() == Some(&0) {
                    buf.pop();
                }
                let val = String::from_utf16_lossy(&buf).trim().to_string();
                if val.is_empty() {
                    None
                } else {
                    Some(val)
                }
            } else {
                None
            }
        } else {
            None
        };
        let _ = RegCloseKey(hk);
        result
    }
}

/// Returns the non-empty HKLM IFEO `Debugger` value for `Taskmgr.exe` (native 64-bit view first,
/// then WOW6432 view), or `None` when IFEO interception is not active.
fn query_taskmgr_ifeo_debugger() -> Option<String> {
    read_taskmgr_ifeo_debugger_in_view(KEY_WOW64_64KEY)
        .or_else(|| read_taskmgr_ifeo_debugger_in_view(KEY_WOW64_32KEY))
}

fn extract_debugger_exe_token(raw: &str) -> Option<&str> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if let Some(rest) = s.strip_prefix('"') {
        let (quoted, _) = rest.split_once('"')?;
        let token = quoted.trim();
        return (!token.is_empty()).then_some(token);
    }
    if s.contains('"') {
        return None;
    }
    let lower = s.to_ascii_lowercase();
    if lower.ends_with(".exe") {
        return Some(s);
    }
    let mut search_from = 0usize;
    while let Some(tail) = lower.get(search_from..) {
        let Some(rel_idx) = tail.find(".exe") else {
            break;
        };
        let Some(end) = search_from.checked_add(rel_idx).and_then(|idx| idx.checked_add(4)) else {
            break;
        };
        if let Some(after) = s.get(end..) {
            if after.chars().next().is_some_and(|ch| ch.is_ascii_whitespace()) {
                return s.get(..end);
            }
        }
        search_from = end;
    }
    None
}

fn normalize_windows_path_lower(path: &Path) -> String {
    let raw = path.to_string_lossy().replace('/', "\\");
    let stripped = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
    stripped.trim_end_matches('\\').to_ascii_lowercase()
}

fn is_under_root_strict(norm_path: &str, norm_root: &str) -> bool {
    if norm_root.is_empty() {
        return false;
    }
    norm_path
        .strip_prefix(norm_root)
        .is_some_and(|rest| rest.starts_with('\\'))
}

fn is_local_drive_abs_path(s: &str) -> bool {
    let bytes = s.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
}

fn resolve_known_folder_path(rfid: &GUID) -> Option<PathBuf> {
    unsafe {
        let raw = SHGetKnownFolderPath(rfid, KF_FLAG_DEFAULT, None).ok()?;
        let path_str = raw.to_string().ok();
        CoTaskMemFree(Some(raw.0.cast()));
        let s = path_str?;
        if is_local_drive_abs_path(&s) {
            Some(PathBuf::from(s))
        } else {
            None
        }
    }
}

pub(crate) fn collect_trusted_program_roots(resolved: impl IntoIterator<Item = Option<PathBuf>>) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let mut seen = HashSet::new();
    for root in resolved.into_iter().flatten() {
        let raw = root.to_string_lossy();
        if !is_local_drive_abs_path(&raw) {
            continue;
        }
        let norm = normalize_windows_path_lower(&root);
        if !norm.is_empty() && seen.insert(norm) {
            roots.push(root);
        }
    }
    if roots.is_empty() {
        roots.push(PathBuf::from(r"C:\Program Files"));
        roots.push(PathBuf::from(r"C:\Program Files (x86)"));
    }
    roots
}

fn default_trusted_program_roots() -> Vec<PathBuf> {
    collect_trusted_program_roots([
        resolve_known_folder_path(&FOLDERID_ProgramFiles),
        resolve_known_folder_path(&FOLDERID_ProgramFilesX86),
        resolve_known_folder_path(&FOLDERID_ProgramFilesX64),
    ])
}

fn is_path_under_allowed_roots(norm_path: &str, allowed_roots: &[PathBuf]) -> bool {
    allowed_roots.iter().any(|root| {
        let root_norm = normalize_windows_path_lower(root);
        if is_under_root_strict(norm_path, &root_norm) {
            return true;
        }
        if let Ok(canon_root) = fs::canonicalize(root) {
            let canon_norm = normalize_windows_path_lower(&canon_root);
            if is_under_root_strict(norm_path, &canon_norm) {
                return true;
            }
        }
        false
    })
}

/// Parses and validates an HKLM IFEO `Debugger` value against `allowed_roots`.
/// Accepts only a local drive-letter absolute path (quoted or unquoted) under an ACL-protected
/// `Program Files` root pointing specifically to `macdock-ifeo-shim.exe`, rejecting UNC paths,
/// path traversal (`..` / `.`), environment expansion (`%`), control chars, and non-shim targets.
pub(crate) fn parse_trusted_ifeo_shim_path_with_roots(
    raw_debugger: &str,
    allowed_roots: &[PathBuf],
) -> Option<PathBuf> {
    let token = extract_debugger_exe_token(raw_debugger)?;
    if token.chars().any(|c| c.is_control() || c == '"' || c == '%') {
        return None;
    }
    if token.starts_with(r"\\") || token.starts_with("//") || !is_local_drive_abs_path(token) {
        return None;
    }
    if token.split(['\\', '/']).any(|seg| seg == "." || seg == "..") {
        return None;
    }
    let path = Path::new(token);
    if !path.is_absolute() {
        return None;
    }
    for comp in path.components() {
        if matches!(comp, Component::ParentDir | Component::CurDir) {
            return None;
        }
    }
    let file_name = path.file_name()?.to_str()?;
    if !file_name.eq_ignore_ascii_case(TRUSTED_IFEO_SHIM_FILENAME) {
        return None;
    }
    let norm = normalize_windows_path_lower(path);
    if norm.contains(r"\users\")
        || norm.contains(r"\appdata\")
        || norm.contains(r"\temp\")
        || norm.contains(r"\programdata\")
    {
        return None;
    }
    if !is_path_under_allowed_roots(&norm, allowed_roots) {
        return None;
    }
    Some(path.to_path_buf())
}

fn is_reparse_point(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|m| (m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0)
        .unwrap_or(true)
}

/// Validates an IFEO `Debugger` value both syntactically and on disk (must be an existing regular
/// non-reparse-point `macdock-ifeo-shim.exe` whose canonical target remains under `Program Files`).
fn resolve_trusted_ifeo_shim_on_disk(raw_debugger: &str) -> Option<PathBuf> {
    let allowed = default_trusted_program_roots();
    let path = parse_trusted_ifeo_shim_path_with_roots(raw_debugger, &allowed)?;
    let meta = fs::symlink_metadata(&path).ok()?;
    if !meta.is_file() || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
        return None;
    }
    if let Some(parent) = path.parent() {
        if is_reparse_point(parent) {
            return None;
        }
    }
    let canon = fs::canonicalize(&path).ok()?;
    let canon_name = canon.file_name()?.to_str()?;
    if !canon_name.eq_ignore_ascii_case(TRUSTED_IFEO_SHIM_FILENAME) {
        return None;
    }
    let canon_norm = normalize_windows_path_lower(&canon);
    if canon_norm.contains(r"\users\")
        || canon_norm.contains(r"\appdata\")
        || canon_norm.contains(r"\temp\")
        || canon_norm.contains(r"\programdata\")
    {
        return None;
    }
    if !is_path_under_allowed_roots(&canon_norm, &allowed) {
        return None;
    }
    Some(path)
}

/// Extract the Win32 error code from a `windows::core::HRESULT` (e.g. `0x8007_02E4` -> `740`)
/// without relying on a subsequent `GetLastError()` call that cleanup APIs could clobber.
pub(crate) fn win32_error_from_hresult(hr: HRESULT) -> u32 {
    let raw = hr.0 as u32;
    if (raw & 0xFFFF_0000) == 0x8007_0000 {
        raw & 0x0000_FFFF
    } else {
        raw
    }
}

/// Classify an `OpenProcess` failure `HRESULT` captured directly by `windows::core::Error`
/// so intervening cleanup or RAII drops can never clobber `GetLastError()`.
pub(crate) fn classify_open_process_error(hr: HRESULT) -> ActionResult {
    if hr == ERROR_INVALID_PARAMETER.to_hresult() {
        ActionResult::NotFound
    } else {
        ActionResult::AccessDenied
    }
}

/// Spawns `%SystemRoot%\System32\taskmgr.exe` using Microsoft's documented IFEO anti-recursion
/// sequence (`CREATE_SUSPENDED | DEBUG_ONLY_THIS_PROCESS` -> `DebugSetProcessKillOnExit(FALSE)` ->
/// `DebugActiveProcessStop(pid)` -> `ResumeThread(hThread)`).
fn try_launch_stock_taskmgr_anti_recursion(exe_path: &Path) -> Result<(), u32> {
    let wexe = wide_z(&exe_path.to_string_lossy());
    let mut cmd_buf = wide_z(&format!("\"{}\"", exe_path.to_string_lossy()));
    let wdir = wide_z(&safe_working_dir().to_string_lossy());
    let si = STARTUPINFOW {
        cb: std::mem::size_of::<STARTUPINFOW>() as u32,
        ..Default::default()
    };
    let mut raw_pi = PROCESS_INFORMATION::default();

    unsafe {
        if let Err(err) = CreateProcessW(
            PCWSTR(wexe.as_ptr()),
            PWSTR(cmd_buf.as_mut_ptr()),
            None,
            None,
            false,
            ANTI_RECURSION_CREATION_FLAGS,
            None,
            PCWSTR(wdir.as_ptr()),
            &si,
            &mut raw_pi,
        ) {
            return Err(win32_error_from_hresult(err.code()));
        }
        let pi = ProcessInfoGuard(raw_pi);

        // Best-effort: prevent OS from killing taskmgr.exe if this process exits before detach.
        let _ = DebugSetProcessKillOnExit(0);
        let detached = DebugActiveProcessStop(pi.0.dwProcessId) != 0;
        let has_thread = is_valid_win32_handle(pi.0.hThread);
        let has_process = is_valid_win32_handle(pi.0.hProcess);
        let resumed = detached && has_thread && ResumeThread(pi.0.hThread) != u32::MAX;
        // Capture GetLastError() BEFORE TerminateProcess / CloseHandle can clobber it.
        let fail_err = if !resumed { GetLastError().0 } else { 0 };
        if !resumed && has_process {
            let _ = TerminateProcess(pi.0.hProcess, 1);
        }

        if resumed {
            Ok(())
        } else {
            Err(fail_err)
        }
    }
}

/// Launch stock Windows Task Manager (`%SystemRoot%\System32\taskmgr.exe`) via full trusted path.
///
/// When HKLM IFEO `Taskmgr.exe` `Debugger` is active, uses Microsoft's documented anti-recursion
/// `CreateProcessW(CREATE_SUSPENDED | DEBUG_ONLY_THIS_PROCESS)` launch so stock Task Manager opens
/// without looping back into `MacTaskMgr`. If `CreateProcessW` fails (e.g. `ERROR_ELEVATION_REQUIRED`
/// (740) when running unelevated), delegates to the validated `macdock-ifeo-shim.exe` via UAC
/// `ShellExecuteW("runas", ..., "--bypass-stock")` so the elevated shim opens stock Task Manager.
/// Returns `true` if stock Task Manager (or the elevated bypass shim) was launched successfully.
pub fn launch_stock_taskmgr() -> bool {
    let sys_root = resolve_system_root();
    let exe_path = resolve_windows_exe(&sys_root, r"System32\taskmgr.exe");
    let wdir = wide_z(&resolve_safe_working_dir(&sys_root).to_string_lossy());

    if let Some(debugger) = query_taskmgr_ifeo_debugger() {
        match try_launch_stock_taskmgr_anti_recursion(&exe_path) {
            Ok(()) => return true,
            Err(_last_err) => {
                // When unelevated, CreateProcessW on taskmgr.exe fails with ERROR_ELEVATION_REQUIRED (740).
                // For 740 or any failure while IFEO is active, fall back only to a validated
                // Program Files `macdock-ifeo-shim.exe --bypass-stock` elevated via UAC.
                if let Some(shim_path) = resolve_trusted_ifeo_shim_on_disk(&debugger) {
                    let wshim = wide_z(&shim_path.to_string_lossy());
                    let r = unsafe {
                        ShellExecuteW(
                            None,
                            w!("runas"),
                            PCWSTR(wshim.as_ptr()),
                            w!("--bypass-stock"),
                            PCWSTR(wdir.as_ptr()),
                            SW_SHOWNORMAL,
                        )
                    };
                    return shell_execute_succeeded(r.0 as isize);
                }
                return false;
            }
        }
    }

    let wexe = wide_z(&exe_path.to_string_lossy());
    let r = unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            PCWSTR(wexe.as_ptr()),
            PCWSTR::null(),
            PCWSTR(wdir.as_ptr()),
            SW_SHOWNORMAL,
        )
    };
    shell_execute_succeeded(r.0 as isize)
}

pub fn query_process_path(pid: u32) -> Option<String> {
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, windows::core::PWSTR(buf.as_mut_ptr()), &mut len)
            .is_ok();
        let _ = CloseHandle(h);
        if ok && len > 0 {
            let safe_len = (len as usize).min(buf.len());
            Some(String::from_utf16_lossy(&buf[..safe_len]))
        } else {
            None
        }
    }
}

/// Validate a process image path before interpolating into `explorer.exe /select,"<path>"`.
/// Accepts only a local drive-letter absolute file path (`C:\...`), rejecting UNC/device paths
/// (`\\...`, `//...`, `\\?\...`, `\\.\...`, `\??\...`), relative/flag-like inputs, `..`/`.`
/// traversal segments, embedded quotes (`"`), embedded commas (`,` — `explorer.exe` argument
/// delimiter), control characters, and trailing path separators that would escape the closing quote.
pub(crate) fn sanitize_explorer_select_path(path: &str) -> Option<&str> {
    if path.chars().any(|c| c == '"' || c == ',' || c.is_control()) {
        return None;
    }
    let trimmed = path.trim();
    if trimmed.is_empty()
        || trimmed.starts_with(r"\\")
        || trimmed.starts_with("//")
        || trimmed.starts_with(r"\??\")
        || !is_local_drive_abs_path(trimmed)
        || trimmed.ends_with('\\')
        || trimmed.ends_with('/')
    {
        return None;
    }
    if trimmed.split(['\\', '/']).any(|seg| seg == "." || seg == "..") {
        return None;
    }
    Some(trimmed)
}

/// Build the sanitized `explorer.exe` argument string `/select,"<path>"`.
pub(crate) fn build_explorer_select_args(path: &str) -> Option<String> {
    let safe_path = sanitize_explorer_select_path(path)?;
    Some(format!("/select,\"{safe_path}\""))
}

pub fn open_process_location(pid: u32) -> ActionResult {
    let Some(path) = query_process_path(pid) else {
        return ActionResult::AccessDenied;
    };
    let Some(arg) = build_explorer_select_args(&path) else {
        return ActionResult::Failed;
    };
    let sys_root = resolve_system_root();
    let explorer_path = resolve_windows_exe(&sys_root, "explorer.exe");
    let wexplorer = wide_z(&explorer_path.to_string_lossy());
    let warg = wide_z(&arg);
    let wdir = wide_z(&resolve_safe_working_dir(&sys_root).to_string_lossy());
    let r = unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            PCWSTR(wexplorer.as_ptr()),
            PCWSTR(warg.as_ptr()),
            PCWSTR(wdir.as_ptr()),
            SW_SHOWNORMAL,
        )
    };
    if shell_execute_succeeded(r.0 as isize) {
        ActionResult::Ok
    } else {
        ActionResult::Failed
    }
}

/// Read creation time (100ns ticks since 1601-01-01 UTC) from an already-open process handle.
unsafe fn handle_create_time(h: HANDLE) -> Option<u64> {
    let mut creation = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    GetProcessTimes(h, &mut creation, &mut exit, &mut kernel, &mut user).ok()?;
    Some(((creation.dwHighDateTime as u64) << 32) | (creation.dwLowDateTime as u64))
}

/// Compare an observed kernel process creation timestamp against an expected timestamp.
pub(crate) fn create_time_matches(actual: Option<u64>, expected: Option<u64>) -> bool {
    match expected {
        None => true,
        Some(exp) => actual == Some(exp),
    }
}

/// Open `pid` with `access` and, when `expected_create_time` is `Some`, verify `GetProcessTimes`
/// on the SAME open handle before returning it (eliminating PID-reuse TOCTOU windows).
unsafe fn open_process_verified(
    pid: u32,
    access: PROCESS_ACCESS_RIGHTS,
    expected_create_time: Option<u64>,
) -> Result<HANDLE, ActionResult> {
    let req_access = if expected_create_time.is_some() {
        access | PROCESS_QUERY_LIMITED_INFORMATION
    } else {
        access
    };
    let h = OpenProcess(req_access, false, pid).map_err(|err| classify_open_process_error(err.code()))?;
    if expected_create_time.is_some() && !create_time_matches(handle_create_time(h), expected_create_time) {
        let _ = CloseHandle(h);
        return Err(ActionResult::NotFound);
    }
    Ok(h)
}

pub fn terminate_process(pid: u32) -> ActionResult {
    terminate_process_verified(pid, None)
}

/// Terminate `pid`, optionally verifying its creation timestamp on the open handle to prevent PID-reuse TOCTOU.
pub fn terminate_process_verified(pid: u32, expected_create_time: Option<u64>) -> ActionResult {
    if is_protected_pid(pid) {
        return ActionResult::AccessDenied;
    }
    unsafe {
        let h = match open_process_verified(pid, PROCESS_TERMINATE, expected_create_time) {
            Ok(h) => h,
            Err(res) => return res,
        };
        let ok = TerminateProcess(h, 1).is_ok();
        let _ = CloseHandle(h);
        if ok {
            ActionResult::Ok
        } else {
            ActionResult::Failed
        }
    }
}

/// Enable or disable Windows 11 Efficiency Mode (EcoQoS + Idle priority) on a target process.
pub fn set_efficiency_mode(pid: u32, enable: bool) -> ActionResult {
    set_efficiency_mode_verified(pid, enable, None)
}

/// Enable or disable Efficiency Mode on `pid`, verifying creation time on the open handle when provided.
pub fn set_efficiency_mode_verified(pid: u32, enable: bool, expected_create_time: Option<u64>) -> ActionResult {
    if is_protected_pid(pid) {
        return ActionResult::AccessDenied;
    }
    unsafe {
        let h = match open_process_verified(pid, PROCESS_SET_INFORMATION, expected_create_time) {
            Ok(h) => h,
            Err(res) => return res,
        };
        let state = PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
            StateMask: if enable {
                PROCESS_POWER_THROTTLING_EXECUTION_SPEED
            } else {
                0
            },
        };
        let ok1 = SetProcessInformation(
            h,
            ProcessPowerThrottling,
            &state as *const _ as *const _,
            std::mem::size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        )
        .is_ok();
        let ok2 = SetPriorityClass(h, if enable { IDLE_PRIORITY_CLASS } else { NORMAL_PRIORITY_CLASS }).is_ok();
        let _ = CloseHandle(h);
        if ok1 || ok2 {
            ActionResult::Ok
        } else {
            ActionResult::Failed
        }
    }
}

type SetWsExFn = unsafe extern "system" fn(HANDLE, usize, usize, u32) -> i32;

static SET_PROCESS_WORKING_SET_SIZE_EX: LazyLock<Option<SetWsExFn>> = LazyLock::new(|| unsafe {
    let k32 = GetModuleHandleW(w!("kernel32.dll")).ok()?;
    let fp = GetProcAddress(k32, PCSTR(c"SetProcessWorkingSetSizeEx".as_ptr().cast::<u8>()))?;
    Some(std::mem::transmute::<unsafe extern "system" fn() -> isize, SetWsExFn>(fp))
});

/// Safely trim a single process's idle working set pages back to the OS standby list.
/// Returns `Some(reclaimed_bytes)` on success, or `None` if access denied / exited.
pub fn trim_process_memory(pid: u32) -> Option<u64> {
    trim_process_memory_verified(pid, None)
}

/// Safely trim a single process's idle working set pages back to the OS standby list,
/// verifying `expected_create_time_100ns` on the same open handle when provided (fails closed on mismatch).
pub fn trim_process_memory_verified(pid: u32, expected_create_time_100ns: Option<u64>) -> Option<u64> {
    if is_protected_pid(pid) {
        return None;
    }
    let set_ws = (*SET_PROCESS_WORKING_SET_SIZE_EX)?;
    unsafe {
        let h = open_process_verified(
            pid,
            PROCESS_SET_QUOTA | PROCESS_QUERY_LIMITED_INFORMATION,
            expected_create_time_100ns,
        )
        .ok()?;
        let mut before = PROCESS_MEMORY_COUNTERS::default();
        let has_before = GetProcessMemoryInfo(h, &mut before, std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32)
            .is_ok();
        let ok = set_ws(h, usize::MAX, usize::MAX, 0) != 0;
        let mut after = PROCESS_MEMORY_COUNTERS::default();
        let has_after = ok
            && GetProcessMemoryInfo(h, &mut after, std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32).is_ok();
        let _ = CloseHandle(h);
        if !ok {
            return None;
        }
        let reclaimed = if has_before && has_after {
            (before.WorkingSetSize as u64).saturating_sub(after.WorkingSetSize as u64)
        } else {
            0
        };
        Some(reclaimed)
    }
}

/// Trim all processes belonging to an application group with creation-time verification;
/// returns `(trimmed_count, reclaimed_bytes)`.
pub fn trim_group_memory_verified(targets: &[(u32, Option<u64>)]) -> (usize, u64) {
    let mut count = 0usize;
    let mut total = 0u64;
    for &(pid, expected_ctime) in targets {
        if let Some(freed) = trim_process_memory_verified(pid, expected_ctime) {
            count += 1;
            total = total.saturating_add(freed);
        }
    }
    (count, total)
}

/// Safe 1-click system memory boost: trims non-critical user/background processes' idle working sets
/// and returns `(trimmed_processes, reclaimed_bytes)` without risking system instability.
pub fn trim_system_memory(procs: &[ProcessEntry]) -> (usize, u64) {
    let read_avail = || -> u64 {
        let mut m = MEMORYSTATUSEX {
            dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
            ..Default::default()
        };
        if unsafe { GlobalMemoryStatusEx(&mut m) }.is_ok() {
            m.ullAvailPhys
        } else {
            0
        }
    };
    let avail_before = read_avail();
    let mut trimmed = 0usize;
    let mut ws_freed = 0u64;
    for p in procs {
        if p.pid <= 4 || is_windows_system_process(&p.name, p.pid) {
            continue;
        }
        let expected_ctime = (p.create_time > 0).then_some(p.create_time as u64);
        if let Some(freed) = trim_process_memory_verified(p.pid, expected_ctime) {
            trimmed += 1;
            ws_freed = ws_freed.saturating_add(freed);
        }
    }
    let avail_after = read_avail();
    let phys_delta = avail_after.saturating_sub(avail_before);
    (trimmed, phys_delta.max(ws_freed))
}

/// Validate icon bitmap dimensions (`1..=256`) and compute checked `w * h * 4` BGRA byte length.
pub(crate) fn checked_icon_buffer_len(width: i32, height: i32) -> Option<(u32, u32, usize)> {
    const MAX_ICON_DIM: i32 = 256;
    if width <= 0 || height <= 0 || width > MAX_ICON_DIM || height > MAX_ICON_DIM {
        return None;
    }
    let w = width as u32;
    let h = height as u32;
    let byte_len = (w as usize).checked_mul(h as usize)?.checked_mul(4)?;
    Some((w, h, byte_len))
}

/// For monochrome icons (`has_color == false`), Win32 `ICONINFO::hbmMask` is double-height (AND + XOR masks).
pub(crate) fn icon_bitmap_dims(bm_width: i32, bm_height: i32, has_color: bool) -> (i32, i32) {
    let eff_height = if has_color { bm_height } else { bm_height / 2 };
    (bm_width, eff_height)
}

/// Extract a crisp premultiplied BGRA small app icon `(w, h, bgra_bytes)` for a process executable path.
pub fn extract_exe_icon_bgra(exe_path: &str) -> Option<(u32, u32, Vec<u8>)> {
    if exe_path.is_empty() {
        return None;
    }
    let wpath = wide_z(exe_path);
    unsafe {
        let mut shfi = SHFILEINFOW::default();
        let rc = SHGetFileInfoW(
            PCWSTR(wpath.as_ptr()),
            windows::Win32::Storage::FileSystem::FILE_FLAGS_AND_ATTRIBUTES(0),
            Some(&mut shfi),
            std::mem::size_of::<SHFILEINFOW>() as u32,
            SHGFI_ICON | SHGFI_SMALLICON,
        );
        if rc == 0 || shfi.hIcon.0.is_null() {
            return None;
        }
        let hicon = shfi.hIcon;
        let mut ii = ICONINFO::default();
        if GetIconInfo(hicon, &mut ii).is_err() {
            let _ = DestroyIcon(hicon);
            return None;
        }
        let has_color = !ii.hbmColor.0.is_null();
        let hbm = if has_color { ii.hbmColor } else { ii.hbmMask };
        let out = if !hbm.0.is_null() {
            let mut bm = BITMAP::default();
            let got_bm = windows::Win32::Graphics::Gdi::GetObjectW(
                hbm,
                std::mem::size_of::<BITMAP>() as i32,
                Some(&mut bm as *mut _ as *mut _),
            ) > 0;
            if let Some((w, h, byte_len)) = if got_bm {
                let (iw, ih) = icon_bitmap_dims(bm.bmWidth, bm.bmHeight, has_color);
                checked_icon_buffer_len(iw, ih)
            } else {
                None
            } {
                let hdc = CreateCompatibleDC(None);
                if !hdc.0.is_null() {
                    let mut bi = BITMAPINFO {
                        bmiHeader: BITMAPINFOHEADER {
                            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                            biWidth: w as i32,
                            biHeight: -(h as i32),
                            biPlanes: 1,
                            biBitCount: 32,
                            biCompression: BI_RGB.0,
                            ..Default::default()
                        },
                        ..Default::default()
                    };
                    let mut bgra = vec![0u8; byte_len];
                    let lines = GetDIBits(hdc, hbm, 0, h, Some(bgra.as_mut_ptr().cast()), &mut bi, DIB_RGB_COLORS);
                    let _ = DeleteDC(hdc);
                    if lines > 0 && lines as u32 == h {
                        let has_alpha = bgra.as_chunks::<4>().0.iter().any(|p| p[3] != 0);
                        if !has_alpha {
                            for p in bgra.as_chunks_mut::<4>().0 {
                                p[3] = 255;
                            }
                        } else {
                            for p in bgra.as_chunks_mut::<4>().0 {
                                let a = p[3] as u32;
                                p[0] = ((p[0] as u32 * a + 127) / 255) as u8;
                                p[1] = ((p[1] as u32 * a + 127) / 255) as u8;
                                p[2] = ((p[2] as u32 * a + 127) / 255) as u8;
                            }
                        }
                        Some((w, h, bgra))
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
        if !ii.hbmColor.0.is_null() {
            let _ = DeleteObject(ii.hbmColor);
        }
        if !ii.hbmMask.0.is_null() {
            let _ = DeleteObject(ii.hbmMask);
        }
        let _ = DestroyIcon(hicon);
        out
    }
}

/// Process priority classes exposed for safe `GetPriorityClass` / `SetPriorityClass` queries & adjustments.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ProcessPriority {
    Idle,
    BelowNormal,
    Normal,
    AboveNormal,
    High,
    Realtime,
}

impl ProcessPriority {
    fn to_win32_flag(self) -> PROCESS_CREATION_FLAGS {
        match self {
            ProcessPriority::Idle => IDLE_PRIORITY_CLASS,
            ProcessPriority::BelowNormal => BELOW_NORMAL_PRIORITY_CLASS,
            ProcessPriority::Normal => NORMAL_PRIORITY_CLASS,
            ProcessPriority::AboveNormal => ABOVE_NORMAL_PRIORITY_CLASS,
            ProcessPriority::High => HIGH_PRIORITY_CLASS,
            ProcessPriority::Realtime => REALTIME_PRIORITY_CLASS,
        }
    }

    /// Map a raw Win32 priority class value returned by `GetPriorityClass` to `ProcessPriority`.
    pub fn from_win32_class(raw: u32) -> Option<Self> {
        match raw {
            x if x == IDLE_PRIORITY_CLASS.0 => Some(ProcessPriority::Idle),
            x if x == BELOW_NORMAL_PRIORITY_CLASS.0 => Some(ProcessPriority::BelowNormal),
            x if x == NORMAL_PRIORITY_CLASS.0 => Some(ProcessPriority::Normal),
            x if x == ABOVE_NORMAL_PRIORITY_CLASS.0 => Some(ProcessPriority::AboveNormal),
            x if x == HIGH_PRIORITY_CLASS.0 => Some(ProcessPriority::High),
            x if x == REALTIME_PRIORITY_CLASS.0 => Some(ProcessPriority::Realtime),
            _ => None,
        }
    }

    /// Concise localized Chinese display label for Task Manager UI.
    pub fn label(self) -> &'static str {
        match self {
            ProcessPriority::Idle => "低",
            ProcessPriority::BelowNormal => "低于正常",
            ProcessPriority::Normal => "正常",
            ProcessPriority::AboveNormal => "高于正常",
            ProcessPriority::High => "高",
            ProcessPriority::Realtime => "实时",
        }
    }
}

/// Query the scheduling priority class of `pid` using `PROCESS_QUERY_LIMITED_INFORMATION`.
pub fn query_process_priority(pid: u32) -> Option<ProcessPriority> {
    if pid == 0 {
        return None;
    }
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let cls = GetPriorityClass(h);
        let _ = CloseHandle(h);
        if cls == 0 {
            None
        } else {
            ProcessPriority::from_win32_class(cls)
        }
    }
}

/// Copy UTF-8 text to the Windows clipboard as `CF_UNICODETEXT` with zero external crate dependencies.
pub fn copy_text_to_clipboard(text: &str) -> bool {
    let wide = wide_z(text);
    let Some(byte_len) = wide.len().checked_mul(std::mem::size_of::<u16>()) else {
        return false;
    };
    unsafe {
        if OpenClipboard(core::ptr::null_mut()) == 0 {
            return false;
        }
        if EmptyClipboard() == 0 {
            let _ = CloseClipboard();
            return false;
        }
        let hmem = GlobalAlloc(GMEM_MOVEABLE, byte_len);
        if hmem.is_null() {
            let _ = CloseClipboard();
            return false;
        }
        let ptr = GlobalLock(hmem);
        if ptr.is_null() {
            let _ = GlobalFree(hmem);
            let _ = CloseClipboard();
            return false;
        }
        core::ptr::copy_nonoverlapping(wide.as_ptr(), ptr.cast::<u16>(), wide.len());
        let _ = GlobalUnlock(hmem);

        let res = SetClipboardData(CF_UNICODETEXT, hmem);
        if res.is_null() {
            let _ = GlobalFree(hmem);
            let _ = CloseClipboard();
            return false;
        }
        // Ownership of `hmem` transfers to the OS clipboard on success; never call GlobalFree here.
        let _ = CloseClipboard();
        true
    }
}

type NtProcessHandleFn = unsafe extern "system" fn(HANDLE) -> i32;

static NT_SUSPEND_PROCESS: LazyLock<Option<NtProcessHandleFn>> = LazyLock::new(|| unsafe {
    let ntdll = GetModuleHandleW(w!("ntdll.dll")).ok()?;
    let fp = GetProcAddress(ntdll, PCSTR(c"NtSuspendProcess".as_ptr().cast::<u8>()))?;
    Some(std::mem::transmute::<unsafe extern "system" fn() -> isize, NtProcessHandleFn>(fp))
});

static NT_RESUME_PROCESS: LazyLock<Option<NtProcessHandleFn>> = LazyLock::new(|| unsafe {
    let ntdll = GetModuleHandleW(w!("ntdll.dll")).ok()?;
    let fp = GetProcAddress(ntdll, PCSTR(c"NtResumeProcess".as_ptr().cast::<u8>()))?;
    Some(std::mem::transmute::<unsafe extern "system" fn() -> isize, NtProcessHandleFn>(fp))
});

/// Returns `true` if `pid` is a protected kernel/system (`0..=4`) or self process (`std::process::id()`).
pub fn is_protected_pid(pid: u32) -> bool {
    pid <= 4 || pid == std::process::id()
}

/// Build a post-order termination list (deepest descendants first, `root_pid` last) from `(pid, parent_pid)` pairs.
/// Guards against PID reuse cycles via a visited set.
pub(crate) fn collect_descendants_post_order(root_pid: u32, edges: &[(u32, u32)]) -> Vec<u32> {
    let mut children_by_parent: HashMap<u32, Vec<u32>> = HashMap::new();
    for &(pid, parent_pid) in edges {
        if pid != 0 && pid != parent_pid {
            children_by_parent.entry(parent_pid).or_default().push(pid);
        }
    }

    let mut visited = HashSet::new();
    let mut order = Vec::new();
    fn dfs(
        pid: u32,
        children_by_parent: &HashMap<u32, Vec<u32>>,
        visited: &mut HashSet<u32>,
        order: &mut Vec<u32>,
    ) {
        if !visited.insert(pid) {
            return;
        }
        if let Some(children) = children_by_parent.get(&pid) {
            for &child in children {
                dfs(child, children_by_parent, visited, order);
            }
        }
        order.push(pid);
    }

    dfs(root_pid, &children_by_parent, &mut visited, &mut order);
    order
}

fn snapshot_process_parent_edges() -> Result<Vec<(u32, u32)>, String> {
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)
            .map_err(|e| format!("CreateToolhelp32Snapshot failed: {e}"))?;
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut edges = Vec::new();
        if Process32FirstW(snap, &mut entry).is_ok() {
            loop {
                edges.push((entry.th32ProcessID, entry.th32ParentProcessID));
                if Process32NextW(snap, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
        Ok(edges)
    }
}

/// Build a post-order termination list (deepest descendants first, `root_pid` last) from `(pid, parent_pid)` pairs,
/// verifying `parent_ctime <= child_ctime` via `create_times` so orphaned processes whose original parent PID
/// was recycled by an unrelated process are never falsely killed.
pub(crate) fn collect_descendants_post_order_verified(
    root_pid: u32,
    edges: &[(u32, u32)],
    create_times: &HashMap<u32, u64>,
) -> Vec<u32> {
    let mut children_by_parent: HashMap<u32, Vec<u32>> = HashMap::new();
    for &(pid, parent_pid) in edges {
        if pid != 0 && pid != parent_pid {
            children_by_parent.entry(parent_pid).or_default().push(pid);
        }
    }

    let mut visited = HashSet::new();
    let mut order = Vec::new();
    fn dfs(
        pid: u32,
        children_by_parent: &HashMap<u32, Vec<u32>>,
        create_times: &HashMap<u32, u64>,
        visited: &mut HashSet<u32>,
        order: &mut Vec<u32>,
    ) {
        if !visited.insert(pid) {
            return;
        }
        let parent_ctime = create_times.get(&pid).copied();
        if let Some(children) = children_by_parent.get(&pid) {
            for &child in children {
                let verified = match (parent_ctime, create_times.get(&child).copied()) {
                    (Some(p_ct), Some(c_ct)) => p_ct <= c_ct,
                    _ => false,
                };
                if verified {
                    dfs(child, children_by_parent, create_times, visited, order);
                }
            }
        }
        order.push(pid);
    }

    dfs(root_pid, &children_by_parent, create_times, &mut visited, &mut order);
    order
}

/// Query a process's creation timestamp (`FILETIME` as `u64` 100ns ticks) via `GetProcessTimes`.
fn query_process_create_time(pid: u32) -> Option<u64> {
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut creation = FILETIME::default();
        let mut exit = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        let ok = GetProcessTimes(h, &mut creation, &mut exit, &mut kernel, &mut user).is_ok();
        let _ = CloseHandle(h);
        if ok {
            Some(((creation.dwHighDateTime as u64) << 32) | (creation.dwLowDateTime as u64))
        } else {
            None
        }
    }
}

/// Verify that the root process's observed creation timestamp matches `expected_create_time_100ns`,
/// failing closed on mismatch or when creation time could not be queried.
pub(crate) fn verify_root_create_time(
    actual_root_ctime: Option<u64>,
    expected_create_time_100ns: Option<u64>,
) -> Result<(), &'static str> {
    if create_time_matches(actual_root_ctime, expected_create_time_100ns) {
        Ok(())
    } else if actual_root_ctime.is_none() {
        Err("root process creation time could not be verified")
    } else {
        Err("root process creation time mismatch (PID reused)")
    }
}

/// Enumerate the descendant process tree of `root_pid` via `CreateToolhelp32Snapshot`, verify parent-child
/// creation timestamps (`parent_ctime <= child_ctime`) to prevent PID-reuse false kills, and terminate
/// children bottom-up before `root_pid`. Never touches protected PIDs (`0`, `4`, or self).
///
/// Returns the number of processes successfully terminated.
pub fn kill_process_tree(root_pid: u32) -> Result<usize, String> {
    kill_process_tree_verified(root_pid, None)
}

/// Enumerate and terminate the descendant process tree of `root_pid`, failing closed when
/// `expected_create_time_100ns` is provided and root creation-time verification fails or mismatches.
pub fn kill_process_tree_verified(
    root_pid: u32,
    expected_create_time_100ns: Option<u64>,
) -> Result<usize, String> {
    if is_protected_pid(root_pid) {
        return Err(format!("Refusing to terminate protected PID {root_pid}"));
    }

    if expected_create_time_100ns.is_some() {
        let actual_root = query_process_create_time(root_pid);
        verify_root_create_time(actual_root, expected_create_time_100ns)
            .map_err(|reason| format!("Process {root_pid} {reason}"))?;
    }

    let edges = snapshot_process_parent_edges()?;
    let candidates = collect_descendants_post_order(root_pid, &edges);
    let mut create_times = HashMap::with_capacity(candidates.len());
    for pid in candidates {
        if let Some(ct) = query_process_create_time(pid) {
            create_times.insert(pid, ct);
        }
    }
    if expected_create_time_100ns.is_some() {
        verify_root_create_time(create_times.get(&root_pid).copied(), expected_create_time_100ns)
            .map_err(|reason| format!("Process {root_pid} {reason}"))?;
    }
    let targets = collect_descendants_post_order_verified(root_pid, &edges, &create_times);

    let mut terminated = 0usize;
    let mut last_err: Option<String> = None;

    for pid in targets {
        if is_protected_pid(pid) {
            continue;
        }
        let expected_ctime = if pid == root_pid {
            expected_create_time_100ns.or_else(|| create_times.get(&pid).copied())
        } else {
            create_times.get(&pid).copied()
        };
        unsafe {
            match open_process_verified(pid, PROCESS_TERMINATE, expected_ctime) {
                Ok(h) => {
                    let res = TerminateProcess(h, 1);
                    let _ = CloseHandle(h);
                    match res {
                        Ok(()) => terminated += 1,
                        Err(e) => last_err = Some(format!("TerminateProcess({pid}) failed: {e}")),
                    }
                }
                Err(ActionResult::NotFound) => {
                    // Process exited or PID was recycled between snapshot and termination; skip safely.
                    last_err = Some(format!("Process {pid} exited or PID reused before termination"));
                }
                Err(_) => {
                    last_err = Some(format!("OpenProcess({pid}, PROCESS_TERMINATE) access denied"));
                }
            }
        }
    }

    if terminated > 0 {
        Ok(terminated)
    } else {
        Err(last_err.unwrap_or_else(|| format!("Failed to terminate process tree rooted at PID {root_pid}")))
    }
}

/// Suspend all threads in `pid` via dynamically resolved `ntdll.dll!NtSuspendProcess`.
pub fn suspend_process(pid: u32) -> Result<(), String> {
    suspend_process_verified(pid, None)
}

/// Suspend all threads in `pid`, verifying creation time on the open handle when provided.
pub fn suspend_process_verified(pid: u32, expected_create_time: Option<u64>) -> Result<(), String> {
    if is_protected_pid(pid) {
        return Err(format!("Refusing to suspend protected PID {pid}"));
    }
    let Some(nt_suspend) = *NT_SUSPEND_PROCESS else {
        return Err("ntdll.dll!NtSuspendProcess is unavailable".to_string());
    };
    unsafe {
        let h = open_process_verified(pid, PROCESS_SUSPEND_RESUME, expected_create_time).map_err(|res| match res {
            ActionResult::NotFound => format!("Process {pid} exited or PID reused"),
            _ => format!("OpenProcess({pid}, PROCESS_SUSPEND_RESUME) access denied"),
        })?;
        let status = nt_suspend(h);
        let _ = CloseHandle(h);
        if status >= 0 {
            Ok(())
        } else {
            Err(format!("NtSuspendProcess({pid}) failed with NTSTATUS 0x{:08X}", status as u32))
        }
    }
}

/// Resume all threads in `pid` via dynamically resolved `ntdll.dll!NtResumeProcess`.
pub fn resume_process(pid: u32) -> Result<(), String> {
    resume_process_verified(pid, None)
}

/// Resume all threads in `pid`, verifying creation time on the open handle when provided.
pub fn resume_process_verified(pid: u32, expected_create_time: Option<u64>) -> Result<(), String> {
    if is_protected_pid(pid) {
        return Err(format!("Refusing to resume protected PID {pid}"));
    }
    let Some(nt_resume) = *NT_RESUME_PROCESS else {
        return Err("ntdll.dll!NtResumeProcess is unavailable".to_string());
    };
    unsafe {
        let h = open_process_verified(pid, PROCESS_SUSPEND_RESUME, expected_create_time).map_err(|res| match res {
            ActionResult::NotFound => format!("Process {pid} exited or PID reused"),
            _ => format!("OpenProcess({pid}, PROCESS_SUSPEND_RESUME) access denied"),
        })?;
        let status = nt_resume(h);
        let _ = CloseHandle(h);
        if status >= 0 {
            Ok(())
        } else {
            Err(format!("NtResumeProcess({pid}) failed with NTSTATUS 0x{:08X}", status as u32))
        }
    }
}

/// Set the scheduling priority class of `pid`. Rejects protected PIDs (`0..=4` or self).
pub fn set_process_priority(pid: u32, priority: ProcessPriority) -> Result<(), String> {
    set_process_priority_verified(pid, priority, None)
}

/// Set the scheduling priority class of `pid`, verifying creation time on the open handle when provided.
pub fn set_process_priority_verified(
    pid: u32,
    priority: ProcessPriority,
    expected_create_time: Option<u64>,
) -> Result<(), String> {
    if is_protected_pid(pid) {
        return Err(format!("Refusing to change priority of protected PID {pid}"));
    }
    unsafe {
        let h = open_process_verified(pid, PROCESS_SET_INFORMATION, expected_create_time).map_err(|res| match res {
            ActionResult::NotFound => format!("Process {pid} exited or PID reused"),
            _ => format!("OpenProcess({pid}, PROCESS_SET_INFORMATION) access denied"),
        })?;
        let res = SetPriorityClass(h, priority.to_win32_flag());
        let _ = CloseHandle(h);
        res.map_err(|e| format!("SetPriorityClass({pid}, {priority:?}) failed: {e}"))
    }
}

/// Set the processor affinity mask of `pid`. Rejects `mask == 0` and protected PIDs (`0`, `4`, or self).
pub fn set_process_affinity(pid: u32, mask: usize) -> Result<(), String> {
    set_process_affinity_verified(pid, mask, None)
}

/// Set the processor affinity mask of `pid`, verifying `expected_create_time_100ns` on the same
/// open handle when provided (fails closed on mismatch or verification failure).
pub fn set_process_affinity_verified(
    pid: u32,
    mask: usize,
    expected_create_time_100ns: Option<u64>,
) -> Result<(), String> {
    if mask == 0 {
        return Err("Process affinity mask must be non-zero".to_string());
    }
    if is_protected_pid(pid) {
        return Err(format!("Refusing to change affinity of protected PID {pid}"));
    }
    unsafe {
        let h = open_process_verified(pid, PROCESS_SET_INFORMATION, expected_create_time_100ns).map_err(|res| match res {
            ActionResult::NotFound => format!("Process {pid} exited or PID reused"),
            _ => format!("OpenProcess({pid}, PROCESS_SET_INFORMATION) access denied"),
        })?;
        let res = SetProcessAffinityMask(h, mask);
        let _ = CloseHandle(h);
        res.map_err(|e| format!("SetProcessAffinityMask({pid}, 0x{mask:X}) failed: {e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protected_pid_guard_rejects_system_and_self() {
        assert!(is_protected_pid(0));
        assert!(is_protected_pid(4));
        assert!(is_protected_pid(std::process::id()));
        // Arbitrary non-system, non-self PID should not be protected
        let sample = if std::process::id() == 12345 { 12346 } else { 12345 };
        assert!(!is_protected_pid(sample));
    }

    #[test]
    fn control_apis_reject_protected_pids() {
        for pid in [0u32, 4u32, std::process::id()] {
            assert!(kill_process_tree(pid).is_err());
            assert!(suspend_process(pid).is_err());
            assert!(resume_process(pid).is_err());
            assert!(set_process_priority(pid, ProcessPriority::Normal).is_err());
            assert!(set_process_affinity(pid, 1).is_err());
        }
    }

    #[test]
    fn affinity_guard_rejects_zero_mask() {
        let non_protected = if std::process::id() == 54321 { 54322 } else { 54321 };
        assert!(set_process_affinity(non_protected, 0).is_err());
        assert!(set_process_affinity_verified(non_protected, 0, Some(1234)).is_err());
        assert!(set_process_affinity(0, 0).is_err());
    }

    #[test]
    fn process_tree_post_order_terminates_children_before_root_and_handles_cycles() {
        // Tree: 100 -> 200 -> 300, 100 -> 201, plus unrelated 999 -> 1000
        let edges = vec![(100, 10), (200, 100), (201, 100), (300, 200), (999, 1), (1000, 999)];
        let order = collect_descendants_post_order(100, &edges);
        assert_eq!(order.last().copied(), Some(100));
        let pos = |p: u32| order.iter().position(|&x| x == p).unwrap();
        assert!(pos(300) < pos(200));
        assert!(pos(200) < pos(100));
        assert!(pos(201) < pos(100));
        assert!(!order.contains(&999));
        assert!(!order.contains(&1000));

        // Cycle safety: 10 -> 20 -> 10
        let cyclic = vec![(10, 20), (20, 10)];
        let cyclic_order = collect_descendants_post_order(10, &cyclic);
        assert_eq!(cyclic_order, vec![20, 10]);
    }

    #[test]
    fn process_tree_timestamp_guard_blocks_pid_reuse_false_kills() {
        // Root 100 was created at t=5000 (reused PID).
        // Orphan 200 has parent_pid=100, but was created earlier at t=1000 (with child 300 at t=1500) -> MUST NOT be killed!
        // Genuine child 201 was created at t=5000 (same tick) and grandchild 301 at t=6000 -> MUST be killed before 100.
        // Unverifiable child 202 has no timestamp -> MUST NOT be killed.
        let edges = vec![(200, 100), (300, 200), (201, 100), (301, 201), (202, 100)];
        let mut ctimes = HashMap::new();
        ctimes.insert(100, 5000);
        ctimes.insert(200, 1000);
        ctimes.insert(300, 1500);
        ctimes.insert(201, 5000);
        ctimes.insert(301, 6000);

        let order = collect_descendants_post_order_verified(100, &edges, &ctimes);
        assert_eq!(order, vec![301, 201, 100]);
        assert!(!order.contains(&200));
        assert!(!order.contains(&300));
        assert!(!order.contains(&202));
    }

    #[test]
    fn checked_icon_buffer_len_validates_bounds() {
        assert_eq!(checked_icon_buffer_len(16, 16), Some((16, 16, 16 * 16 * 4)));
        assert_eq!(checked_icon_buffer_len(256, 256), Some((256, 256, 256 * 256 * 4)));
        assert_eq!(checked_icon_buffer_len(0, 16), None);
        assert_eq!(checked_icon_buffer_len(16, 0), None);
        assert_eq!(checked_icon_buffer_len(-16, 16), None);
        assert_eq!(checked_icon_buffer_len(257, 16), None);
        assert_eq!(checked_icon_buffer_len(16, 512), None);
    }

    #[test]
    fn resolve_windows_exe_joins_system_root_cleanly() {
        let root = Path::new(r"C:\Windows");
        assert_eq!(
            resolve_windows_exe(root, r"System32\taskmgr.exe"),
            PathBuf::from(r"C:\Windows").join(r"System32\taskmgr.exe")
        );
        assert_eq!(
            resolve_windows_exe(root, "explorer.exe"),
            PathBuf::from(r"C:\Windows").join("explorer.exe")
        );
    }

    #[test]
    fn anti_recursion_creation_flags_match_documented_debug_bypass() {
        assert_eq!(
            ANTI_RECURSION_CREATION_FLAGS,
            PROCESS_CREATION_FLAGS(CREATE_SUSPENDED.0 | DEBUG_ONLY_THIS_PROCESS.0)
        );
        assert_eq!(ANTI_RECURSION_CREATION_FLAGS.0, 0x0000_0006);
        assert_eq!(windows::Win32::Foundation::ERROR_ELEVATION_REQUIRED.0, 740);
    }

    #[test]
    fn parse_trusted_ifeo_shim_path_accepts_quoted_and_unquoted_program_files() {
        let roots = vec![
            PathBuf::from(r"C:\Program Files"),
            PathBuf::from(r"C:\Program Files (x86)"),
        ];

        assert_eq!(
            parse_trusted_ifeo_shim_path_with_roots(r#""C:\Program Files\MacDock\macdock-ifeo-shim.exe""#, &roots),
            Some(PathBuf::from(r"C:\Program Files\MacDock\macdock-ifeo-shim.exe"))
        );
        assert_eq!(
            parse_trusted_ifeo_shim_path_with_roots(
                r#"  "C:\Program Files\MacDock\macdock-ifeo-shim.exe" /extra  "#,
                &roots
            ),
            Some(PathBuf::from(r"C:\Program Files\MacDock\macdock-ifeo-shim.exe"))
        );
        assert_eq!(
            parse_trusted_ifeo_shim_path_with_roots(r"C:\Program Files\MacDock\macdock-ifeo-shim.exe", &roots),
            Some(PathBuf::from(r"C:\Program Files\MacDock\macdock-ifeo-shim.exe"))
        );
        assert_eq!(
            parse_trusted_ifeo_shim_path_with_roots(
                r"C:\Program Files (x86)\MacDock\MacDock-IFEO-Shim.EXE --arg",
                &roots
            ),
            Some(PathBuf::from(r"C:\Program Files (x86)\MacDock\MacDock-IFEO-Shim.EXE"))
        );
    }

    #[test]
    fn parse_trusted_ifeo_shim_path_rejects_unc_non_shim_untrusted_and_traversal() {
        let roots = vec![
            PathBuf::from(r"C:\Program Files"),
            PathBuf::from(r"C:\Program Files (x86)"),
        ];

        let rejected = [
            "",
            "   ",
            r#""""#,
            r#""C:\Program Files\MacDock\macdock-ifeo-shim.exe"#,
            r"\\attacker\share\macdock-ifeo-shim.exe",
            r#""\\attacker\share\macdock-ifeo-shim.exe""#,
            "//attacker/share/macdock-ifeo-shim.exe",
            r"\\?\UNC\attacker\share\macdock-ifeo-shim.exe",
            r#""C:\Program Files\MacDock\MacTaskMgr.exe""#,
            r#""C:\Program Files\Sysinternals\procexp64.exe""#,
            r#""C:\Windows\System32\cmd.exe""#,
            r#""C:\Program Files\MacDock\macdock-ifeo-shim.bat""#,
            r#""C:\Program Files\MacDock\..\..\Users\Alice\macdock-ifeo-shim.exe""#,
            r#""C:\Program Files\..\Temp\macdock-ifeo-shim.exe""#,
            r#""C:\Program Files\MacDock\.\macdock-ifeo-shim.exe""#,
            r#""C:\Users\Alice\AppData\Local\Programs\MacDock\macdock-ifeo-shim.exe""#,
            r#""C:\Temp\macdock-ifeo-shim.exe""#,
            r#""D:\Downloads\macdock-ifeo-shim.exe""#,
            r#""C:\Program Files Evil\MacDock\macdock-ifeo-shim.exe""#,
            r#""%ProgramFiles%\MacDock\macdock-ifeo-shim.exe""#,
            "macdock-ifeo-shim.exe",
        ];

        for candidate in rejected {
            assert_eq!(
                parse_trusted_ifeo_shim_path_with_roots(candidate, &roots),
                None,
                "expected candidate to be rejected: {candidate}"
            );
        }
    }

    #[test]
    fn process_priority_win32_mapping_labels_and_ordering() {
        let cases = [
            (IDLE_PRIORITY_CLASS, ProcessPriority::Idle, "低"),
            (BELOW_NORMAL_PRIORITY_CLASS, ProcessPriority::BelowNormal, "低于正常"),
            (NORMAL_PRIORITY_CLASS, ProcessPriority::Normal, "正常"),
            (ABOVE_NORMAL_PRIORITY_CLASS, ProcessPriority::AboveNormal, "高于正常"),
            (HIGH_PRIORITY_CLASS, ProcessPriority::High, "高"),
            (REALTIME_PRIORITY_CLASS, ProcessPriority::Realtime, "实时"),
        ];

        for (win_flag, expected, expected_label) in cases {
            assert_eq!(ProcessPriority::from_win32_class(win_flag.0), Some(expected));
            assert_eq!(expected.to_win32_flag(), win_flag);
            assert_eq!(expected.label(), expected_label);
        }

        assert_eq!(ProcessPriority::from_win32_class(0), None);
        assert_eq!(ProcessPriority::from_win32_class(0xDEAD_BEEF), None);

        assert!(ProcessPriority::Idle < ProcessPriority::BelowNormal);
        assert!(ProcessPriority::BelowNormal < ProcessPriority::Normal);
        assert!(ProcessPriority::Normal < ProcessPriority::AboveNormal);
        assert!(ProcessPriority::AboveNormal < ProcessPriority::High);
        assert!(ProcessPriority::High < ProcessPriority::Realtime);
    }

    #[test]
    fn query_process_priority_handles_idle_and_self_pid() {
        assert_eq!(query_process_priority(0), None);
        assert!(query_process_priority(std::process::id()).is_some());
    }

    #[test]
    fn protected_pid_guards_cover_kernel_reserved_and_self_across_all_controls() {
        for pid in [0u32, 1, 2, 3, 4, std::process::id()] {
            assert!(is_protected_pid(pid));
            assert_eq!(terminate_process(pid), ActionResult::AccessDenied);
            assert_eq!(set_efficiency_mode(pid, true), ActionResult::AccessDenied);
            assert_eq!(trim_process_memory(pid), None);
        }
    }

    #[test]
    fn explorer_select_path_rejects_unc_device_quotes_commas_traversal_and_arg_injection() {
        assert_eq!(
            sanitize_explorer_select_path(r"C:\Program Files\App\app.exe"),
            Some(r"C:\Program Files\App\app.exe")
        );
        assert_eq!(
            build_explorer_select_args(r"  C:\Program Files\中文🚀\app.exe  "),
            Some(r#"/select,"C:\Program Files\中文🚀\app.exe""#.to_string())
        );

        let rejected = [
            "",
            "   ",
            r#"C:\App\"evil.exe"#,
            "C:\\App\\app.exe\0/other",
            "C:\\App\\app.exe\n",
            // Embedded commas can split explorer.exe command-line tokens.
            r"C:\Users\Smith, John\app.exe",
            r"C:\App\app.exe,/root,\\attacker\share",
            // UNC and device namespace paths (NTLM leak / raw device access).
            r"\\attacker\share\app.exe",
            "//attacker/share/app.exe",
            r"\\?\UNC\attacker\share\app.exe",
            r"\\.\PhysicalDrive0",
            r"\\?\C:\Windows\notepad.exe",
            r"\??\C:\Windows\notepad.exe",
            // Relative paths, switch/argument injection, traversal, and trailing backslash quote-escape.
            "notepad.exe",
            r"/root,C:\Windows",
            r"-select,C:\Windows",
            r"C:\Program Files\..\Windows\cmd.exe",
            r"C:\Program Files\.\app.exe",
            r"C:\Windows\",
            r"C:\",
            "C:/Windows/",
        ];
        for candidate in rejected {
            assert_eq!(
                sanitize_explorer_select_path(candidate),
                None,
                "expected explorer select path to be rejected: {candidate}"
            );
            assert_eq!(build_explorer_select_args(candidate), None);
        }
    }

    #[test]
    fn shell_execute_status_threshold_matches_win32_contract() {
        assert!(!shell_execute_succeeded(isize::MIN));
        assert!(!shell_execute_succeeded(-1));
        assert!(!shell_execute_succeeded(0));
        assert!(!shell_execute_succeeded(2)); // SE_ERR_FNF
        assert!(!shell_execute_succeeded(5)); // SE_ERR_ACCESSDENIED
        assert!(!shell_execute_succeeded(31)); // SE_ERR_NOASSOC
        assert!(!shell_execute_succeeded(32)); // boundary: <= 32 is failure
        assert!(shell_execute_succeeded(33)); // boundary: > 32 is success
        assert!(shell_execute_succeeded(42));
        assert!(shell_execute_succeeded(isize::MAX));
    }

    #[test]
    fn resolve_safe_working_dir_pins_system32_under_system_root() {
        assert_eq!(
            resolve_safe_working_dir(Path::new(r"C:\Windows")),
            PathBuf::from(r"C:\Windows").join("System32")
        );
        assert_eq!(
            resolve_safe_working_dir(Path::new(r"D:\WinNT")),
            PathBuf::from(r"D:\WinNT").join("System32")
        );
    }

    #[test]
    fn monochrome_icon_dims_halve_mask_height() {
        assert_eq!(icon_bitmap_dims(16, 16, true), (16, 16));
        assert_eq!(icon_bitmap_dims(16, 32, false), (16, 16));
        assert_eq!(icon_bitmap_dims(32, 64, false), (32, 32));
    }

    #[test]
    fn create_time_matches_enforces_exact_match_when_expected() {
        assert!(create_time_matches(None, None));
        assert!(create_time_matches(Some(100), None));
        assert!(create_time_matches(Some(100), Some(100)));
        assert!(!create_time_matches(Some(200), Some(100)));
        assert!(!create_time_matches(None, Some(100)));
    }

    #[test]
    fn verify_root_create_time_fails_closed_on_mismatch_or_missing() {
        assert!(verify_root_create_time(Some(5000), Some(5000)).is_ok());
        assert!(verify_root_create_time(None, None).is_ok());
        assert!(verify_root_create_time(Some(6000), Some(5000)).is_err());
        assert!(verify_root_create_time(None, Some(5000)).is_err());
    }

    #[test]
    fn collect_trusted_program_roots_deduplicates_validates_and_falls_back() {
        let roots = collect_trusted_program_roots([
            Some(PathBuf::from(r"C:\Program Files")),
            Some(PathBuf::from(r"c:\program files\")),
            Some(PathBuf::from(r"C:\Program Files (x86)")),
            Some(PathBuf::from(r"\\attacker\share\Program Files")),
            Some(PathBuf::from(r"relative\Program Files")),
            None,
        ]);
        assert_eq!(
            roots,
            vec![
                PathBuf::from(r"C:\Program Files"),
                PathBuf::from(r"C:\Program Files (x86)"),
            ]
        );

        let fallback = collect_trusted_program_roots([None, Some(PathBuf::from(r"\\unc\bad"))]);
        assert_eq!(
            fallback,
            vec![
                PathBuf::from(r"C:\Program Files"),
                PathBuf::from(r"C:\Program Files (x86)"),
            ]
        );
    }

    #[test]
    fn known_folder_program_roots_ignore_poisoned_env_vars() {
        let roots = default_trusted_program_roots();
        assert!(!roots.is_empty());
        for root in &roots {
            let s = root.to_string_lossy();
            assert!(is_local_drive_abs_path(&s), "expected local drive root, got {s}");
        }
    }

    #[test]
    fn extract_debugger_exe_token_handles_utf8_cjk_emoji_and_edge_cases_without_panicking() {
        // Quoted CJK + emoji paths with trailing arguments.
        assert_eq!(
            extract_debugger_exe_token(r#"  "C:\Program Files\中文目录🚀\macdock-ifeo-shim.exe" --flag  "#),
            Some(r"C:\Program Files\中文目录🚀\macdock-ifeo-shim.exe")
        );
        // Unquoted CJK path ending with .EXE.
        assert_eq!(
            extract_debugger_exe_token(r"C:\Program Files\任务管理器\macdock-ifeo-shim.EXE"),
            Some(r"C:\Program Files\任务管理器\macdock-ifeo-shim.EXE")
        );
        // Unquoted path containing `.exe` in a parent directory name followed by real `.exe` and args.
        assert_eq!(
            extract_debugger_exe_token(r"C:\Program Files\中文.exe目录\macdock-ifeo-shim.exe --bypass-stock"),
            Some(r"C:\Program Files\中文.exe目录\macdock-ifeo-shim.exe")
        );
        // `.exe` immediately followed by multi-byte UTF-8 char (not whitespace) must not match as delimiter.
        assert_eq!(
            extract_debugger_exe_token(r"C:\Program Files\app.exe🚀 --arg"),
            None
        );
        // Unterminated quote, empty quotes, embedded quote in unquoted command, or non-exe command -> None.
        assert_eq!(extract_debugger_exe_token(r#""C:\Program Files\中文\shim.exe"#), None);
        assert_eq!(extract_debugger_exe_token(r#""   ""#), None);
        assert_eq!(extract_debugger_exe_token(r#"C:\Program Files\shim.exe "arg""#), None);
        assert_eq!(extract_debugger_exe_token(r"C:\Program Files\中文\shim.bat --arg"), None);

        // Full validation with UTF-8 subdirectory under Program Files.
        let roots = vec![PathBuf::from(r"C:\Program Files")];
        assert_eq!(
            parse_trusted_ifeo_shim_path_with_roots(
                r"C:\Program Files\MacDock中文\macdock-ifeo-shim.exe --arg",
                &roots
            ),
            Some(PathBuf::from(r"C:\Program Files\MacDock中文\macdock-ifeo-shim.exe"))
        );
    }

    #[test]
    fn error_classification_uses_captured_hresult_without_clobbering_last_error() {
        use windows::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_ELEVATION_REQUIRED, S_OK};

        assert_eq!(
            classify_open_process_error(ERROR_INVALID_PARAMETER.to_hresult()),
            ActionResult::NotFound
        );
        assert_eq!(
            classify_open_process_error(ERROR_ACCESS_DENIED.to_hresult()),
            ActionResult::AccessDenied
        );
        assert_eq!(
            win32_error_from_hresult(ERROR_ELEVATION_REQUIRED.to_hresult()),
            ERROR_ELEVATION_REQUIRED.0
        );
        assert_eq!(
            win32_error_from_hresult(ERROR_ACCESS_DENIED.to_hresult()),
            ERROR_ACCESS_DENIED.0
        );
        assert_eq!(win32_error_from_hresult(S_OK), 0);
        // Non-Win32 HRESULT preserves raw value without masking.
        assert_eq!(win32_error_from_hresult(HRESULT(0x8000_4005_u32 as i32)), 0x8000_4005);
    }
}
