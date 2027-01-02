//! Native Windows kernel memory list purging & page combining engine (Sysinternals RAMMap parity).
//!
//! Directly invokes the same `ntdll.dll!NtSetSystemInformation` and `kernel32.dll!SetSystemFileCacheSize`
//! kernel interfaces used by Sysinternals RAMMap with zero external executable dependency:
//! - Empty Working Sets (`SystemMemoryListInformation = 80`, command `2`)
//! - Empty Modified Page List (`SystemMemoryListInformation = 80`, command `3`)
//! - Empty Standby List (`SystemMemoryListInformation = 80`, command `4`)
//! - Empty Priority 0 Standby List (`SystemMemoryListInformation = 80`, command `5`)
//! - Empty System Working Set (`SetSystemFileCacheSize(usize::MAX, usize::MAX, 0)`)
//! - Combine Memory Pages (`SystemCombinePhysicalMemoryInformation = 130`)

use std::ffi::c_void;
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::os::windows::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{LazyLock, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use windows::core::{w, PCSTR, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_SUCCESS, HANDLE, LUID, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows::Win32::Security::{
    AdjustTokenPrivileges, LookupPrivilegeValueW, LUID_AND_ATTRIBUTES, SE_PRIVILEGE_ENABLED, TOKEN_ADJUST_PRIVILEGES,
    TOKEN_PRIVILEGES, TOKEN_QUERY,
};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetExitCodeProcess, OpenProcessToken, WaitForSingleObject,
};
use windows::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW};
use windows::Win32::UI::WindowsAndMessaging::SW_HIDE;

use crate::control::{is_elevated, is_valid_win32_handle, safe_working_dir, trim_system_memory};
use crate::process::ProcessEntry;

const SYSTEM_MEMORY_LIST_INFORMATION: u32 = 80;
const SYSTEM_COMBINE_PHYSICAL_MEMORY_INFORMATION: u32 = 130;

const MEMORY_EMPTY_WORKING_SETS: u32 = 2;
const MEMORY_FLUSH_MODIFIED_LIST: u32 = 3;
const MEMORY_PURGE_STANDBY_LIST: u32 = 4;
const MEMORY_PURGE_LOW_PRIORITY_STANDBY_LIST: u32 = 5;

const PAGE_SIZE_BYTES: u64 = 4096;
const STATUS_PRIVILEGE_NOT_HELD: i32 = 0xC000_0061_u32 as i32;
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
const REPORT_FILE_PREFIX: &str = "mactaskmgr-rammap-";
const REPORT_FILE_SUFFIX: &str = ".txt";
const MAX_REPORT_READ_BYTES: u64 = 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RamMapAction {
    /// Full RAMMap sweep: Working Sets -> System Working Set -> Modified List -> Standby List -> Combine Pages.
    DeepCleanAll,
    /// RAMMap "Empty Standby List" (reclaims standby file/page caches back to Free).
    EmptyStandbyList,
    /// RAMMap "Empty Priority 0 Standby List" (gentle purge of lowest-priority standby pages).
    EmptyPriority0StandbyList,
    /// RAMMap "Empty Working Sets" (kernel global working-set trim + user-mode fallback).
    EmptyWorkingSets,
    /// RAMMap "Empty System Working Set" (flushes OS file-cache working set).
    EmptySystemWorkingSet,
    /// RAMMap "Empty Modified Page List" (flushes dirty modified pages to disk/pagefile).
    EmptyModifiedPageList,
    /// Windows 8/10/11 kernel memory page combining (deduplicates identical private physical pages).
    CombineMemoryPages,
}

impl RamMapAction {
    pub fn cli_arg(self) -> &'static str {
        match self {
            Self::DeepCleanAll => "deep",
            Self::EmptyStandbyList => "standby",
            Self::EmptyPriority0StandbyList => "standby0",
            Self::EmptyWorkingSets => "workingsets",
            Self::EmptySystemWorkingSet => "systemws",
            Self::EmptyModifiedPageList => "modified",
            Self::CombineMemoryPages => "combine",
        }
    }

    pub fn from_cli_arg(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "deep" => Some(Self::DeepCleanAll),
            "standby" => Some(Self::EmptyStandbyList),
            "standby0" => Some(Self::EmptyPriority0StandbyList),
            "workingsets" => Some(Self::EmptyWorkingSets),
            "systemws" => Some(Self::EmptySystemWorkingSet),
            "modified" => Some(Self::EmptyModifiedPageList),
            "combine" => Some(Self::CombineMemoryPages),
            _ => None,
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::DeepCleanAll => "RAMMap 深度清理",
            Self::EmptyStandbyList => "清空备用列表 (Standby)",
            Self::EmptyPriority0StandbyList => "清空低优先级备用列表 (P0)",
            Self::EmptyWorkingSets => "清空全局工作集",
            Self::EmptySystemWorkingSet => "清空系统文件缓存",
            Self::EmptyModifiedPageList => "刷盘修改页列表",
            Self::CombineMemoryPages => "合并重复内存页",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MemoryListSnapshot {
    pub standby_bytes: u64,
    pub modified_bytes: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RamMapOutcome {
    Success,
    PartialSuccess,
    NeedsElevation,
    KernelFailed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RamMapReport {
    pub action: RamMapAction,
    pub kernel_steps_ok: usize,
    pub kernel_steps_denied: usize,
    pub user_procs_trimmed: usize,
    pub avail_delta_bytes: u64,
    pub standby_reclaimed_bytes: u64,
    pub modified_flushed_bytes: u64,
    pub combined_pages: u64,
    pub combined_bytes: u64,
    pub needs_elevation: bool,
}

impl RamMapReport {
    pub fn outcome(&self) -> RamMapOutcome {
        if self.kernel_steps_ok > 0 {
            if self.kernel_steps_denied > 0 {
                RamMapOutcome::PartialSuccess
            } else {
                RamMapOutcome::Success
            }
        } else if self.needs_elevation {
            RamMapOutcome::NeedsElevation
        } else {
            RamMapOutcome::KernelFailed
        }
    }

    /// Encode report fields as deterministic `key=value` lines for one-shot elevated helper handoff.
    pub fn encode_kv(&self) -> String {
        format!(
            "kernel_steps_ok={}\nkernel_steps_denied={}\nuser_procs_trimmed={}\navail_delta_bytes={}\nstandby_reclaimed_bytes={}\nmodified_flushed_bytes={}\ncombined_pages={}\ncombined_bytes={}\nneeds_elevation={}\n",
            self.kernel_steps_ok,
            self.kernel_steps_denied,
            self.user_procs_trimmed,
            self.avail_delta_bytes,
            self.standby_reclaimed_bytes,
            self.modified_flushed_bytes,
            self.combined_pages,
            self.combined_bytes,
            u8::from(self.needs_elevation),
        )
    }

    /// Decode report fields written by the elevated one-shot helper.
    pub fn decode_kv(raw: &str, action: RamMapAction) -> Option<Self> {
        let mut kernel_steps_ok = None;
        let mut kernel_steps_denied = None;
        let mut user_procs_trimmed = None;
        let mut avail_delta_bytes = None;
        let mut standby_reclaimed_bytes = None;
        let mut modified_flushed_bytes = None;
        let mut combined_pages = None;
        let mut combined_bytes = None;
        let mut needs_elevation = None;

        for line in raw.lines() {
            let Some((k, v)) = line.split_once('=') else { continue };
            let v = v.trim();
            match k.trim() {
                "kernel_steps_ok" => kernel_steps_ok = v.parse().ok(),
                "kernel_steps_denied" => kernel_steps_denied = v.parse().ok(),
                "user_procs_trimmed" => user_procs_trimmed = v.parse().ok(),
                "avail_delta_bytes" => avail_delta_bytes = v.parse().ok(),
                "standby_reclaimed_bytes" => standby_reclaimed_bytes = v.parse().ok(),
                "modified_flushed_bytes" => modified_flushed_bytes = v.parse().ok(),
                "combined_pages" => combined_pages = v.parse().ok(),
                "combined_bytes" => combined_bytes = v.parse().ok(),
                "needs_elevation" => needs_elevation = v.parse::<u8>().ok().map(|b| b != 0),
                _ => {}
            }
        }

        Some(Self {
            action,
            kernel_steps_ok: kernel_steps_ok?,
            kernel_steps_denied: kernel_steps_denied?,
            user_procs_trimmed: user_procs_trimmed?,
            avail_delta_bytes: avail_delta_bytes?,
            standby_reclaimed_bytes: standby_reclaimed_bytes?,
            modified_flushed_bytes: modified_flushed_bytes?,
            combined_pages: combined_pages?,
            combined_bytes: combined_bytes?,
            needs_elevation: needs_elevation?,
        })
    }
}

/// Process exit code for `--rammap-oneshot`: succeeds (`0`) ONLY when at least one kernel purge
/// step succeeded, so kernel purge failures are never masked by user-mode working-set trims.
pub fn oneshot_exit_code(rep: &RamMapReport) -> i32 {
    if rep.kernel_steps_ok > 0 { 0 } else { 1 }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct SystemMemoryListInformation {
    zero_page_count: usize,
    free_page_count: usize,
    modified_page_count: usize,
    modified_no_write_page_count: usize,
    bad_page_count: usize,
    page_count_by_priority: [usize; 8],
    repurposed_pages_by_priority: [usize; 8],
    modified_page_count_page_file: usize,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct MemoryCombineInformationEx {
    handle: usize,
    pages_combined: usize,
    flags: u32,
    _pad: u32,
}

type NtSetSystemInfoFn = unsafe extern "system" fn(u32, *const c_void, u32) -> i32;
type NtQuerySystemInfoFn = unsafe extern "system" fn(u32, *mut c_void, u32, *mut u32) -> i32;
type SetSystemFileCacheSizeFn = unsafe extern "system" fn(usize, usize, u32) -> i32;

fn wide_z(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn read_avail_phys() -> u64 {
    let mut m = MEMORYSTATUSEX {
        dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    if unsafe { GlobalMemoryStatusEx(&mut m) }.is_ok() {
        m.ullAvailPhys
    } else {
        0
    }
}

/// Enable a Windows token privilege (e.g. `SeProfileSingleProcessPrivilege` or `SeIncreaseQuotaPrivilege`).
fn enable_privilege(priv_name: PCWSTR) -> bool {
    unsafe {
        let mut tok = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY, &mut tok).is_err() {
            return false;
        }
        let mut luid = LUID::default();
        let ok_lookup = LookupPrivilegeValueW(PCWSTR::null(), priv_name, &mut luid).is_ok();
        let mut granted = false;
        if ok_lookup {
            let tp = TOKEN_PRIVILEGES {
                PrivilegeCount: 1,
                Privileges: [LUID_AND_ATTRIBUTES {
                    Luid: luid,
                    Attributes: SE_PRIVILEGE_ENABLED,
                }],
            };
            if AdjustTokenPrivileges(tok, false, Some(&tp), 0, None, None).is_ok() {
                granted = GetLastError() == ERROR_SUCCESS;
            }
        }
        let _ = CloseHandle(tok);
        granted
    }
}

static NT_SET_SYS_INFO: LazyLock<Option<NtSetSystemInfoFn>> = LazyLock::new(|| unsafe {
    let ntdll = GetModuleHandleW(w!("ntdll.dll")).ok()?;
    let fp = GetProcAddress(ntdll, PCSTR(c"NtSetSystemInformation".as_ptr().cast::<u8>()))?;
    Some(std::mem::transmute::<unsafe extern "system" fn() -> isize, NtSetSystemInfoFn>(fp))
});

static NT_QUERY_SYS_INFO: LazyLock<Option<NtQuerySystemInfoFn>> = LazyLock::new(|| unsafe {
    let ntdll = GetModuleHandleW(w!("ntdll.dll")).ok()?;
    let fp = GetProcAddress(ntdll, PCSTR(c"NtQuerySystemInformation".as_ptr().cast::<u8>()))?;
    Some(std::mem::transmute::<unsafe extern "system" fn() -> isize, NtQuerySystemInfoFn>(fp))
});

static SET_SYSTEM_FILE_CACHE_SIZE: LazyLock<Option<SetSystemFileCacheSizeFn>> = LazyLock::new(|| unsafe {
    let k32 = GetModuleHandleW(w!("kernel32.dll")).ok()?;
    let fp = GetProcAddress(k32, PCSTR(c"SetSystemFileCacheSize".as_ptr().cast::<u8>()))?;
    Some(std::mem::transmute::<unsafe extern "system" fn() -> isize, SetSystemFileCacheSizeFn>(fp))
});

static PROFILE_PRIV_INIT: OnceLock<bool> = OnceLock::new();
static MEMORY_LISTS_PRIV_DENIED: AtomicBool = AtomicBool::new(false);

pub(crate) fn is_privilege_not_held_status(status: i32) -> bool {
    status == STATUS_PRIVILEGE_NOT_HELD
}

/// Query physical memory list breakdown (Zeroed / Free / Standby / Priority-0 Standby / Modified).
/// Requires `SeProfileSingleProcessPrivilege` (succeeds when elevated; returns `None` otherwise).
pub fn query_memory_lists() -> Option<MemoryListSnapshot> {
    if MEMORY_LISTS_PRIV_DENIED.load(Ordering::Relaxed) {
        return None;
    }
    let _ = *PROFILE_PRIV_INIT.get_or_init(|| enable_privilege(w!("SeProfileSingleProcessPrivilege")));
    let query_fn = (*NT_QUERY_SYS_INFO)?;
    let mut info = SystemMemoryListInformation::default();
    let mut ret_len = 0u32;
    let status = unsafe {
        query_fn(
            SYSTEM_MEMORY_LIST_INFORMATION,
            &mut info as *mut _ as *mut c_void,
            std::mem::size_of::<SystemMemoryListInformation>() as u32,
            &mut ret_len,
        )
    };
    if status < 0 {
        if is_privilege_not_held_status(status) {
            MEMORY_LISTS_PRIV_DENIED.store(true, Ordering::Relaxed);
        }
        return None;
    }
    let standby_pages: u64 = info
        .page_count_by_priority
        .iter()
        .fold(0u64, |acc, &p| acc.saturating_add(p as u64));
    let modified_pages = (info.modified_page_count as u64).saturating_add(info.modified_no_write_page_count as u64);
    Some(MemoryListSnapshot {
        standby_bytes: standby_pages.saturating_mul(PAGE_SIZE_BYTES),
        modified_bytes: modified_pages.saturating_mul(PAGE_SIZE_BYTES),
    })
}

fn nt_memory_list_command(cmd: u32) -> Result<(), i32> {
    let Some(set_fn) = *NT_SET_SYS_INFO else {
        return Err(-1);
    };
    let status = unsafe {
        set_fn(
            SYSTEM_MEMORY_LIST_INFORMATION,
            &cmd as *const u32 as *const c_void,
            std::mem::size_of::<u32>() as u32,
        )
    };
    if status >= 0 {
        Ok(())
    } else {
        Err(status)
    }
}

fn empty_system_working_set_kernel() -> Result<(), i32> {
    let Some(set_cache) = *SET_SYSTEM_FILE_CACHE_SIZE else {
        return Err(-1);
    };
    let ok = unsafe { set_cache(usize::MAX, usize::MAX, 0) } != 0;
    if ok {
        Ok(())
    } else {
        Err(-1)
    }
}

fn combine_memory_pages_kernel() -> Result<u64, i32> {
    let Some(set_fn) = *NT_SET_SYS_INFO else {
        return Err(-1);
    };
    let mut info = MemoryCombineInformationEx::default();
    let status = unsafe {
        set_fn(
            SYSTEM_COMBINE_PHYSICAL_MEMORY_INFORMATION,
            &mut info as *mut _ as *const c_void,
            std::mem::size_of::<MemoryCombineInformationEx>() as u32,
        )
    };
    if status >= 0 {
        Ok(info.pages_combined as u64)
    } else {
        Err(status)
    }
}

/// Execute a Sysinternals RAMMap-equivalent memory purge/combine action directly in-process.
/// Kernel operations require Administrator privileges (`SeProfileSingleProcessPrivilege` /
/// `SeIncreaseQuotaPrivilege`); user-mode working-set trimming runs as fallback where applicable.
pub fn run_rammap_action(action: RamMapAction, procs: &[ProcessEntry]) -> RamMapReport {
    let _ = enable_privilege(w!("SeProfileSingleProcessPrivilege"));
    let _ = enable_privilege(w!("SeIncreaseQuotaPrivilege"));

    let avail_before = read_avail_phys();
    let lists_before = query_memory_lists();

    let mut kernel_steps_ok = 0usize;
    let mut kernel_steps_denied = 0usize;
    let mut user_procs_trimmed = 0usize;
    let mut user_reclaimed = 0u64;
    let mut combined_pages = 0u64;

    let mut record = |res: Result<(), i32>| {
        if res.is_ok() {
            kernel_steps_ok += 1;
        } else {
            kernel_steps_denied += 1;
        }
    };

    match action {
        RamMapAction::DeepCleanAll => {
            if !procs.is_empty() {
                let (cnt, bytes) = trim_system_memory(procs);
                user_procs_trimmed = cnt;
                user_reclaimed = bytes;
            }
            record(nt_memory_list_command(MEMORY_EMPTY_WORKING_SETS));
            record(empty_system_working_set_kernel());
            record(nt_memory_list_command(MEMORY_FLUSH_MODIFIED_LIST));
            record(nt_memory_list_command(MEMORY_PURGE_STANDBY_LIST));
            match combine_memory_pages_kernel() {
                Ok(pages) => {
                    kernel_steps_ok += 1;
                    combined_pages = pages;
                }
                Err(_) => {
                    kernel_steps_denied += 1;
                }
            }
        }
        RamMapAction::EmptyStandbyList => {
            record(nt_memory_list_command(MEMORY_PURGE_STANDBY_LIST));
        }
        RamMapAction::EmptyPriority0StandbyList => {
            record(nt_memory_list_command(MEMORY_PURGE_LOW_PRIORITY_STANDBY_LIST));
        }
        RamMapAction::EmptyWorkingSets => {
            if !procs.is_empty() {
                let (cnt, bytes) = trim_system_memory(procs);
                user_procs_trimmed = cnt;
                user_reclaimed = bytes;
            }
            record(nt_memory_list_command(MEMORY_EMPTY_WORKING_SETS));
        }
        RamMapAction::EmptySystemWorkingSet => {
            record(empty_system_working_set_kernel());
        }
        RamMapAction::EmptyModifiedPageList => {
            record(nt_memory_list_command(MEMORY_FLUSH_MODIFIED_LIST));
        }
        RamMapAction::CombineMemoryPages => match combine_memory_pages_kernel() {
            Ok(pages) => {
                kernel_steps_ok += 1;
                combined_pages = pages;
            }
            Err(_) => {
                kernel_steps_denied += 1;
            }
        },
    }

    let avail_after = read_avail_phys();
    let lists_after = query_memory_lists();
    let avail_delta_bytes = avail_after.saturating_sub(avail_before).max(user_reclaimed);
    let standby_reclaimed_bytes = match (lists_before, lists_after) {
        (Some(b), Some(a)) => b.standby_bytes.saturating_sub(a.standby_bytes),
        _ => 0,
    };
    let modified_flushed_bytes = match (lists_before, lists_after) {
        (Some(b), Some(a)) => b.modified_bytes.saturating_sub(a.modified_bytes),
        _ => 0,
    };
    let combined_bytes = combined_pages.saturating_mul(PAGE_SIZE_BYTES);
    let needs_elevation = kernel_steps_ok == 0 && kernel_steps_denied > 0 && !is_elevated();

    RamMapReport {
        action,
        kernel_steps_ok,
        kernel_steps_denied,
        user_procs_trimmed,
        avail_delta_bytes,
        standby_reclaimed_bytes,
        modified_flushed_bytes,
        combined_pages,
        combined_bytes,
        needs_elevation,
    }
}

struct TempReportGuard(PathBuf);

impl Drop for TempReportGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn is_local_drive_abs_path(s: &str) -> bool {
    let bytes = s.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
}

fn normalize_windows_path_lower(path: &Path) -> String {
    let raw = path.to_string_lossy().replace('/', "\\");
    let stripped = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
    stripped.trim_end_matches('\\').to_ascii_lowercase()
}

fn is_reparse_point(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|m| (m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0)
        .unwrap_or(true)
}

/// Validate a `--rammap-report` path: must be a local drive-letter absolute path directly inside
/// `allowed_temp_dir` with filename `mactaskmgr-rammap-*.txt`, rejecting UNC paths, traversal
/// (`.` / `..`), quotes, `%`, and control characters.
pub fn validate_oneshot_report_path(path: &Path, allowed_temp_dir: &Path) -> Option<PathBuf> {
    let raw = path.to_str()?;
    if raw.is_empty()
        || raw.len() > 1024
        || raw.chars().any(|c| c.is_control() || c == '"' || c == '%')
        || raw.starts_with(r"\\")
        || raw.starts_with("//")
        || !is_local_drive_abs_path(raw)
    {
        return None;
    }
    if raw.split(['\\', '/']).any(|seg| seg == "." || seg == "..") {
        return None;
    }
    for comp in path.components() {
        if matches!(comp, Component::ParentDir | Component::CurDir) {
            return None;
        }
    }
    let file_name = path.file_name()?.to_str()?;
    if !file_name.starts_with(REPORT_FILE_PREFIX)
        || !file_name.ends_with(REPORT_FILE_SUFFIX)
        || file_name.len() <= REPORT_FILE_PREFIX.len() + REPORT_FILE_SUFFIX.len()
        || file_name.contains(['\\', '/', ':'])
    {
        return None;
    }
    let parent = path.parent()?;
    let parent_norm = normalize_windows_path_lower(parent);
    let temp_raw = allowed_temp_dir.to_str()?;
    if !is_local_drive_abs_path(temp_raw) || temp_raw.starts_with(r"\\") || temp_raw.starts_with("//") {
        return None;
    }
    let temp_norm = normalize_windows_path_lower(allowed_temp_dir);
    if parent_norm != temp_norm {
        let canon_parent = fs::canonicalize(parent).ok()?;
        let canon_temp = fs::canonicalize(allowed_temp_dir).ok()?;
        if normalize_windows_path_lower(&canon_parent) != normalize_windows_path_lower(&canon_temp) {
            return None;
        }
    }
    Some(path.to_path_buf())
}

/// Safely write a serialized `RamMapReport` from the elevated `--rammap-oneshot` child process,
/// rejecting UNC paths, traversal, paths outside `%TEMP%`, and symlink/reparse points.
pub fn write_oneshot_report_safe(path: &Path, rep: &RamMapReport) -> bool {
    let temp_dir = std::env::temp_dir();
    let Some(valid) = validate_oneshot_report_path(path, &temp_dir) else {
        return false;
    };
    let Some(parent) = valid.parent() else {
        return false;
    };
    if is_reparse_point(parent) {
        return false;
    }
    if let Ok(meta) = fs::symlink_metadata(&valid) {
        if !meta.is_file() || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            return false;
        }
    } else {
        // Parent process pre-creates the temp file with `create_new(true)`.
        return false;
    }
    fs::write(&valid, rep.encode_kv()).is_ok()
}

fn read_oneshot_report_bounded(path: &Path) -> Option<String> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
        return None;
    }
    let file = OpenOptions::new().read(true).open(path).ok()?;
    let mut raw = String::new();
    file.take(MAX_REPORT_READ_BYTES).read_to_string(&mut raw).ok()?;
    Some(raw)
}

fn create_oneshot_report_file() -> Option<TempReportGuard> {
    static NEXT_SEQ: AtomicU64 = AtomicU64::new(1);
    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let dir = std::env::temp_dir();
    if is_reparse_point(&dir) {
        return None;
    }
    for _ in 0..8 {
        let seq = NEXT_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!("{REPORT_FILE_PREFIX}{pid}-{nanos}-{seq}{REPORT_FILE_SUFFIX}"));
        let valid = validate_oneshot_report_path(&path, &dir)?;
        if OpenOptions::new().write(true).create_new(true).open(&valid).is_ok() {
            return Some(TempReportGuard(valid));
        }
    }
    None
}

/// Evaluate the completed elevated one-shot child result from exit code, optional serialized report,
/// and parent-observed available RAM delta. Never masks `kernel_steps_ok == 0` as success.
pub(crate) fn finalize_oneshot_result(
    action: RamMapAction,
    exit_code: u32,
    parsed_report: Option<RamMapReport>,
    avail_delta_fallback: u64,
) -> Result<RamMapReport, String> {
    if exit_code != 0 {
        if let Some(rep) = parsed_report {
            if rep.needs_elevation {
                return Err("内核清理权限不足，请以管理员身份运行".into());
            }
        }
        return Err("内核级内存清理执行失败".into());
    }
    if let Some(mut rep) = parsed_report {
        if rep.kernel_steps_ok == 0 {
            return Err("内核级内存清理执行失败（未完成任何内核清理步骤）".into());
        }
        rep.avail_delta_bytes = rep.avail_delta_bytes.max(avail_delta_fallback);
        return Ok(rep);
    }
    Ok(RamMapReport {
        action,
        kernel_steps_ok: 1,
        kernel_steps_denied: 0,
        user_procs_trimmed: 0,
        avail_delta_bytes: avail_delta_fallback,
        standby_reclaimed_bytes: 0,
        modified_flushed_bytes: 0,
        combined_pages: 0,
        combined_bytes: 0,
        needs_elevation: false,
    })
}

/// Spawn a silent elevated one-shot instance of the current executable (`--rammap-oneshot=<mode>`)
/// so a non-elevated `MacTaskMgr` window can invoke RAMMap kernel purges without closing itself.
pub fn run_rammap_elevated_oneshot(action: RamMapAction) -> Result<RamMapReport, String> {
    let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
    let wexe = wide_z(&exe.to_string_lossy());
    let report_guard = create_oneshot_report_file();
    let arg_str = match &report_guard {
        Some(g) => format!(
            "--rammap-oneshot={} --rammap-report=\"{}\"",
            action.cli_arg(),
            g.0.to_string_lossy()
        ),
        None => format!("--rammap-oneshot={}", action.cli_arg()),
    };
    let wargs = wide_z(&arg_str);
    let wdir = wide_z(&safe_working_dir().to_string_lossy());

    let avail_before = read_avail_phys();
    let mut sei = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: w!("runas"),
        lpFile: PCWSTR(wexe.as_ptr()),
        lpParameters: PCWSTR(wargs.as_ptr()),
        lpDirectory: PCWSTR(wdir.as_ptr()),
        nShow: SW_HIDE.0,
        ..Default::default()
    };

    struct ProcessHandleGuard(HANDLE);
    impl Drop for ProcessHandleGuard {
        fn drop(&mut self) {
            if is_valid_win32_handle(self.0) {
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    let mut exit_code = 1u32;
    let mut timed_out = false;
    unsafe {
        if ShellExecuteExW(&mut sei).is_err() {
            return Err("已取消 UAC 提权授权".into());
        }
        let _proc_guard = ProcessHandleGuard(sei.hProcess);
        if is_valid_win32_handle(sei.hProcess) {
            let wait = WaitForSingleObject(sei.hProcess, 15_000);
            if wait == WAIT_OBJECT_0 {
                let _ = GetExitCodeProcess(sei.hProcess, &mut exit_code);
            } else if wait == WAIT_TIMEOUT {
                timed_out = true;
            }
        }
    }
    if timed_out {
        return Err("内核级内存清理执行超时".into());
    }

    let parsed_report = report_guard
        .as_ref()
        .and_then(|g| read_oneshot_report_bounded(&g.0))
        .and_then(|raw| RamMapReport::decode_kv(&raw, action));
    let avail_after = read_avail_phys();
    finalize_oneshot_result(
        action,
        exit_code,
        parsed_report,
        avail_after.saturating_sub(avail_before),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rammap_action_cli_arg_roundtrips_all_variants() {
        let all = [
            RamMapAction::DeepCleanAll,
            RamMapAction::EmptyStandbyList,
            RamMapAction::EmptyPriority0StandbyList,
            RamMapAction::EmptyWorkingSets,
            RamMapAction::EmptySystemWorkingSet,
            RamMapAction::EmptyModifiedPageList,
            RamMapAction::CombineMemoryPages,
        ];
        for act in all {
            assert_eq!(RamMapAction::from_cli_arg(act.cli_arg()), Some(act));
            assert!(!act.display_name().is_empty());
        }
        assert_eq!(RamMapAction::from_cli_arg("unknown"), None);
    }

    #[test]
    fn kernel_abi_struct_sizes_match_windows_x64() {
        assert_eq!(
            std::mem::size_of::<MemoryCombineInformationEx>(),
            2 * std::mem::size_of::<usize>() + 8
        );
        assert_eq!(
            std::mem::size_of::<SystemMemoryListInformation>(),
            22 * std::mem::size_of::<usize>()
        );
    }

    #[test]
    fn query_memory_lists_and_avail_phys_do_not_panic() {
        assert!(read_avail_phys() > 0);
        // May return Some (elevated) or None (non-elevated), must never panic.
        let _ = query_memory_lists();
    }

    #[test]
    fn privilege_not_held_status_matches_exact_ntstatus() {
        assert!(is_privilege_not_held_status(0xC000_0061_u32 as i32));
        assert!(!is_privilege_not_held_status(0));
        assert!(!is_privilege_not_held_status(0xC000_0022_u32 as i32));
    }

    #[test]
    fn oneshot_exit_code_never_masks_kernel_failure_with_user_trim() {
        let masked = RamMapReport {
            action: RamMapAction::DeepCleanAll,
            kernel_steps_ok: 0,
            kernel_steps_denied: 5,
            user_procs_trimmed: 42,
            avail_delta_bytes: 128 * 1024 * 1024,
            standby_reclaimed_bytes: 0,
            modified_flushed_bytes: 0,
            combined_pages: 0,
            combined_bytes: 0,
            needs_elevation: false,
        };
        assert_eq!(oneshot_exit_code(&masked), 1);
        assert_eq!(masked.outcome(), RamMapOutcome::KernelFailed);
        assert!(finalize_oneshot_result(RamMapAction::DeepCleanAll, 0, Some(masked.clone()), 0).is_err());
        assert!(finalize_oneshot_result(RamMapAction::DeepCleanAll, 1, Some(masked), 0).is_err());

        let partial = RamMapReport {
            action: RamMapAction::DeepCleanAll,
            kernel_steps_ok: 3,
            kernel_steps_denied: 2,
            user_procs_trimmed: 10,
            avail_delta_bytes: 64 * 1024 * 1024,
            standby_reclaimed_bytes: 512 * 1024 * 1024,
            modified_flushed_bytes: 32 * 1024 * 1024,
            combined_pages: 256,
            combined_bytes: 256 * 4096,
            needs_elevation: false,
        };
        assert_eq!(oneshot_exit_code(&partial), 0);
        assert_eq!(partial.outcome(), RamMapOutcome::PartialSuccess);

        let encoded = partial.encode_kv();
        let decoded = RamMapReport::decode_kv(&encoded, RamMapAction::DeepCleanAll).unwrap();
        assert_eq!(decoded, partial);

        let finalized = finalize_oneshot_result(RamMapAction::DeepCleanAll, 0, Some(decoded), 1024).unwrap();
        assert_eq!(finalized.standby_reclaimed_bytes, 512 * 1024 * 1024);
        assert_eq!(finalized.modified_flushed_bytes, 32 * 1024 * 1024);
        assert_eq!(finalized.combined_bytes, 256 * 4096);
    }

    #[test]
    fn rammap_report_outcome_distinguishes_elevation_and_success() {
        let needs_elev = RamMapReport {
            action: RamMapAction::EmptyStandbyList,
            kernel_steps_ok: 0,
            kernel_steps_denied: 1,
            user_procs_trimmed: 0,
            avail_delta_bytes: 0,
            standby_reclaimed_bytes: 0,
            modified_flushed_bytes: 0,
            combined_pages: 0,
            combined_bytes: 0,
            needs_elevation: true,
        };
        assert_eq!(needs_elev.outcome(), RamMapOutcome::NeedsElevation);
        let err = finalize_oneshot_result(RamMapAction::EmptyStandbyList, 1, Some(needs_elev), 0).unwrap_err();
        assert!(err.contains("权限不足"));

        let ok = RamMapReport {
            action: RamMapAction::EmptyStandbyList,
            kernel_steps_ok: 1,
            kernel_steps_denied: 0,
            user_procs_trimmed: 0,
            avail_delta_bytes: 1024,
            standby_reclaimed_bytes: 2048,
            modified_flushed_bytes: 0,
            combined_pages: 0,
            combined_bytes: 0,
            needs_elevation: false,
        };
        assert_eq!(ok.outcome(), RamMapOutcome::Success);
    }

    #[test]
    fn oneshot_report_path_validator_rejects_unc_traversal_and_outside_temp() {
        let temp = Path::new(r"C:\Users\Test\AppData\Local\Temp");
        let good = Path::new(r"C:\Users\Test\AppData\Local\Temp\mactaskmgr-rammap-1234-999-1.txt");
        assert_eq!(validate_oneshot_report_path(good, temp), Some(good.to_path_buf()));

        let rejected = [
            "",
            r"\\attacker\share\mactaskmgr-rammap-1-1-1.txt",
            "//attacker/share/mactaskmgr-rammap-1-1-1.txt",
            r"\\?\UNC\attacker\share\mactaskmgr-rammap-1-1-1.txt",
            r"C:\Users\Test\AppData\Local\Temp\..\mactaskmgr-rammap-1-1-1.txt",
            r"C:\Users\Test\AppData\Local\Temp\.\mactaskmgr-rammap-1-1-1.txt",
            r"C:\Windows\System32\mactaskmgr-rammap-1-1-1.txt",
            r"C:\Users\Test\AppData\Local\Temp\other-file.txt",
            r"C:\Users\Test\AppData\Local\Temp\mactaskmgr-rammap-.txt",
            r"C:\Users\Test\AppData\Local\Temp\mactaskmgr-rammap-1.exe",
            r"C:\Users\Test\AppData\Local\Temp\sub\mactaskmgr-rammap-1.txt",
            "mactaskmgr-rammap-1-1-1.txt",
            "C:\\Users\\Test\\AppData\\Local\\Temp\\mactaskmgr-rammap-1\0.txt",
            r#"C:\Users\Test\AppData\Local\Temp\mactaskmgr-rammap-1".txt"#,
            r"C:\Users\Test\AppData\Local\Temp\%TEMP%\mactaskmgr-rammap-1.txt",
        ];
        for cand in rejected {
            assert_eq!(
                validate_oneshot_report_path(Path::new(cand), temp),
                None,
                "expected report path to be rejected: {cand}"
            );
        }
    }

    #[test]
    fn temp_report_guard_cleans_up_file_on_unwind() {
        let Some(guard) = create_oneshot_report_file() else {
            return;
        };
        let path = guard.0.clone();
        assert!(path.exists());
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _held = guard;
            panic!("simulated panic during elevated handoff");
        }));
        assert!(res.is_err());
        assert!(!path.exists(), "TempReportGuard must remove temp report file on panic unwind");
    }
}
