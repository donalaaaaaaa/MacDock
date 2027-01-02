//! Native `ntdll!NtQuerySystemInformation(SystemProcessInformation)` process & system sampler
//! using a pre-allocated buffer for sub-0.5% CPU overhead at 1 Hz refresh.

use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::sync::LazyLock;
use std::time::Instant;

use windows::core::{w, PCSTR};
use windows::Win32::Foundation::{BOOL, FILETIME, HWND, LPARAM, WPARAM};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::System::SystemInformation::{
    GetSystemInfo, GetTickCount64, GlobalMemoryStatusEx, MEMORYSTATUSEX, SYSTEM_INFO,
};
use windows::Win32::System::Threading::GetSystemTimes;
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindow, GetWindowLongW, GetWindowThreadProcessId, IsHungAppWindow, IsWindowVisible,
    SendMessageTimeoutW, GWL_EXSTYLE, GW_OWNER, SMTO_ABORTIFHUNG, SMTO_BLOCK, WM_GETTEXTLENGTH, WS_EX_TOOLWINDOW,
};

const SYSTEM_PROCESS_INFORMATION: u32 = 5;
const STATUS_INFO_LENGTH_MISMATCH: i32 = 0xC000_0004_u32 as i32;
const INITIAL_SYS_PROC_BUF: usize = 512 * 1024;
const MAX_SYS_PROC_BUF: usize = 64 * 1024 * 1024;
const WINDOW_TEXT_TIMEOUT_MS: u32 = 50;

type NtQuerySystemInfoFn = unsafe extern "system" fn(u32, *mut c_void, u32, *mut u32) -> i32;

static NT_QUERY_SYS_INFO: LazyLock<Option<NtQuerySystemInfoFn>> = LazyLock::new(|| unsafe {
    let ntdll = GetModuleHandleW(w!("ntdll.dll")).ok()?;
    let fp = GetProcAddress(ntdll, PCSTR(c"NtQuerySystemInformation".as_ptr().cast::<u8>()))?;
    Some(std::mem::transmute::<unsafe extern "system" fn() -> isize, NtQuerySystemInfoFn>(fp))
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
pub(crate) struct ParsedSystemProcess {
    pub pid: u32,
    pub parent_pid: u32,
    pub name: String,
    pub create_time: i64,
    pub cpu_100ns: u64,
    pub io_bytes: u64,
    pub working_set_private_size: i64,
    pub working_set_size: usize,
    pub number_of_threads: u32,
    pub handle_count: u32,
    pub session_id: u32,
}

/// Safely decode an in-buffer `UNICODE_STRING` without alignment assumptions or out-of-bounds reads.
fn decode_unicode_string_in_buf(buf: &[u8], us: UnicodeString) -> Option<String> {
    if us.buffer.is_null() || us.length < 2 {
        return None;
    }
    let byte_len = (us.length as usize) & !1;
    if byte_len == 0 {
        return None;
    }
    let buf_start = buf.as_ptr() as usize;
    let buf_end = buf_start.checked_add(buf.len())?;
    let str_start = us.buffer as usize;
    let str_end = str_start.checked_add(byte_len)?;
    if str_start < buf_start || str_end > buf_end {
        return None;
    }
    let rel = str_start - buf_start;
    let rel_end = rel.checked_add(byte_len)?;
    let slice = buf.get(rel..rel_end)?;
    let mut decoded = String::with_capacity(byte_len / 2);
    for r in char::decode_utf16(
        slice
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| u16::from_ne_bytes(c)),
    ) {
        decoded.push(r.unwrap_or(char::REPLACEMENT_CHARACTER));
    }
    Some(decoded)
}

/// Compute the next bounded buffer size for `NtQuerySystemInformation(SystemProcessInformation)`,
/// preventing integer overflow and runaway allocations on anomalous `ReturnLength` values.
pub(crate) fn next_process_buffer_size(current_len: usize, needed: u32) -> Option<usize> {
    if current_len >= MAX_SYS_PROC_BUF {
        return None;
    }
    let doubled = current_len.saturating_mul(2);
    let target = (needed as usize)
        .max(doubled)
        .saturating_add(64 * 1024)
        .min(MAX_SYS_PROC_BUF);
    (target > current_len).then_some(target)
}

/// Stream-parse a raw `NtQuerySystemInformation(SystemProcessInformation)` byte buffer safely
/// using `ptr::read_unaligned`, `checked_add`, and strict buffer bounds checks without allocating
/// an intermediate `Vec<ParsedSystemProcess>`.
pub(crate) fn visit_system_process_buffer(buf: &[u8], mut on_proc: impl FnMut(ParsedSystemProcess)) {
    let entry_size = std::mem::size_of::<SystemProcessInfo64>();
    if buf.len() < entry_size {
        return;
    }
    let mut offset = 0usize;
    while let Some(entry_end) = offset.checked_add(entry_size) {
        if entry_end > buf.len() {
            break;
        }
        let info = unsafe { std::ptr::read_unaligned(buf.as_ptr().add(offset).cast::<SystemProcessInfo64>()) };
        let pid = info.unique_process_id as u32;
        let parent_pid = info.inherited_from_unique_process_id as u32;
        let name = if pid == 0 {
            "System Idle Process".to_string()
        } else if let Some(decoded) = decode_unicode_string_in_buf(buf, info.image_name) {
            decoded
        } else if pid == 4 {
            "System".to_string()
        } else {
            format!("PID {pid}")
        };

        let cpu_100ns = (info.kernel_time.max(0) as u64).saturating_add(info.user_time.max(0) as u64);
        let io_bytes = (info.read_transfer_count.max(0) as u64)
            .saturating_add(info.write_transfer_count.max(0) as u64);

        on_proc(ParsedSystemProcess {
            pid,
            parent_pid,
            name,
            create_time: info.create_time,
            cpu_100ns,
            io_bytes,
            working_set_private_size: info.working_set_private_size,
            working_set_size: info.working_set_size,
            number_of_threads: info.number_of_threads,
            handle_count: info.handle_count,
            session_id: info.session_id,
        });

        if info.next_entry_offset == 0 {
            break;
        }
        let step = info.next_entry_offset as usize;
        // Reject overlapping/corrupt offsets (< entry_size) to guarantee strict non-overlapping
        // forward progress and prevent cycles or O(buf.len()) DoS amplification.
        if step < entry_size {
            break;
        }
        let Some(next_off) = offset.checked_add(step) else {
            break;
        };
        if next_off <= offset || next_off >= buf.len() {
            break;
        }
        offset = next_off;
    }
}

/// Parse a raw `NtQuerySystemInformation(SystemProcessInformation)` byte buffer safely using
/// `ptr::read_unaligned`, `checked_add`, and strict buffer bounds checks.
#[cfg(test)]
pub(crate) fn parse_system_process_buffer(buf: &[u8]) -> Vec<ParsedSystemProcess> {
    let mut out = Vec::new();
    visit_system_process_buffer(buf, |proc_info| out.push(proc_info));
    out
}

#[derive(Clone, Debug)]
pub struct ProcessEntry {
    pub pid: u32,
    pub parent_pid: u32,
    pub name: String,
    /// Kernel `SYSTEM_PROCESS_INFORMATION::CreateTime` (100ns ticks since 1601-01-01 UTC).
    pub create_time: i64,
    pub cpu_pct: f32,
    pub working_set_bytes: u64,
    pub io_bytes_per_sec: u64,
    pub threads: u32,
    pub handles: u32,
    pub session_id: u32,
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
pub(crate) struct PrevSysTimes {
    pub(crate) idle: u64,
    pub(crate) kernel: u64,
    pub(crate) user: u64,
}

/// Overflow/underflow-safe system CPU utilization percentage from consecutive `GetSystemTimes` ticks.
pub(crate) fn compute_sys_cpu_pct(prev: PrevSysTimes, curr: PrevSysTimes) -> f32 {
    let d_idle = curr.idle.saturating_sub(prev.idle);
    let d_kernel = curr.kernel.saturating_sub(prev.kernel);
    let d_user = curr.user.saturating_sub(prev.user);
    let total = d_kernel.saturating_add(d_user);
    if total == 0 {
        return 0.0;
    }
    let busy = total.saturating_sub(d_idle);
    let pct = (busy as f64 / total as f64) * 100.0;
    if pct.is_finite() {
        pct.clamp(0.0, 100.0) as f32
    } else {
        0.0
    }
}

/// Overflow/underflow/NaN-safe per-process CPU percentage and disk I/O bytes/sec deltas.
pub(crate) fn compute_proc_deltas(
    prev_cpu_100ns: u64,
    curr_cpu_100ns: u64,
    prev_io_bytes: u64,
    curr_io_bytes: u64,
    dt_secs: f64,
    logical_cores: u32,
    is_idle_pid: bool,
) -> (f32, u64) {
    if !dt_secs.is_finite() || dt_secs <= 0.0 {
        return (0.0, 0);
    }
    let d_cpu = curr_cpu_100ns.saturating_sub(prev_cpu_100ns);
    let d_io = curr_io_bytes.saturating_sub(prev_io_bytes);
    let dt_100ns_total = dt_secs * 10_000_000.0 * logical_cores.max(1) as f64;
    let pct = if is_idle_pid || !dt_100ns_total.is_finite() || dt_100ns_total <= 0.0 {
        0.0
    } else {
        let raw = (d_cpu as f64 / dt_100ns_total) * 100.0;
        if raw.is_finite() {
            raw.clamp(0.0, 100.0) as f32
        } else {
            0.0
        }
    };
    let io_rate_f = (d_io as f64) / dt_secs;
    let io_bps = if !io_rate_f.is_finite() || io_rate_f <= 0.0 {
        0
    } else if io_rate_f >= u64::MAX as f64 {
        u64::MAX
    } else {
        io_rate_f as u64
    };
    (pct, io_bps)
}

fn ft_u64(ft: FILETIME) -> u64 {
    ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64)
}

pub struct SystemSampler {
    buf: Vec<u8>,
    logical_cores: u32,
    prev_procs: HashMap<u32, PrevProcSample>,
    next_prev_scratch: HashMap<u32, PrevProcSample>,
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
            buf: vec![0u8; INITIAL_SYS_PROC_BUF],
            logical_cores: cores,
            prev_procs: HashMap::with_capacity(512),
            next_prev_scratch: HashMap::with_capacity(512),
            prev_sys: None,
            prev_at: None,
        }
    }

    /// Release oversized buffer and previous-sample map capacity while parked in standby.
    pub fn shrink_for_standby(&mut self) {
        self.buf = Vec::new();
        self.prev_procs.clear();
        self.prev_procs.shrink_to_fit();
        self.next_prev_scratch.clear();
        self.next_prev_scratch.shrink_to_fit();
        self.prev_sys = None;
        self.prev_at = None;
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
        let pct = self.prev_sys.map_or(0.0, |prev| compute_sys_cpu_pct(prev, cur));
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
        self.next_prev_scratch.clear();
        let mut total_threads = 0u32;
        let mut total_handles = 0u32;
        let mut total_io_bps = 0u64;
        let mut query_succeeded = false;

        if let Some(nt_query) = *NT_QUERY_SYS_INFO {
            if self.buf.len() < INITIAL_SYS_PROC_BUF {
                self.buf.resize(INITIAL_SYS_PROC_BUF, 0);
            }
            let mut needed = 0u32;
            let mut status = -1i32;
            for _ in 0..8 {
                let buf_len_u32 = u32::try_from(self.buf.len()).unwrap_or(u32::MAX);
                status = unsafe {
                    nt_query(
                        SYSTEM_PROCESS_INFORMATION,
                        self.buf.as_mut_ptr().cast(),
                        buf_len_u32,
                        &mut needed,
                    )
                };
                if status == STATUS_INFO_LENGTH_MISMATCH {
                    let Some(target) = next_process_buffer_size(self.buf.len(), needed) else {
                        break;
                    };
                    self.buf.resize(target, 0);
                } else {
                    break;
                }
            }

            if status >= 0 && self.buf.len() >= std::mem::size_of::<SystemProcessInfo64>() {
                query_succeeded = true;
                let valid_len = if needed > 0 {
                    (needed as usize).min(self.buf.len())
                } else {
                    self.buf.len()
                };
                let prev_procs = &self.prev_procs;
                let next_prev = &mut self.next_prev_scratch;
                let logical_cores = self.logical_cores;
                visit_system_process_buffer(&self.buf[..valid_len], |info| {
                    let pid = info.pid;
                    let (p_cpu, p_io_bps) = if let Some(prev) = prev_procs.get(&pid) {
                        if prev.create_time == info.create_time {
                            compute_proc_deltas(
                                prev.cpu_100ns,
                                info.cpu_100ns,
                                prev.io_bytes,
                                info.io_bytes,
                                dt_secs,
                                logical_cores,
                                pid == 0,
                            )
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
                            cpu_100ns: info.cpu_100ns,
                            io_bytes: info.io_bytes,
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
                            parent_pid: info.parent_pid,
                            name: info.name,
                            create_time: info.create_time,
                            cpu_pct: p_cpu,
                            working_set_bytes: priv_ws,
                            io_bytes_per_sec: p_io_bps,
                            threads: info.number_of_threads,
                            handles: info.handle_count,
                            session_id: info.session_id,
                        });
                    }
                });
            }
        }

        // Preserve previous CPU/IO baselines if NtQuerySystemInformation failed transiently.
        if query_succeeded {
            std::mem::swap(&mut self.prev_procs, &mut self.next_prev_scratch);
            self.next_prev_scratch.clear();
            let shrink_threshold = self.prev_procs.len().saturating_mul(4).max(1024);
            if self.next_prev_scratch.capacity() > shrink_threshold {
                self.next_prev_scratch.shrink_to(self.prev_procs.len().max(256));
            }
            self.prev_at = Some(now);
        }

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
/// Never sends synchronous `WM_GETTEXTLENGTH` to our own process's windows or hung third-party
/// windows (`IsHungAppWindow` + `SendMessageTimeoutW` with `SMTO_ABORTIFHUNG`).
pub fn visible_window_pids() -> HashSet<u32> {
    struct Ctx {
        self_pid: u32,
        pids: HashSet<u32>,
    }
    unsafe extern "system" fn cb(hwnd: HWND, lp: LPARAM) -> BOOL {
        if !IsWindowVisible(hwnd).as_bool() {
            return BOOL(1);
        }
        let ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        if (ex & WS_EX_TOOLWINDOW.0) != 0 {
            return BOOL(1);
        }
        let owner = GetWindow(hwnd, GW_OWNER).unwrap_or_default();
        if !owner.0.is_null() {
            return BOOL(1);
        }
        let mut pid = 0u32;
        let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid <= 4 {
            return BOOL(1);
        }
        if lp.0 == 0 {
            return BOOL(0);
        }
        let ctx = &mut *(lp.0 as *mut Ctx);
        if ctx.pids.contains(&pid) {
            return BOOL(1);
        }
        if pid == ctx.self_pid || IsHungAppWindow(hwnd).as_bool() {
            // Keep own process and hung visible top-level apps in the Apps list without blocking.
            ctx.pids.insert(pid);
            return BOOL(1);
        }
        let mut text_len: usize = 0;
        let ok = SendMessageTimeoutW(
            hwnd,
            WM_GETTEXTLENGTH,
            WPARAM(0),
            LPARAM(0),
            SMTO_ABORTIFHUNG | SMTO_BLOCK,
            WINDOW_TEXT_TIMEOUT_MS,
            Some(&mut text_len),
        );
        if ok.0 != 0 && text_len > 0 {
            ctx.pids.insert(pid);
        }
        BOOL(1)
    }
    let mut ctx = Ctx {
        self_pid: std::process::id(),
        pids: HashSet::with_capacity(64),
    };
    unsafe {
        let _ = EnumWindows(Some(cb), LPARAM(&mut ctx as *mut _ as isize));
    }
    ctx.pids
}

pub fn is_windows_system_process(name: &str, pid: u32) -> bool {
    if pid <= 4 {
        return true;
    }
    // Zero-allocation ASCII lowercase on stack (longest entry below is 27 bytes).
    let bytes = name.as_bytes();
    if bytes.is_empty() || bytes.len() > 48 {
        return false;
    }
    let mut lower_buf = [0u8; 48];
    for (dst, &src) in lower_buf.iter_mut().zip(bytes.iter()) {
        *dst = src.to_ascii_lowercase();
    }
    let Ok(lower) = std::str::from_utf8(&lower_buf[..bytes.len()]) else {
        return false;
    };
    matches!(
        lower,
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
    if trimmed.eq_ignore_ascii_case("explorer") {
        "Windows 资源管理器".to_string()
    } else if trimmed.eq_ignore_ascii_case("dwm") {
        "桌面窗口管理器 (dwm)".to_string()
    } else if trimmed.eq_ignore_ascii_case("svchost") {
        "服务主机 (svchost)".to_string()
    } else if trimmed.eq_ignore_ascii_case("msmpeng") {
        "Windows Defender".to_string()
    } else if trimmed.eq_ignore_ascii_case("searchhost") {
        "Windows 搜索".to_string()
    } else if trimmed.eq_ignore_ascii_case("taskmgr") {
        "原生任务管理器".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Group processes into native Windows 11 Task Manager 3-tier hierarchy (Apps / Background / Windows).
pub fn group_processes(procs: &[ProcessEntry], visible_pids: &HashSet<u32>) -> Vec<ProcessGroup> {
    let mut map: HashMap<String, usize> = HashMap::with_capacity(procs.len() / 2 + 16);
    let mut groups: Vec<ProcessGroup> = Vec::with_capacity(procs.len() / 2 + 16);
    let mut lower_buf = [0u8; 64];

    for (idx, p) in procs.iter().enumerate() {
        let bytes = p.name.as_bytes();
        let owned_fallback;
        let key_str: &str = if bytes.len() <= lower_buf.len() {
            for (dst, &src) in lower_buf.iter_mut().zip(bytes.iter()) {
                *dst = src.to_ascii_lowercase();
            }
            if let Ok(s) = std::str::from_utf8(&lower_buf[..bytes.len()]) {
                s
            } else {
                owned_fallback = p.name.to_ascii_lowercase();
                &owned_fallback
            }
        } else {
            owned_fallback = p.name.to_ascii_lowercase();
            &owned_fallback
        };

        let has_win = visible_pids.contains(&p.pid);
        let is_win_os = is_windows_system_process(&p.name, p.pid);
        let cat = if has_win && key_str != "explorer.exe" && key_str != "applicationframehost.exe" {
            ProcessCategory::App
        } else if is_win_os {
            ProcessCategory::Windows
        } else {
            ProcessCategory::Background
        };

        let safe_cpu = if p.cpu_pct.is_finite() { p.cpu_pct.max(0.0) } else { 0.0 };
        if let Some(&gi) = map.get(key_str) {
            let g = &mut groups[gi];
            g.member_indices.push(idx);
            g.total_cpu_pct = (g.total_cpu_pct + safe_cpu).min(100.0);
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
            let key = key_str.to_owned();
            map.insert(key.clone(), gi);
            groups.push(ProcessGroup {
                key,
                display_name: friendly_group_name(&p.name),
                category: cat,
                primary_pid: p.pid,
                member_indices: vec![idx],
                total_cpu_pct: safe_cpu,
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

    #[test]
    fn parse_system_process_buffer_handles_unaligned_truncated_and_oob_strings() {
        let entry_size = std::mem::size_of::<SystemProcessInfo64>();
        // Truncated buffer returns empty safely.
        assert!(parse_system_process_buffer(&vec![0u8; entry_size - 1]).is_empty());

        // Construct an intentionally unaligned slice starting at +1 byte offset.
        let name_utf16: Vec<u16> = "demo.exe".encode_utf16().collect();
        let name_bytes_len = name_utf16.len() * 2;
        let mut backing = vec![0u8; 1 + entry_size + name_bytes_len + 16];
        let unaligned = &mut backing[1..];

        // Place UTF-16 name right after the struct inside the unaligned buffer.
        let str_offset = entry_size;
        for (i, &u) in name_utf16.iter().enumerate() {
            unaligned[str_offset + i * 2..str_offset + i * 2 + 2].copy_from_slice(&u.to_ne_bytes());
        }
        let str_ptr = unsafe { unaligned.as_ptr().add(str_offset).cast::<u16>() };

        let mut info: SystemProcessInfo64 = unsafe { std::mem::zeroed() };
        info.next_entry_offset = 0;
        info.unique_process_id = 4242;
        info.inherited_from_unique_process_id = 100;
        info.number_of_threads = 7;
        info.image_name = UnicodeString {
            length: name_bytes_len as u16,
            maximum_length: name_bytes_len as u16,
            buffer: str_ptr,
        };
        unsafe {
            std::ptr::write_unaligned(unaligned.as_mut_ptr().cast::<SystemProcessInfo64>(), info);
        }

        let parsed = parse_system_process_buffer(unaligned);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].pid, 4242);
        assert_eq!(parsed[0].parent_pid, 100);
        assert_eq!(parsed[0].number_of_threads, 7);
        assert_eq!(parsed[0].name, "demo.exe");

        // Out-of-bounds length falls back cleanly to "PID 4242" instead of reading past buffer.
        let mut bad_info: SystemProcessInfo64 = unsafe { std::mem::zeroed() };
        bad_info.unique_process_id = 4242;
        bad_info.image_name = UnicodeString {
            length: 4096,
            maximum_length: 4096,
            buffer: str_ptr,
        };
        unsafe {
            std::ptr::write_unaligned(unaligned.as_mut_ptr().cast::<SystemProcessInfo64>(), bad_info);
        }
        let parsed_bad = parse_system_process_buffer(unaligned);
        assert_eq!(parsed_bad.len(), 1);
        assert_eq!(parsed_bad[0].name, "PID 4242");
    }

    #[test]
    fn next_process_buffer_size_grows_safely_and_respects_cap() {
        assert_eq!(
            next_process_buffer_size(512 * 1024, 0),
            Some(1024 * 1024 + 64 * 1024)
        );
        assert_eq!(
            next_process_buffer_size(512 * 1024, 2 * 1024 * 1024),
            Some(2 * 1024 * 1024 + 64 * 1024)
        );
        assert_eq!(
            next_process_buffer_size(40 * 1024 * 1024, u32::MAX),
            Some(MAX_SYS_PROC_BUF)
        );
        assert_eq!(next_process_buffer_size(MAX_SYS_PROC_BUF, u32::MAX), None);
    }

    #[test]
    fn is_windows_system_process_handles_case_long_names_and_kernel_pids() {
        assert!(is_windows_system_process("anything.exe", 0));
        assert!(is_windows_system_process("anything.exe", 4));
        assert!(is_windows_system_process("SVCHOST.EXE", 1000));
        assert!(is_windows_system_process("StartMenuExperienceHost.exe", 1000));
        assert!(!is_windows_system_process("chrome.exe", 1000));
        assert!(!is_windows_system_process("", 1000));
        let long_name = format!("{}.exe", "a".repeat(80));
        assert!(!is_windows_system_process(&long_name, 1000));
    }

    #[test]
    fn parse_system_process_buffer_rejects_overlapping_cyclic_and_overflow_offsets() {
        let entry_size = std::mem::size_of::<SystemProcessInfo64>();

        // 1. Overlapping offset (< entry_size) must terminate after first entry instead of looping.
        let mut buf = vec![0u8; entry_size * 4];
        let mut e0: SystemProcessInfo64 = unsafe { std::mem::zeroed() };
        e0.unique_process_id = 100;
        e0.next_entry_offset = 8; // smaller than entry_size!
        unsafe {
            std::ptr::write_unaligned(buf.as_mut_ptr().cast::<SystemProcessInfo64>(), e0);
        }
        let parsed = parse_system_process_buffer(&buf);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].pid, 100);

        // 2. Overflow / out-of-bounds offset (u32::MAX) must terminate cleanly after entry 0.
        let mut e1: SystemProcessInfo64 = unsafe { std::mem::zeroed() };
        e1.unique_process_id = 100;
        e1.next_entry_offset = u32::MAX;
        unsafe {
            std::ptr::write_unaligned(buf.as_mut_ptr().cast::<SystemProcessInfo64>(), e1);
        }
        let parsed_oob = parse_system_process_buffer(&buf);
        assert_eq!(parsed_oob.len(), 1);
        assert_eq!(parsed_oob[0].pid, 100);

        // 3. Valid 2-entry chain followed by truncated third entry stops cleanly at 2 entries.
        let mut buf2 = vec![0u8; entry_size * 2 + entry_size / 2];
        let mut first: SystemProcessInfo64 = unsafe { std::mem::zeroed() };
        first.unique_process_id = 200;
        first.next_entry_offset = entry_size as u32;
        let mut second: SystemProcessInfo64 = unsafe { std::mem::zeroed() };
        second.unique_process_id = 300;
        second.next_entry_offset = entry_size as u32; // points into truncated tail
        unsafe {
            std::ptr::write_unaligned(buf2.as_mut_ptr().cast::<SystemProcessInfo64>(), first);
            std::ptr::write_unaligned(buf2.as_mut_ptr().add(entry_size).cast::<SystemProcessInfo64>(), second);
        }
        let parsed2 = parse_system_process_buffer(&buf2);
        assert_eq!(parsed2.len(), 2);
        assert_eq!(parsed2[0].pid, 200);
        assert_eq!(parsed2[1].pid, 300);
    }

    #[test]
    fn cpu_and_io_delta_math_is_saturating_and_nan_safe() {
        // Underflow (decreasing kernel/user ticks) produces 0.0 without panic.
        let prev = PrevSysTimes { idle: 500, kernel: 1000, user: 500 };
        let curr = PrevSysTimes { idle: 100, kernel: 800, user: 200 };
        assert_eq!(compute_sys_cpu_pct(prev, curr), 0.0);

        // Normal 50% busy: d_kernel=1000 (includes d_idle=500), d_user=0 -> busy=500 / total=1000 = 50%
        let p0 = PrevSysTimes { idle: 1000, kernel: 2000, user: 500 };
        let p1 = PrevSysTimes { idle: 1500, kernel: 3000, user: 500 };
        assert!((compute_sys_cpu_pct(p0, p1) - 50.0).abs() < 0.01);

        // Extreme u64::MAX ticks do not overflow or produce NaN.
        let p_max = PrevSysTimes { idle: 0, kernel: u64::MAX, user: u64::MAX };
        let pct_max = compute_sys_cpu_pct(PrevSysTimes { idle: 0, kernel: 0, user: 0 }, p_max);
        assert!(pct_max.is_finite() && (0.0..=100.0).contains(&pct_max));

        // Process deltas: non-finite / zero dt returns (0.0, 0).
        assert_eq!(compute_proc_deltas(0, 10_000_000, 0, 1024, 0.0, 4, false), (0.0, 0));
        assert_eq!(compute_proc_deltas(0, 10_000_000, 0, 1024, f64::NAN, 4, false), (0.0, 0));
        assert_eq!(compute_proc_deltas(0, 10_000_000, 0, 1024, -1.0, 4, false), (0.0, 0));

        // Idle PID always reports 0% CPU even with positive ticks.
        let (idle_cpu, idle_io) = compute_proc_deltas(0, 10_000_000, 0, 2048, 1.0, 4, true);
        assert_eq!(idle_cpu, 0.0);
        assert_eq!(idle_io, 2048);

        // Extreme IO delta saturates cleanly at u64::MAX.
        let (cpu_sat, io_sat) = compute_proc_deltas(0, u64::MAX, 0, u64::MAX, 0.05, 1, false);
        assert_eq!(cpu_sat, 100.0);
        assert_eq!(io_sat, u64::MAX);
    }

    #[test]
    fn system_sampler_standby_shrink_clears_buffers_and_baselines() {
        let mut s = SystemSampler::new();
        let _ = s.sample();
        let cap_after_first = s.buf.capacity();
        let ptr_after_first = s.buf.as_ptr();
        let _ = s.sample();
        // Scratch buffer is reused across 1 Hz ticks without reallocating when already sized.
        assert!(s.buf.capacity() >= cap_after_first);
        if s.buf.capacity() == cap_after_first {
            assert_eq!(s.buf.as_ptr(), ptr_after_first);
        }

        s.shrink_for_standby();
        assert!(s.buf.is_empty());
        assert_eq!(s.buf.capacity(), 0);
        assert!(s.prev_procs.is_empty());
        assert!(s.next_prev_scratch.is_empty());
        assert!(s.prev_sys.is_none());
        assert!(s.prev_at.is_none());
    }

    #[test]
    fn group_processes_merges_case_insensitively_across_short_utf8_and_long_names() {
        let long_name_upper = format!("{}.EXE", "VeryLongProcessName".repeat(5));
        let long_name_lower = long_name_upper.to_ascii_lowercase();
        let make_proc = |pid: u32, name: &str| ProcessEntry {
            pid,
            parent_pid: 1,
            name: name.to_string(),
            create_time: 100,
            cpu_pct: 5.0,
            working_set_bytes: 1024,
            io_bytes_per_sec: 512,
            threads: 2,
            handles: 10,
            session_id: 1,
        };
        let procs = vec![
            make_proc(100, "SVCHOST.EXE"),
            make_proc(101, "svchost.exe"),
            make_proc(200, "微信App.exe"),
            make_proc(201, "微信app.EXE"),
            make_proc(300, &long_name_upper),
            make_proc(301, &long_name_lower),
        ];
        let vis = HashSet::from([201]);
        let groups = group_processes(&procs, &vis);
        assert_eq!(groups.len(), 3);

        let svchost = groups.iter().find(|g| g.key == "svchost.exe").unwrap();
        assert_eq!(svchost.display_name, "服务主机 (svchost)");
        assert_eq!(svchost.category, ProcessCategory::Windows);
        assert_eq!(svchost.member_indices, vec![0, 1]);

        let wechat = groups.iter().find(|g| g.key == "微信app.exe").unwrap();
        assert_eq!(wechat.category, ProcessCategory::App);
        assert_eq!(wechat.primary_pid, 201);
        assert_eq!(wechat.member_indices, vec![2, 3]);

        let long_grp = groups.iter().find(|g| g.key == long_name_lower).unwrap();
        assert_eq!(long_grp.member_indices, vec![4, 5]);
    }
}
