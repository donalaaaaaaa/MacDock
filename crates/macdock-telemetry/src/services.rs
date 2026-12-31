//! Windows Service Control Manager (SCM) enumeration and start/stop controls.

use windows::core::PCWSTR;
use windows::Win32::Foundation::ERROR_MORE_DATA;
use windows::Win32::System::Services::{
    CloseServiceHandle, ControlService, EnumServicesStatusExW, OpenSCManagerW, OpenServiceW, StartServiceW,
    ENUM_SERVICE_STATUS_PROCESSW, SC_ENUM_PROCESS_INFO, SC_MANAGER_CONNECT, SC_MANAGER_ENUMERATE_SERVICE,
    SERVICE_CONTROL_STOP, SERVICE_PAUSED, SERVICE_RUNNING, SERVICE_START, SERVICE_STATE_ALL, SERVICE_STATUS,
    SERVICE_STOP, SERVICE_STOPPED, SERVICE_WIN32,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServiceState {
    Running,
    Stopped,
    Paused,
    Pending,
}

impl ServiceState {
    pub fn label(self) -> &'static str {
        match self {
            Self::Running => "正在运行",
            Self::Stopped => "已停止",
            Self::Paused => "已暂停",
            Self::Pending => "切换中",
        }
    }
}

#[derive(Clone, Debug)]
pub struct ServiceEntry {
    pub name: String,
    pub display_name: String,
    pub state: ServiceState,
    pub pid: u32,
}

unsafe fn from_pwstr(p: windows::core::PWSTR) -> String {
    if p.0.is_null() {
        return String::new();
    }
    let mut len = 0usize;
    while *p.0.add(len) != 0 {
        len += 1;
    }
    String::from_utf16_lossy(std::slice::from_raw_parts(p.0, len))
}

pub fn list_services() -> Vec<ServiceEntry> {
    let mut out = Vec::new();
    unsafe {
        let Ok(scm) = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT | SC_MANAGER_ENUMERATE_SERVICE)
        else {
            return out;
        };
        let mut needed = 0u32;
        let mut count = 0u32;
        let mut resume = 0u32;
        let _ = EnumServicesStatusExW(
            scm,
            SC_ENUM_PROCESS_INFO,
            SERVICE_WIN32,
            SERVICE_STATE_ALL,
            None,
            &mut needed,
            &mut count,
            Some(&mut resume),
            PCWSTR::null(),
        );
        if needed > 0 {
            let mut buf = vec![0u8; (needed as usize).saturating_add(4096)];
            let mut resume2 = 0u32;
            let res = EnumServicesStatusExW(
                scm,
                SC_ENUM_PROCESS_INFO,
                SERVICE_WIN32,
                SERVICE_STATE_ALL,
                Some(&mut buf),
                &mut needed,
                &mut count,
                Some(&mut resume2),
                PCWSTR::null(),
            );
            let ok = res.is_ok() || res.err().is_some_and(|e| e.code() == ERROR_MORE_DATA.to_hresult());
            if ok && count > 0 {
                let items = std::slice::from_raw_parts(
                    buf.as_ptr() as *const ENUM_SERVICE_STATUS_PROCESSW,
                    count as usize,
                );
                out.reserve(items.len());
                for it in items {
                    let st = match it.ServiceStatusProcess.dwCurrentState {
                        SERVICE_RUNNING => ServiceState::Running,
                        SERVICE_STOPPED => ServiceState::Stopped,
                        SERVICE_PAUSED => ServiceState::Paused,
                        _ => ServiceState::Pending,
                    };
                    out.push(ServiceEntry {
                        name: from_pwstr(it.lpServiceName),
                        display_name: from_pwstr(it.lpDisplayName),
                        state: st,
                        pid: it.ServiceStatusProcess.dwProcessId,
                    });
                }
            }
        }
        let _ = CloseServiceHandle(scm);
    }
    out.sort_by(|a, b| {
        let rank = |s: ServiceState| match s {
            ServiceState::Running => 0,
            ServiceState::Paused => 1,
            ServiceState::Pending => 2,
            ServiceState::Stopped => 3,
        };
        rank(a.state)
            .cmp(&rank(b.state))
            .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
    });
    out
}

pub fn start_service(name: &str) -> bool {
    let wname: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
    unsafe {
        let Ok(scm) = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT) else {
            return false;
        };
        let ok = OpenServiceW(scm, PCWSTR(wname.as_ptr()), SERVICE_START)
            .map(|svc| {
                let r = StartServiceW(svc, None).is_ok();
                let _ = CloseServiceHandle(svc);
                r
            })
            .unwrap_or(false);
        let _ = CloseServiceHandle(scm);
        ok
    }
}

pub fn stop_service(name: &str) -> bool {
    let wname: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
    unsafe {
        let Ok(scm) = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT) else {
            return false;
        };
        let ok = OpenServiceW(scm, PCWSTR(wname.as_ptr()), SERVICE_STOP)
            .map(|svc| {
                let mut st = SERVICE_STATUS::default();
                let r = ControlService(svc, SERVICE_CONTROL_STOP, &mut st).is_ok();
                let _ = CloseServiceHandle(svc);
                r
            })
            .unwrap_or(false);
        let _ = CloseServiceHandle(scm);
        ok
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scm_lists_windows_services() {
        let svcs = list_services();
        assert!(svcs.len() >= 10, "expected Windows services, got {}", svcs.len());
    }
}
