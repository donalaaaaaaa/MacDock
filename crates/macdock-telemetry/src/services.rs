//! Windows Service Control Manager (SCM) enumeration and start/stop controls.

use windows::core::PCWSTR;
use windows::Win32::Foundation::ERROR_MORE_DATA;
use windows::Win32::System::Services::{
    CloseServiceHandle, ControlService, EnumServicesStatusExW, OpenSCManagerW, OpenServiceW, StartServiceW,
    ENUM_SERVICE_STATUS_PROCESSW, SC_ENUM_PROCESS_INFO, SC_HANDLE, SC_MANAGER_CONNECT, SC_MANAGER_ENUMERATE_SERVICE,
    SERVICE_CONTROL_STOP, SERVICE_PAUSED, SERVICE_RUNNING, SERVICE_START, SERVICE_STATE_ALL, SERVICE_STATUS,
    SERVICE_STOP, SERVICE_STOPPED, SERVICE_WIN32,
};

const MAX_SVC_BUF: usize = 16 * 1024 * 1024;
const MAX_SVC_STR_UNITS: usize = 4096;

/// RAII guard guaranteeing `CloseServiceHandle` is called on every exit/error/unwind path.
struct ScHandleGuard(SC_HANDLE);

impl Drop for ScHandleGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseServiceHandle(self.0);
            }
            self.0 = SC_HANDLE::default();
        }
    }
}

pub(crate) fn bounded_service_init_len(needed: u32) -> usize {
    (needed as usize)
        .saturating_add(4096)
        .clamp(64 * 1024, MAX_SVC_BUF)
}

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

/// Safely decode a NUL-terminated UTF-16 string pointer guaranteed to lie inside `buf`,
/// without alignment assumptions or reading past `buf`'s end.
fn read_pwstr_bounded(buf: &[u8], p: windows::core::PWSTR) -> String {
    if p.0.is_null() {
        return String::new();
    }
    let buf_start = buf.as_ptr() as usize;
    let Some(buf_end) = buf_start.checked_add(buf.len()) else {
        return String::new();
    };
    let str_start = p.0 as usize;
    if str_start < buf_start || str_start >= buf_end {
        return String::new();
    }
    let rel = str_start - buf_start;
    let mut units = Vec::new();
    for &chunk in buf[rel..].as_chunks::<2>().0.iter().take(MAX_SVC_STR_UNITS) {
        let code = u16::from_ne_bytes(chunk);
        if code == 0 {
            break;
        }
        units.push(code);
    }
    String::from_utf16_lossy(&units)
}

/// Safely parse up to `count` `ENUM_SERVICE_STATUS_PROCESSW` entries from a byte buffer using
/// `ptr::read_unaligned`, checked offset arithmetic, and strict buffer bounds checks.
pub(crate) fn parse_service_entries(buf: &[u8], count: usize, out: &mut Vec<ServiceEntry>) {
    let entry_size = std::mem::size_of::<ENUM_SERVICE_STATUS_PROCESSW>();
    if entry_size == 0 || count == 0 {
        return;
    }
    let max_entries = buf.len() / entry_size;
    let n = count.min(max_entries);
    out.reserve(n);
    for i in 0..n {
        let Some(off) = i.checked_mul(entry_size) else {
            break;
        };
        let Some(end) = off.checked_add(entry_size) else {
            break;
        };
        if end > buf.len() {
            break;
        }
        let it = unsafe { std::ptr::read_unaligned(buf.as_ptr().add(off).cast::<ENUM_SERVICE_STATUS_PROCESSW>()) };
        let st = match it.ServiceStatusProcess.dwCurrentState {
            SERVICE_RUNNING => ServiceState::Running,
            SERVICE_STOPPED => ServiceState::Stopped,
            SERVICE_PAUSED => ServiceState::Paused,
            _ => ServiceState::Pending,
        };
        out.push(ServiceEntry {
            name: read_pwstr_bounded(buf, it.lpServiceName),
            display_name: read_pwstr_bounded(buf, it.lpDisplayName),
            state: st,
            pid: it.ServiceStatusProcess.dwProcessId,
        });
    }
}

pub fn list_services() -> Vec<ServiceEntry> {
    let mut out = Vec::new();
    unsafe {
        let Ok(scm_raw) =
            OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT | SC_MANAGER_ENUMERATE_SERVICE)
        else {
            return out;
        };
        let scm = ScHandleGuard(scm_raw);
        let mut needed = 0u32;
        let mut count = 0u32;
        let mut resume = 0u32;
        let _ = EnumServicesStatusExW(
            scm.0,
            SC_ENUM_PROCESS_INFO,
            SERVICE_WIN32,
            SERVICE_STATE_ALL,
            None,
            &mut needed,
            &mut count,
            Some(&mut resume),
            PCWSTR::null(),
        );
        let init_len = bounded_service_init_len(needed);
        let mut buf = vec![0u8; init_len];
        resume = 0;

        for _ in 0..64 {
            needed = 0;
            count = 0;
            let res = EnumServicesStatusExW(
                scm.0,
                SC_ENUM_PROCESS_INFO,
                SERVICE_WIN32,
                SERVICE_STATE_ALL,
                Some(&mut buf),
                &mut needed,
                &mut count,
                Some(&mut resume),
                PCWSTR::null(),
            );
            let more_data = res
                .as_ref()
                .err()
                .is_some_and(|e| e.code() == ERROR_MORE_DATA.to_hresult());
            if res.is_ok() || more_data {
                if count > 0 {
                    parse_service_entries(&buf, count as usize, &mut out);
                }
                if res.is_ok() {
                    break;
                }
                // `ERROR_MORE_DATA`: resize if buffer couldn't fit remaining data and continue with `resume`.
                if count == 0 && needed == 0 {
                    break;
                }
                let target = (needed as usize).saturating_add(4096);
                if target > buf.len() {
                    buf.resize(target.min(MAX_SVC_BUF), 0);
                } else if count == 0 {
                    let doubled = buf.len().saturating_mul(2).min(MAX_SVC_BUF);
                    if doubled == buf.len() {
                        break;
                    }
                    buf.resize(doubled, 0);
                }
            } else {
                break;
            }
        }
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

fn is_valid_service_name(name: &str) -> bool {
    !name.is_empty() && !name.contains('\0')
}

pub fn start_service(name: &str) -> bool {
    if !is_valid_service_name(name) {
        return false;
    }
    let wname: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
    unsafe {
        let Ok(scm_raw) = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT) else {
            return false;
        };
        let scm = ScHandleGuard(scm_raw);
        let Ok(svc_raw) = OpenServiceW(scm.0, PCWSTR(wname.as_ptr()), SERVICE_START) else {
            return false;
        };
        let svc = ScHandleGuard(svc_raw);
        StartServiceW(svc.0, None).is_ok()
    }
}

pub fn stop_service(name: &str) -> bool {
    if !is_valid_service_name(name) {
        return false;
    }
    let wname: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
    unsafe {
        let Ok(scm_raw) = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT) else {
            return false;
        };
        let scm = ScHandleGuard(scm_raw);
        let Ok(svc_raw) = OpenServiceW(scm.0, PCWSTR(wname.as_ptr()), SERVICE_STOP) else {
            return false;
        };
        let svc = ScHandleGuard(svc_raw);
        let mut st = SERVICE_STATUS::default();
        ControlService(svc.0, SERVICE_CONTROL_STOP, &mut st).is_ok()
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

    #[test]
    fn parse_service_entries_handles_unaligned_buffers_and_bounds() {
        let entry_size = std::mem::size_of::<ENUM_SERVICE_STATUS_PROCESSW>();
        let svc_name: Vec<u16> = "Spooler\0".encode_utf16().collect();
        let disp_name: Vec<u16> = "Print Spooler\0".encode_utf16().collect();

        // Intentionally start at +1 byte offset to verify unaligned read safety.
        let mut backing = vec![0u8; 1 + entry_size + (svc_name.len() + disp_name.len()) * 2 + 8];
        let unaligned = &mut backing[1..];

        let name_off = entry_size;
        for (i, &u) in svc_name.iter().enumerate() {
            unaligned[name_off + i * 2..name_off + i * 2 + 2].copy_from_slice(&u.to_ne_bytes());
        }
        let disp_off = name_off + svc_name.len() * 2;
        for (i, &u) in disp_name.iter().enumerate() {
            unaligned[disp_off + i * 2..disp_off + i * 2 + 2].copy_from_slice(&u.to_ne_bytes());
        }

        let mut raw: ENUM_SERVICE_STATUS_PROCESSW = unsafe { std::mem::zeroed() };
        raw.lpServiceName = windows::core::PWSTR(unsafe { unaligned.as_mut_ptr().add(name_off).cast::<u16>() });
        raw.lpDisplayName = windows::core::PWSTR(unsafe { unaligned.as_mut_ptr().add(disp_off).cast::<u16>() });
        raw.ServiceStatusProcess.dwCurrentState = SERVICE_RUNNING;
        raw.ServiceStatusProcess.dwProcessId = 777;
        unsafe {
            std::ptr::write_unaligned(unaligned.as_mut_ptr().cast::<ENUM_SERVICE_STATUS_PROCESSW>(), raw);
        }

        let mut out = Vec::new();
        // Passing an inflated count (99) must clamp strictly to what fits in the buffer.
        parse_service_entries(unaligned, 99, &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].name, "Spooler");
        assert_eq!(out[0].display_name, "Print Spooler");
        assert_eq!(out[0].state, ServiceState::Running);
        assert_eq!(out[0].pid, 777);

        // Truncated buffer smaller than one struct yields zero entries.
        let mut empty_out = Vec::new();
        parse_service_entries(&unaligned[..entry_size - 1], 1, &mut empty_out);
        assert!(empty_out.is_empty());
    }

    #[test]
    fn service_control_rejects_empty_and_nul_names() {
        assert!(!start_service(""));
        assert!(!stop_service(""));
        assert!(!start_service("Spooler\0extra"));
        assert!(!stop_service("Spooler\0extra"));
    }

    #[test]
    fn service_init_len_and_unterminated_pwstr_are_strictly_bounded() {
        assert_eq!(bounded_service_init_len(0), 64 * 1024);
        assert_eq!(bounded_service_init_len(u32::MAX), MAX_SVC_BUF);

        // Out-of-bounds pointer outside buf returns empty string safely.
        let buf = [0u8; 16];
        let oob_ptr = windows::core::PWSTR(unsafe { buf.as_ptr().add(buf.len()) as *mut u16 });
        assert_eq!(read_pwstr_bounded(&buf, oob_ptr), "");

        // Unterminated UTF-16 string stops cleanly at buffer end (and caps at MAX_SVC_STR_UNITS).
        let mut no_nul = vec![0u8; 12];
        for i in 0..6 {
            no_nul[i * 2..i * 2 + 2].copy_from_slice(&(b'A' as u16).to_ne_bytes());
        }
        let ptr = windows::core::PWSTR(no_nul.as_mut_ptr().cast::<u16>());
        assert_eq!(read_pwstr_bounded(&no_nul, ptr), "AAAAAA");
    }
}
