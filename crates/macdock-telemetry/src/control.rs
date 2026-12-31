//! Process control & on-demand UAC elevation helpers (asInvoker-safe with clean AccessDenied feedback).

use windows::core::{w, PCSTR, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, DeleteDC, DeleteObject, GetDIBits, BITMAP, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS,
};
use windows::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, OpenProcessToken, ProcessPowerThrottling, QueryFullProcessImageNameW,
    SetPriorityClass, SetProcessInformation, TerminateProcess, IDLE_PRIORITY_CLASS, NORMAL_PRIORITY_CLASS,
    PROCESS_NAME_WIN32, PROCESS_POWER_THROTTLING_CURRENT_VERSION, PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
    PROCESS_POWER_THROTTLING_STATE, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SET_INFORMATION, PROCESS_SET_QUOTA,
    PROCESS_TERMINATE,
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

/// Launch stock Windows Task Manager (`taskmgr.exe`) directly.
pub fn launch_stock_taskmgr() {
    unsafe {
        let _ = ShellExecuteW(
            None,
            w!("open"),
            w!("taskmgr.exe"),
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
    let arg = format!("/select,\"{path}\"");
    let warg = wide_z(&arg);
    let r = unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            w!("explorer.exe"),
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
        let mut bm = BITMAP::default();
        let got_bm = windows::Win32::Graphics::Gdi::GetObjectW(
            hbm,
            std::mem::size_of::<BITMAP>() as i32,
            Some(&mut bm as *mut _ as *mut _),
        ) > 0;
        let out = if got_bm && bm.bmWidth > 0 && bm.bmHeight > 0 {
            let w = bm.bmWidth as u32;
            let h = bm.bmHeight as u32;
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
            let mut bgra = vec![0u8; (w * h * 4) as usize];
            let hdc = CreateCompatibleDC(None);
            let lines = GetDIBits(hdc, hbm, 0, h, Some(bgra.as_mut_ptr().cast()), &mut bi, DIB_RGB_COLORS);
            let _ = DeleteDC(hdc);
            if lines > 0 {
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
