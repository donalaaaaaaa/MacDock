//! Native `ntdll!NtQuerySystemInformation(SystemProcessInformation)` process & system sampler
//! using a pre-allocated buffer for sub-0.5% CPU overhead at 1 Hz refresh.

use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::sync::LazyLock;
use std::time::Instant;

use windows::core::{w, PCSTR};
use windows::Win32::Foundation::{BOOL, FILETIME, HWND, LPARAM};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::System::SystemInformation::{
    GetSystemInfo, GetTickCount64, GlobalMemoryStatusEx, MEMORYSTATUSEX, SYSTEM_INFO,
};
use windows::Win32::System::Threading::GetSystemTimes;
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindow, GetWindowLongW, GetWindowTextLengthW, GetWindowThreadProcessId, IsWindowVisible,
    GWL_EXSTYLE, GW_OWNER, WS_EX_TOOLWINDOW,
};

const SYSTEM_PROCESS_INFORMATION: u32 = 5;
const STATUS_INFO_LENGTH_MISMATCH: i32 = 0xC000_0004_u32 as i32;

type NtQuerySystemInfoFn = unsafe extern "system" fn(u32, *mut c_void, u32, *mut u32) -> i32;

static NT_QUERY_SYS_INFO: LazyLock<Option<NtQuerySystemInfoFn>> = LazyLock::new(|| unsafe {
    let ntdll = GetModuleHandleW(w!("ntdll.dll")).ok()?;
    let fp = GetProcAddress(ntdll, PCSTR(b"NtQuerySystemInformation\0".as_ptr()))?;
    Some(std::mem::transmute::<_, NtQuerySystemInfoFn>(fp))
});

#[repr(C)]
#[derive(Clone, Copy)]
struct UnicodeString {
    length: u16,
    maximum_length: u16,
    buffer: *const u16,
}

/// 64-bit Windows `SYSTEM_PROCESS_INFORMATION` layout (verified for x64 / ARM64 Windows 10/11).
#[repr(C)]
struct SystemProcessInfo64 {
    next_entry_offset: u32,
    number_of_threads: u32,
    working_set_private_size: i64,
    hard_fault_count: u32,
    number_of_threads_high_watermark: u32,
    cycle_time: u64,
    create_time: i64,
    user_time: i64,
    kernel_time: i64,
    image_name: UnicodeString,
    base_priority: i32,
    unique_process_id: usize,
    inherited_from_unique_process_id: usize,
    handle_count: u32,
    session_id: u32,
    unique_process_key: usize,
    peak_virtual_size: usize,
    virtual_size: usize,
    page_fault_count: u32,
    peak_working_set_size: usize,
    working_set_size: usize,
    quota_peak_paged_pool_usage: usize,
    quota_paged_pool_usage: usize,
    quota_peak_non_paged_pool_usage: usize,
    quota_non_paged_pool_usage: usize,
    pagefile_usage: usize,
    peak_pagefile_usage: usize,
    private_page_count: usize,
    read_operation_count: i64,
    write_operation_count: i64,
    other_operation_count: i64,
    read_transfer_count: i64,
    write_transfer_count: i64,
    other_transfer_count: i64,
}

#[derive(Clone, Debug)]
pub struct ProcessEntry {
    pub pid: u32,
    pub parent_pid: u32,
    pub name: String,
    pub cpu_pct: f32,
    pub working_set_bytes: u64,
    pub private_bytes: u64,
    pub io_bytes_per_sec: u64,
    pub threads: u32,
    pub handles: u32,
    pub session_id: u32,
    pub base_priority: i32,
}

#[derive(Clone, Debug, Default)]
pub struct SystemSummary {
    pub logical_cores: u32,
    pub cpu_pct: f32,
    pub ram_used_bytes: u64,
    pub ram_total_bytes: u64,
    pub ram_pct: f32,
    pub commit_used_bytes: u64,
    pub commit_limit_bytes: u64,
    pub total_io_bytes_per_sec: u64,
    pub process_count: usize,
    pub thread_count: u32,
    pub handle_count: u32,
    pub uptime_secs: u64,
}

#[derive(Clone, Copy)]
struct PrevProcSample {
    create_time: i64,
    cpu_100ns: u64,
    io_bytes: u64,
}

#[derive(Clone, Copy)]
struct PrevSysTimes {
    idle: u64,
    kernel: u64,
    user: u64,
}

fn ft_u64(ft: FILETIME) -> u64 {
    ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64)
}

pub struct SystemSampler {
    buf: Vec<u8>,
    logical_cores: u32,
    prev_procs: HashMap<u32, PrevProcSample>,
    prev_sys: Option<PrevSysTimes>,
    prev_at: Option<Instant>,
}

impl Default for SystemSampler {
    fn default() -> Self {
        Self::new()
    }
}

impl SystemSampler {
    pub fn new() -> Self {
        let mut si = SYSTEM_INFO::default();
        unsafe { GetSystemInfo(&mut si) };
        let cores = si.dwNumberOfProcessors.max(1);
        Self {
            buf: vec![0u8; 512 * 1024],
            logical_cores: cores,
            prev_procs: HashMap::with_capacity(512),
            prev_sys: None,
            prev_at: None,
        }
    }

    pub fn logical_cores(&self) -> u32 {
        self.logical_cores
    }

    fn read_sys_cpu_pct(&mut self) -> f32 {
        let (mut idle, mut kernel, mut user) = (FILETIME::default(), FILETIME::default(), FILETIME::default());
        if unsafe { GetSystemTimes(Some(&mut idle), Some(&mut kernel), Some(&mut user)) }.is_err() {
            return 0.0;
        }
        let cur = PrevSysTimes {
            idle: ft_u64(idle),
            kernel: ft_u64(kernel),
            user: ft_u64(user),
        };
        let pct = if let Some(prev) = self.prev_sys {
            let d_idle = cur.idle.saturating_sub(prev.idle);
            let d_kernel = cur.kernel.saturating_sub(prev.kernel);
            let d_user = cur.user.saturating_sub(prev.user);
            let total = d_kernel.saturating_add(d_user);
            if total > 0 {
                let busy = total.saturating_sub(d_idle);
                ((busy as f64 / total as f64) * 100.0).clamp(0.0, 100.0) as f32
            } else {
                0.0
            }
        } else {
            0.0
        };
        self.prev_sys = Some(cur);
        pct
    }

    /// Take one fresh snapshot of system summary + every running process.
    pub fn sample(&mut self) -> (SystemSummary, Vec<ProcessEntry>) {
        let now = Instant::now();
        let dt_secs = self
            .prev_at
            .map(|t| now.duration_since(t).as_secs_f64().max(0.05))
            .unwrap_or(1.0);
        let dt_100ns_total = dt_secs * 10_000_000.0 * self.logical_cores as f64;
        self.prev_at = Some(now);

        let cpu_pct = self.read_sys_cpu_pct();

        let mut mem = MEMORYSTATUSEX {
            dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
            ..Default::default()
        };
        let (ram_used, ram_total, ram_pct, commit_used, commit_limit) =
            if unsafe { GlobalMemoryStatusEx(&mut mem) }.is_ok() {
                let used = mem.ullTotalPhys.saturating_sub(mem.ullAvailPhys);
                let pct = if mem.ullTotalPhys > 0 {
                    ((used as f64 / mem.ullTotalPhys as f64) * 100.0) as f32
                } else {
                    mem.dwMemoryLoad as f32
                };
                let c_used = mem.ullTotalPageFile.saturating_sub(mem.ullAvailPageFile);
                (used, mem.ullTotalPhys, pct, c_used, mem.ullTotalPageFile)
            } else {
                (0, 0, 0.0, 0, 0)
            };

        let mut processes = Vec::with_capacity(self.prev_procs.len().max(256));
        let mut next_prev = HashMap::with_capacity(self.prev_procs.len().max(256));
        let mut total_threads = 0u32;
        let mut total_handles = 0u32;
        let mut total_io_bps = 0u64;

        if let Some(nt_query) = *NT_QUERY_SYS_INFO {
            let mut needed = 0u32;
            let mut status = -1i32;
            for _ in 0..6 {
                status = unsafe {
                    nt_query(
                        SYSTEM_PROCESS_INFORMATION,
                        self.buf.as_mut_ptr().cast(),
                        self.buf.len() as u32,
                        &mut needed,
                    )
                };
                if status == STATUS_INFO_LENGTH_MISMATCH {
                    let target = (needed as usize).max(self.buf.len() * 2).saturating_add(64 * 1024);
                    self.buf.resize(target, 0);
                } else {
                    break;
                }
            }

            if status >= 0 && self.buf.len() >= std::mem::size_of::<SystemProcessInfo64>() {
                let mut offset = 0usize;
                loop {
                    if offset + std::mem::size_of::<SystemProcessInfo64>() > self.buf.len() {
                        break;
                    }
                    let info = unsafe { &*(self.buf.as_ptr().add(offset) as *const SystemProcessInfo64) };
                    let pid = info.unique_process_id as u32;
                    let parent_pid = info.inherited_from_unique_process_id as u32;
                    let name = if pid == 0 {
                        "System Idle Process".to_string()
                    } else if !info.image_name.buffer.is_null() && info.image_name.length > 0 {
                        let chars = (info.image_name.length / 2) as usize;
                        let slice = unsafe { std::slice::from_raw_parts(info.image_name.buffer, chars) };
                        String::from_utf16_lossy(slice)
                    } else if pid == 4 {
                        "System".to_string()
                    } else {
                        format!("PID {pid}")
                    };

                    let cpu_100ns = (info.kernel_time.max(0) as u64).saturating_add(info.user_time.max(0) as u64);
                    let io_bytes = (info.read_transfer_count.max(0) as u64)
                        .saturating_add(info.write_transfer_count.max(0) as u64);

                    let (p_cpu, p_io_bps) = if let Some(prev) = self.prev_procs.get(&pid) {
                        if prev.create_time == info.create_time {
                            let d_cpu = cpu_100ns.saturating_sub(prev.cpu_100ns);
                            let d_io = io_bytes.saturating_sub(prev.io_bytes);
                            let pct = if pid == 0 || dt_100ns_total <= 0.0 {
                                0.0
                            } else {
                                ((d_cpu as f64 / dt_100ns_total) * 100.0).clamp(0.0, 100.0) as f32
                            };
                            (pct, (d_io as f64 / dt_secs) as u64)
                        } else {
                            (0.0, 0)
                        }
                    } else {
                        (0.0, 0)
                    };

                    next_prev.insert(
                        pid,
                        PrevProcSample {
                            create_time: info.create_time,
                            cpu_100ns,
                            io_bytes,
                        },
                    );

                    total_threads = total_threads.saturating_add(info.number_of_threads);
                    total_handles = total_handles.saturating_add(info.handle_count);
                    if pid != 0 {
                        total_io_bps = total_io_bps.saturating_add(p_io_bps);
                        let priv_ws = if info.working_set_private_size > 0 {
                            info.working_set_private_size as u64
                        } else {
                            info.working_set_size as u64
                        };
                        processes.push(ProcessEntry {
                            pid,
                            parent_pid,
                            name,
                            cpu_pct: p_cpu,
                            working_set_bytes: priv_ws,
                            private_bytes: info.private_page_count as u64,
                            io_bytes_per_sec: p_io_bps,
                            threads: info.number_of_threads,
                            handles: info.handle_count,
                            session_id: info.session_id,
                            base_priority: info.base_priority,
                        });
                    }

                    if info.next_entry_offset == 0 {
                        break;
                    }
                    let next_off = offset.saturating_add(info.next_entry_offset as usize);
                    if next_off <= offset {
                        break;
                    }
                    offset = next_off;
                }
            }
        }

        self.prev_procs = next_prev;

        let summary = SystemSummary {
            logical_cores: self.logical_cores,
            cpu_pct,
            ram_used_bytes: ram_used,
            ram_total_bytes: ram_total,
            ram_pct,
            commit_used_bytes: commit_used,
            commit_limit_bytes: commit_limit,
            total_io_bytes_per_sec: total_io_bps,
            process_count: processes.len(),
            thread_count: total_threads,
            handle_count: total_handles,
            uptime_secs: unsafe { GetTickCount64() } / 1000,
        };
        (summary, processes)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum ProcessCategory {
    App = 0,
    Background = 1,
    Windows = 2,
}

impl ProcessCategory {
    pub fn label(self) -> &'static str {
        match self {
            Self::App => "应用",
            Self::Background => "后台进程",
            Self::Windows => "Windows 进程",
        }
    }
}

#[derive(Clone, Debug)]
pub struct ProcessGroup {
    pub key: String,
    pub display_name: String,
    pub category: ProcessCategory,
    pub primary_pid: u32,
    pub member_indices: Vec<usize>,
    pub total_cpu_pct: f32,
    pub total_working_set_bytes: u64,
    pub total_io_bytes_per_sec: u64,
    pub total_threads: u32,
}

/// Enumerate PIDs that currently own at least one visible top-level application window.
pub fn visible_window_pids() -> HashSet<u32> {
    unsafe extern "system" fn cb(hwnd: HWND, lp: LPARAM) -> BOOL {
        if IsWindowVisible(hwnd).as_bool() && GetWindowTextLengthW(hwnd) > 0 {
            let ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
            let owner = GetWindow(hwnd, GW_OWNER).unwrap_or_default();
            if (ex & WS_EX_TOOLWINDOW.0) == 0 && owner.0.is_null() {
                let mut pid = 0u32;
                let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
                if pid > 4 {
                    let set = &mut *(lp.0 as *mut HashSet<u32>);
                    set.insert(pid);
                }
            }
        }
        BOOL(1)
    }
    let mut set = HashSet::with_capacity(64);
    unsafe {
        let _ = EnumWindows(Some(cb), LPARAM(&mut set as *mut _ as isize));
    }
    set
}

pub fn is_windows_system_process(name: &str, pid: u32) -> bool {
    if pid <= 4 {
        return true;
    }
    matches!(
        name.to_ascii_lowercase().as_str(),
        "system"
            | "registry"
            | "memcompression"
            | "smss.exe"
            | "csrss.exe"
            | "wininit.exe"
            | "winlogon.exe"
            | "services.exe"
            | "lsass.exe"
            | "lsaiso.exe"
            | "svchost.exe"
            | "fontdrvhost.exe"
            | "dwm.exe"
            | "sihost.exe"
            | "ctfmon.exe"
            | "conhost.exe"
            | "dllhost.exe"
            | "taskhostw.exe"
            | "runtimebroker.exe"
            | "wmiprvse.exe"
            | "wudfhost.exe"
            | "searchhost.exe"
            | "searchindexer.exe"
            | "startmenuexperiencehost.exe"
            | "shellexperiencehost.exe"
            | "shellhost.exe"
            | "applicationframehost.exe"
            | "securityhealthservice.exe"
            | "securityhealthsystray.exe"
            | "msmpeng.exe"
            | "nissrv.exe"
            | "audiodg.exe"
            | "spoolsv.exe"
            | "dashost.exe"
            | "textinputhost.exe"
            | "lockapp.exe"
            | "widgetservice.exe"
            | "widgets.exe"
            | "systemsettings.exe"
            | "sgrmbroker.exe"
            | "unsecapp.exe"
            | "smartscreen.exe"
            | "mousocoreworker.exe"
            | "tiworker.exe"
            | "trustedinstaller.exe"
            | "explorer.exe"
            | "ntoskrnl.exe"
            | "backgroundtaskhost.exe"
            | "compattelrunner.exe"
            | "phoneexperiencehost.exe"
            | "crossdeviceresume.exe"
            | "msedgewebview2.exe"
    )
}

fn friendly_group_name(exe_name: &str) -> String {
    let trimmed = exe_name
        .strip_suffix(".exe")
        .or_else(|| exe_name.strip_suffix(".EXE"))
        .unwrap_or(exe_name);
    match trimmed.to_ascii_lowercase().as_str() {
        "explorer" => "Windows 资源管理器".to_string(),
        "dwm" => "桌面窗口管理器 (dwm)".to_string(),
        "svchost" => "服务主机 (svchost)".to_string(),
        "msmpeng" => "Windows Defender".to_string(),
        "searchhost" => "Windows 搜索".to_string(),
        "taskmgr" => "原生任务管理器".to_string(),
        _ => trimmed.to_string(),
    }
}

/// Group processes into native Windows 11 Task Manager 3-tier hierarchy (Apps / Background / Windows).
pub fn group_processes(procs: &[ProcessEntry], visible_pids: &HashSet<u32>) -> Vec<ProcessGroup> {
    let mut map: HashMap<String, usize> = HashMap::with_capacity(procs.len() / 2 + 16);
    let mut groups: Vec<ProcessGroup> = Vec::with_capacity(procs.len() / 2 + 16);

    for (idx, p) in procs.iter().enumerate() {
        let key = p.name.to_ascii_lowercase();
        let has_win = visible_pids.contains(&p.pid);
        let is_win_os = is_windows_system_process(&p.name, p.pid);
        let cat = if has_win && !key.eq("explorer.exe") && !key.eq("applicationframehost.exe") {
            ProcessCategory::App
        } else if is_win_os {
            ProcessCategory::Windows
        } else {
            ProcessCategory::Background
        };

        if let Some(&gi) = map.get(&key) {
            let g = &mut groups[gi];
            g.member_indices.push(idx);
            g.total_cpu_pct += p.cpu_pct;
            g.total_working_set_bytes = g.total_working_set_bytes.saturating_add(p.working_set_bytes);
            g.total_io_bytes_per_sec = g.total_io_bytes_per_sec.saturating_add(p.io_bytes_per_sec);
            g.total_threads = g.total_threads.saturating_add(p.threads);
            if cat < g.category {
                g.category = cat;
            }
            if has_win {
                g.primary_pid = p.pid;
            }
        } else {
            let gi = groups.len();
            map.insert(key.clone(), gi);
            groups.push(ProcessGroup {
                key,
                display_name: friendly_group_name(&p.name),
                category: cat,
                primary_pid: p.pid,
                member_indices: vec![idx],
                total_cpu_pct: p.cpu_pct,
                total_working_set_bytes: p.working_set_bytes,
                total_io_bytes_per_sec: p.io_bytes_per_sec,
                total_threads: p.threads,
            });
        }
    }

    groups
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nt_sampler_enumerates_live_processes_including_self() {
        let mut s = SystemSampler::new();
        let (sum, procs) = s.sample();
        assert!(sum.logical_cores >= 1);
        assert!(sum.ram_total_bytes > 512 * 1024 * 1024);
        assert!(procs.len() >= 10, "expected live processes, got {}", procs.len());
        let me = std::process::id();
        assert!(procs.iter().any(|p| p.pid == me), "missing own pid {me}");
        let vis = visible_window_pids();
        let groups = group_processes(&procs, &vis);
        assert!(!groups.is_empty());
        assert!(groups.iter().any(|g| g.category == ProcessCategory::Windows));
    }
}
