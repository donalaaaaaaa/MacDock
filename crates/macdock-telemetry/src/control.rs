//! Process control & on-demand UAC elevation helpers (asInvoker-safe with clean AccessDenied feedback).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use windows::core::{w, PCSTR, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, FILETIME, HANDLE};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, DeleteDC, DeleteObject, GetDIBits, BITMAP, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS,
};
use windows::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows::Win32::System::SystemInformation::{
    GetSystemWindowsDirectoryW, GlobalMemoryStatusEx, MEMORYSTATUSEX,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetProcessTimes, OpenProcess, OpenProcessToken, ProcessPowerThrottling,
    QueryFullProcessImageNameW, SetPriorityClass, SetProcessAffinityMask, SetProcessInformation, TerminateProcess,
    ABOVE_NORMAL_PRIORITY_CLASS, BELOW_NORMAL_PRIORITY_CLASS, HIGH_PRIORITY_CLASS, IDLE_PRIORITY_CLASS,
    NORMAL_PRIORITY_CLASS, PROCESS_CREATION_FLAGS, PROCESS_NAME_WIN32, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
    PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_STATE, PROCESS_QUERY_LIMITED_INFORMATION,
    PROCESS_SET_INFORMATION, PROCESS_SET_QUOTA, PROCESS_SUSPEND_RESUME, PROCESS_TERMINATE,
};
use windows::Win32::UI::Shell::{SHGetFileInfoW, ShellExecuteW, SHFILEINFOW, SHGFI_ICON, SHGFI_SMALLICON};
use windows::Win32::UI::WindowsAndMessaging::{DestroyIcon, GetIconInfo, ICONINFO, SW_SHOWNORMAL};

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

/// Relaunch the current binary elevated via UAC (`runas`). Returns `true` if elevation launch succeeded.
pub fn relaunch_elevated(extra_args: &str) -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let wexe = wide_z(&exe.to_string_lossy());
    let wargs = wide_z(extra_args);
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
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    r.0 as isize > 32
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

/// Launch stock Windows Task Manager (`%SystemRoot%\System32\taskmgr.exe`) via full trusted path.
pub fn launch_stock_taskmgr() {
    let exe_path = resolve_windows_exe(&resolve_system_root(), r"System32\taskmgr.exe");
    let wexe = wide_z(&exe_path.to_string_lossy());
    unsafe {
        let _ = ShellExecuteW(
            None,
            w!("open"),
            PCWSTR(wexe.as_ptr()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
    }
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
            Some(String::from_utf16_lossy(&buf[..len as usize]))
        } else {
            None
        }
    }
}

pub fn open_process_location(pid: u32) -> ActionResult {
    let Some(path) = query_process_path(pid) else {
        return ActionResult::AccessDenied;
    };
    let explorer_path = resolve_windows_exe(&resolve_system_root(), "explorer.exe");
    let wexplorer = wide_z(&explorer_path.to_string_lossy());
    let arg = format!("/select,\"{path}\"");
    let warg = wide_z(&arg);
    let r = unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            PCWSTR(wexplorer.as_ptr()),
            PCWSTR(warg.as_ptr()),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    if r.0 as isize > 32 {
        ActionResult::Ok
    } else {
        ActionResult::Failed
    }
}

pub fn terminate_process(pid: u32) -> ActionResult {
    if pid <= 4 || pid == std::process::id() {
        return ActionResult::AccessDenied;
    }
    unsafe {
        let Ok(h) = OpenProcess(PROCESS_TERMINATE, false, pid) else {
            return ActionResult::AccessDenied;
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
    if pid <= 4 {
        return ActionResult::AccessDenied;
    }
    unsafe {
        let Ok(h) = OpenProcess(PROCESS_SET_INFORMATION, false, pid) else {
            return ActionResult::AccessDenied;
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

/// Safely trim a single process's idle working set pages back to the OS standby list.
/// Returns `Some(reclaimed_bytes)` on success, or `None` if access denied / exited.
pub fn trim_process_memory(pid: u32) -> Option<u64> {
    if pid <= 4 {
        return None;
    }
    type SetWsExFn = unsafe extern "system" fn(HANDLE, usize, usize, u32) -> i32;
    unsafe {
        let k32 = GetModuleHandleW(w!("kernel32.dll")).ok()?;
        let fp = GetProcAddress(k32, PCSTR(b"SetProcessWorkingSetSizeEx\0".as_ptr()))?;
        let set_ws: SetWsExFn = std::mem::transmute(fp);

        let h = OpenProcess(PROCESS_SET_QUOTA | PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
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

/// Trim all processes belonging to an application group; returns `(trimmed_count, reclaimed_bytes)`.
pub fn trim_group_memory(pids: &[u32]) -> (usize, u64) {
    let mut count = 0usize;
    let mut total = 0u64;
    for &pid in pids {
        if let Some(freed) = trim_process_memory(pid) {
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
        if let Some(freed) = trim_process_memory(p.pid) {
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
        let hbm = if !ii.hbmColor.0.is_null() { ii.hbmColor } else { ii.hbmMask };
        let out = if !hbm.0.is_null() {
            let mut bm = BITMAP::default();
            let got_bm = windows::Win32::Graphics::Gdi::GetObjectW(
                hbm,
                std::mem::size_of::<BITMAP>() as i32,
                Some(&mut bm as *mut _ as *mut _),
            ) > 0;
            if let Some((w, h, byte_len)) = if got_bm {
                checked_icon_buffer_len(bm.bmWidth, bm.bmHeight)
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
                        let has_alpha = bgra.chunks_exact(4).any(|p| p[3] != 0);
                        if !has_alpha {
                            for p in bgra.chunks_exact_mut(4) {
                                p[3] = 255;
                            }
                        } else {
                            for p in bgra.chunks_exact_mut(4) {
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

/// Process priority classes exposed for safe `SetPriorityClass` adjustments.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcessPriority {
    Idle,
    BelowNormal,
    Normal,
    AboveNormal,
    High,
}

impl ProcessPriority {
    fn to_win32_flag(self) -> PROCESS_CREATION_FLAGS {
        match self {
            ProcessPriority::Idle => IDLE_PRIORITY_CLASS,
            ProcessPriority::BelowNormal => BELOW_NORMAL_PRIORITY_CLASS,
            ProcessPriority::Normal => NORMAL_PRIORITY_CLASS,
            ProcessPriority::AboveNormal => ABOVE_NORMAL_PRIORITY_CLASS,
            ProcessPriority::High => HIGH_PRIORITY_CLASS,
        }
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

/// Returns `true` if `pid` is a protected system or self process (`0`, `4`, or `std::process::id()`).
pub fn is_protected_pid(pid: u32) -> bool {
    pid == 0 || pid == 4 || pid == std::process::id()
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

/// Enumerate the descendant process tree of `root_pid` via `CreateToolhelp32Snapshot`, verify parent-child
/// creation timestamps (`parent_ctime <= child_ctime`) to prevent PID-reuse false kills, and terminate
/// children bottom-up before `root_pid`. Never touches protected PIDs (`0`, `4`, or self).
///
/// Returns the number of processes successfully terminated.
pub fn kill_process_tree(root_pid: u32) -> Result<usize, String> {
    if is_protected_pid(root_pid) {
        return Err(format!("Refusing to terminate protected PID {root_pid}"));
    }

    let edges = snapshot_process_parent_edges()?;
    let candidates = collect_descendants_post_order(root_pid, &edges);
    let mut create_times = HashMap::with_capacity(candidates.len());
    for pid in candidates {
        if let Some(ct) = query_process_create_time(pid) {
            create_times.insert(pid, ct);
        }
    }
    let targets = collect_descendants_post_order_verified(root_pid, &edges, &create_times);

    let mut terminated = 0usize;
    let mut last_err: Option<String> = None;

    for pid in targets {
        if is_protected_pid(pid) {
            continue;
        }
        unsafe {
            match OpenProcess(PROCESS_TERMINATE, false, pid) {
                Ok(h) => {
                    let res = TerminateProcess(h, 1);
                    let _ = CloseHandle(h);
                    match res {
                        Ok(()) => terminated += 1,
                        Err(e) => last_err = Some(format!("TerminateProcess({pid}) failed: {e}")),
                    }
                }
                Err(e) => {
                    last_err = Some(format!("OpenProcess({pid}) failed: {e}"));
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
    if is_protected_pid(pid) {
        return Err(format!("Refusing to suspend protected PID {pid}"));
    }
    let Some(nt_suspend) = *NT_SUSPEND_PROCESS else {
        return Err("ntdll.dll!NtSuspendProcess is unavailable".to_string());
    };
    unsafe {
        let h = OpenProcess(PROCESS_SUSPEND_RESUME, false, pid)
            .map_err(|e| format!("OpenProcess({pid}, PROCESS_SUSPEND_RESUME) failed: {e}"))?;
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
    if is_protected_pid(pid) {
        return Err(format!("Refusing to resume protected PID {pid}"));
    }
    let Some(nt_resume) = *NT_RESUME_PROCESS else {
        return Err("ntdll.dll!NtResumeProcess is unavailable".to_string());
    };
    unsafe {
        let h = OpenProcess(PROCESS_SUSPEND_RESUME, false, pid)
            .map_err(|e| format!("OpenProcess({pid}, PROCESS_SUSPEND_RESUME) failed: {e}"))?;
        let status = nt_resume(h);
        let _ = CloseHandle(h);
        if status >= 0 {
            Ok(())
        } else {
            Err(format!("NtResumeProcess({pid}) failed with NTSTATUS 0x{:08X}", status as u32))
        }
    }
}

/// Set the scheduling priority class of `pid`. Rejects protected PIDs (`0`, `4`, or self).
pub fn set_process_priority(pid: u32, priority: ProcessPriority) -> Result<(), String> {
    if is_protected_pid(pid) {
        return Err(format!("Refusing to change priority of protected PID {pid}"));
    }
    unsafe {
        let h = OpenProcess(PROCESS_SET_INFORMATION, false, pid)
            .map_err(|e| format!("OpenProcess({pid}, PROCESS_SET_INFORMATION) failed: {e}"))?;
        let res = SetPriorityClass(h, priority.to_win32_flag());
        let _ = CloseHandle(h);
        res.map_err(|e| format!("SetPriorityClass({pid}, {priority:?}) failed: {e}"))
    }
}

/// Set the processor affinity mask of `pid`. Rejects `mask == 0` and protected PIDs (`0`, `4`, or self).
pub fn set_process_affinity(pid: u32, mask: usize) -> Result<(), String> {
    if mask == 0 {
        return Err("Process affinity mask must be non-zero".to_string());
    }
    if is_protected_pid(pid) {
        return Err(format!("Refusing to change affinity of protected PID {pid}"));
    }
    unsafe {
        let h = OpenProcess(PROCESS_SET_INFORMATION, false, pid)
            .map_err(|e| format!("OpenProcess({pid}, PROCESS_SET_INFORMATION) failed: {e}"))?;
        let res = SetProcessAffinityMask(h, mask);
        let _ = CloseHandle(h);
        res.map_err(|e| format!("SetProcessAffinityMask({pid}, 0x{mask:X}) failed: {e}"))
    }
}

/// Launch an executable elevated via UAC (`ShellExecuteW` with `"runas"`) for on-demand elevation handoff.
pub fn relaunch_elevated_action(exe_path: &Path, args: &str) -> Result<(), String> {
    let exe_str = exe_path.to_string_lossy();
    if exe_str.trim().is_empty() {
        return Err("Executable path must not be empty".to_string());
    }
    let wexe = wide_z(&exe_str);
    let wargs = wide_z(args);
    let rc = unsafe {
        ShellExecuteW(
            None,
            w!("runas"),
            PCWSTR(wexe.as_ptr()),
            if args.is_empty() {
                PCWSTR::null()
            } else {
                PCWSTR(wargs.as_ptr())
            },
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    let code = rc.0 as isize;
    if code > 32 {
        Ok(())
    } else {
        Err(format!("ShellExecuteW(\"runas\") failed with code {code}"))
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
        assert!(set_process_affinity(0, 0).is_err());
    }

    #[test]
    fn relaunch_elevated_action_rejects_empty_path() {
        assert!(relaunch_elevated_action(Path::new(""), "--test").is_err());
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
}
