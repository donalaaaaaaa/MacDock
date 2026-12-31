//! Process control & on-demand UAC elevation helpers (asInvoker-safe with clean AccessDenied feedback).

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY};
use windows::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, OpenProcessToken, ProcessPowerThrottling, QueryFullProcessImageNameW,
    SetPriorityClass, SetProcessInformation, TerminateProcess, IDLE_PRIORITY_CLASS, NORMAL_PRIORITY_CLASS,
    PROCESS_NAME_WIN32, PROCESS_POWER_THROTTLING_CURRENT_VERSION, PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
    PROCESS_POWER_THROTTLING_STATE, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SET_INFORMATION, PROCESS_TERMINATE,
};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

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
