//! Tiny (<100 KB) fail-safe IFEO `Debugger` shim for `taskmgr.exe`.
//!
//! When Windows IFEO invokes:
//!   `macdock-ifeo-shim.exe <original_taskmgr_path> [args...]`
//!
//! 1. If Shift is held (`GetAsyncKeyState(VK_SHIFT) < 0`) OR Windows is in Safe Mode
//!    (`GetSystemMetrics(SM_CLEANBOOT) != 0`), immediately bypass to stock `taskmgr.exe`.
//! 2. Otherwise try to launch sibling `MacTaskMgr.exe` in the same directory.
//!    If `MacTaskMgr.exe` is missing, fails to launch, or exits within 300 ms with a non-zero
//!    crash/error exit code, automatically fall back to stock `taskmgr.exe`.
//! 3. Stock `taskmgr.exe` is launched using Microsoft's documented anti-recursion mechanism:
//!    `CreateProcessW(..., CREATE_SUSPENDED | DEBUG_ONLY_THIS_PROCESS, ...)` ->
//!    `DebugSetProcessKillOnExit(FALSE)` -> `DebugActiveProcessStop(pid)` -> `ResumeThread(hThread)`.

#![cfg_attr(all(not(test), not(debug_assertions)), no_std)]
#![cfg_attr(all(not(test), not(debug_assertions)), no_main)]
#![cfg_attr(not(test), windows_subsystem = "windows")]

use core::ffi::c_void;
use core::mem::size_of;
use core::ptr::{null, null_mut};

const VK_SHIFT: i32 = 0x10;
const SM_CLEANBOOT: i32 = 67;

const INVALID_FILE_ATTRIBUTES: u32 = 0xFFFF_FFFF;
const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;

const DEBUG_ONLY_THIS_PROCESS: u32 = 0x0000_0002;
const CREATE_SUSPENDED: u32 = 0x0000_0004;
const ANTI_RECURSION_FLAGS: u32 = CREATE_SUSPENDED | DEBUG_ONLY_THIS_PROCESS;

const WAIT_OBJECT_0: u32 = 0x0000_0000;
const WAIT_TIMEOUT: u32 = 0x0000_0102;
const CRASH_FALLBACK_WINDOW_MS: u32 = 300;
const ERROR_ELEVATION_REQUIRED: u32 = 740;
const SW_SHOWNORMAL: i32 = 1;
const LOAD_LIBRARY_SEARCH_SYSTEM32: u32 = 0x0000_0800;
const EMPTY_W: [u16; 1] = [0];
const FALLBACK_SYSTEM32_ASCII: &[u8] = b"C:\\Windows\\System32";

const BYPASS_STOCK_FLAG: &[u8] = b"--bypass-stock";
const RUNAS_VERB_W: [u16; 6] = [
    b'r' as u16,
    b'u' as u16,
    b'n' as u16,
    b'a' as u16,
    b's' as u16,
    0,
];

const PATH_CAP: usize = 1024;
const CMD_CAP: usize = 4096;

#[repr(C)]
struct StartupInfoW {
    cb: u32,
    lp_reserved: *mut u16,
    lp_desktop: *mut u16,
    lp_title: *mut u16,
    dw_x: u32,
    dw_y: u32,
    dw_x_size: u32,
    dw_y_size: u32,
    dw_x_count_chars: u32,
    dw_y_count_chars: u32,
    dw_fill_attribute: u32,
    dw_flags: u32,
    w_show_window: u16,
    cb_reserved2: u16,
    lp_reserved2: *mut u8,
    h_std_input: *mut c_void,
    h_std_output: *mut c_void,
    h_std_error: *mut c_void,
}

impl StartupInfoW {
    fn new() -> Self {
        Self {
            cb: size_of::<Self>() as u32,
            lp_reserved: null_mut(),
            lp_desktop: null_mut(),
            lp_title: null_mut(),
            dw_x: 0,
            dw_y: 0,
            dw_x_size: 0,
            dw_y_size: 0,
            dw_x_count_chars: 0,
            dw_y_count_chars: 0,
            dw_fill_attribute: 0,
            dw_flags: 0,
            w_show_window: 0,
            cb_reserved2: 0,
            lp_reserved2: null_mut(),
            h_std_input: null_mut(),
            h_std_output: null_mut(),
            h_std_error: null_mut(),
        }
    }
}

#[repr(C)]
struct ProcessInformation {
    h_process: *mut c_void,
    h_thread: *mut c_void,
    dw_process_id: u32,
    dw_thread_id: u32,
}

impl ProcessInformation {
    fn zeroed() -> Self {
        Self {
            h_process: null_mut(),
            h_thread: null_mut(),
            dw_process_id: 0,
            dw_thread_id: 0,
        }
    }
}

#[link(name = "kernel32")]
extern "system" {
    fn GetCommandLineW() -> *const u16;
    fn GetModuleFileNameW(h_module: *mut c_void, lp_filename: *mut u16, n_size: u32) -> u32;
    fn GetSystemDirectoryW(lp_buffer: *mut u16, u_size: u32) -> u32;
    fn GetFileAttributesW(lp_file_name: *const u16) -> u32;
    fn CreateProcessW(
        lp_application_name: *const u16,
        lp_command_line: *mut u16,
        lp_process_attributes: *const c_void,
        lp_thread_attributes: *const c_void,
        b_inherit_handles: i32,
        dw_creation_flags: u32,
        lp_environment: *const c_void,
        lp_current_directory: *const u16,
        lp_startup_info: *const StartupInfoW,
        lp_process_information: *mut ProcessInformation,
    ) -> i32;
    fn WaitForSingleObject(h_handle: *mut c_void, dw_milliseconds: u32) -> u32;
    fn GetExitCodeProcess(h_process: *mut c_void, lp_exit_code: *mut u32) -> i32;
    fn DebugSetProcessKillOnExit(kill_on_exit: i32) -> i32;
    fn DebugActiveProcessStop(dw_process_id: u32) -> i32;
    fn ResumeThread(h_thread: *mut c_void) -> u32;
    fn TerminateProcess(h_process: *mut c_void, u_exit_code: u32) -> i32;
    fn CloseHandle(h_object: *mut c_void) -> i32;
    fn GetLastError() -> u32;
    fn SetDefaultDllDirectories(directory_flags: u32) -> i32;
    fn SetDllDirectoryW(lp_path_name: *const u16) -> i32;
    #[cfg(all(not(test), not(debug_assertions)))]
    fn ExitProcess(u_exit_code: u32) -> !;
}

#[link(name = "user32")]
extern "system" {
    fn GetAsyncKeyState(v_key: i32) -> i16;
    fn GetSystemMetrics(n_index: i32) -> i32;
}

#[link(name = "shell32")]
extern "system" {
    fn ShellExecuteW(
        hwnd: *mut c_void,
        lp_operation: *const u16,
        lp_file: *const u16,
        lp_parameters: *const u16,
        lp_directory: *const u16,
        n_show_cmd: i32,
    ) -> isize;
}

/// Restricts process-wide DLL loading to `%SystemRoot%\System32` and removes CWD from the
/// search path before any Shell/elevation API (`ShellExecuteW`) is invoked.
fn harden_dll_search_order() {
    unsafe {
        let _ = SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32);
        let _ = SetDllDirectoryW(EMPTY_W.as_ptr());
    }
}

/// Returns `true` iff `ShellExecuteW` returned an `HINSTANCE` value `> 32` (success).
#[inline]
fn shell_execute_succeeded(res: isize) -> bool {
    res > 32
}

/// Pure bypass predicate: bypass directly to stock `taskmgr.exe` whenever Shift is held
/// or Windows booted in Safe Mode (`SM_CLEANBOOT != 0`).
#[inline]
fn should_bypass_to_stock(shift_held: bool, clean_boot: i32) -> bool {
    shift_held || clean_boot != 0
}

#[inline]
fn anti_recursion_creation_flags() -> u32 {
    ANTI_RECURSION_FLAGS
}

#[inline]
fn is_space(c: u16) -> bool {
    c == b' ' as u16 || c == b'\t' as u16
}

#[inline]
fn ascii_lower(c: u16) -> u16 {
    if c >= b'A' as u16 && c <= b'Z' as u16 {
        c + 32
    } else {
        c
    }
}

fn trim_leading_ws(mut s: &[u16]) -> &[u16] {
    while let Some((&first, rest)) = s.split_first() {
        if is_space(first) {
            s = rest;
        } else {
            break;
        }
    }
    s
}

/// Splits the first command-line token (respecting double quotes) from the remaining slice.
/// Returns `(token_without_outer_quotes, remaining_trimmed)`.
fn split_first_token(cmd: &[u16]) -> (&[u16], &[u16]) {
    let s = trim_leading_ws(cmd);
    let Some((&first, after_first)) = s.split_first() else {
        return (&[], &[]);
    };
    if first == b'"' as u16 {
        let mut i = 0;
        while let Some(&ch) = after_first.get(i) {
            if ch == b'"' as u16 {
                break;
            }
            i += 1;
        }
        let token = after_first.get(..i).unwrap_or(&[]);
        let rest_start = if i < after_first.len() { i + 1 } else { i };
        let rest = after_first.get(rest_start..).unwrap_or(&[]);
        (token, trim_leading_ws(rest))
    } else {
        let mut i = 0;
        while let Some(&ch) = s.get(i) {
            if is_space(ch) {
                break;
            }
            i += 1;
        }
        (
            s.get(..i).unwrap_or(&[]),
            trim_leading_ws(s.get(i..).unwrap_or(&[])),
        )
    }
}

fn eq_ascii_ci(slice: &[u16], ascii: &[u8]) -> bool {
    if slice.len() != ascii.len() {
        return false;
    }
    for (&a, &b) in slice.iter().zip(ascii.iter()) {
        if ascii_lower(a) != ascii_lower(b as u16) {
            return false;
        }
    }
    true
}

fn ends_with_ascii_ci(slice: &[u16], suffix: &[u8]) -> bool {
    let Some(start) = slice.len().checked_sub(suffix.len()) else {
        return false;
    };
    slice
        .get(start..)
        .is_some_and(|tail| eq_ascii_ci(tail, suffix))
}

fn eq_u16_ascii_ci(a: &[u16], b: &[u16]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    for (&lhs, &rhs) in a.iter().zip(b.iter()) {
        if ascii_lower(lhs) != ascii_lower(rhs) {
            return false;
        }
    }
    true
}

fn contains_u16(slice: &[u16], needle: u16) -> bool {
    for &c in slice {
        if c == needle {
            return true;
        }
    }
    false
}

fn basename_u16(path: &[u16]) -> &[u16] {
    let mut last_sep = None;
    for (i, &c) in path.iter().enumerate() {
        if c == b'\\' as u16 || c == b'/' as u16 {
            last_sep = Some(i);
        }
    }
    match last_sep {
        Some(idx) => path.get(idx + 1..).unwrap_or(&[]),
        None => path,
    }
}

fn is_taskmgr_image_token(tok: &[u16]) -> bool {
    let base = basename_u16(tok);
    eq_ascii_ci(base, b"taskmgr.exe") || eq_ascii_ci(base, b"taskmgr")
}

/// Pure predicate: returns `true` only when `CreateProcessW` failed specifically with
/// `ERROR_ELEVATION_REQUIRED` (740) and we are NOT already in a `--bypass-stock` elevated
/// relaunch (preventing any infinite UAC or IFEO recursion loop).
#[inline]
fn should_fallback_to_elevated_shim(
    create_process_ok: bool,
    last_error: u32,
    already_bypass_elevated: bool,
) -> bool {
    !create_process_ok && last_error == ERROR_ELEVATION_REQUIRED && !already_bypass_elevated
}

/// Checks if the first token after argv[0] is `--bypass-stock` (case-insensitive).
/// If so, returns `Some(remaining_args)` so the elevated shim launches stock `taskmgr.exe`
/// directly with `allow_elevation_fallback = false`.
fn strip_bypass_stock_flag(after_argv0: &[u16]) -> Option<&[u16]> {
    let (first, rest) = split_first_token(after_argv0);
    if eq_ascii_ci(first, BYPASS_STOCK_FLAG) {
        Some(rest)
    } else {
        None
    }
}

/// Builds `--bypass-stock [extra_args]\0` for `ShellExecuteW(..., "runas", self_exe, ...)`.
/// Rejects embedded NULs or buffer overflow.
fn build_bypass_stock_args(extra_args: &[u16], out: &mut [u16]) -> Option<usize> {
    let extra = trim_leading_ws(extra_args);
    if contains_u16(extra, 0) {
        return None;
    }
    let mut pos = push_ascii(out, 0, BYPASS_STOCK_FLAG)?;
    if !extra.is_empty() {
        pos = push_ascii(out, pos, b" ")?;
        pos = push_u16s(out, pos, extra)?;
    }
    *out.get_mut(pos)? = 0;
    Some(pos + 1)
}

/// Checks if any token in `args` equals `--smoke-test` (case-insensitive).
fn has_smoke_test_flag(mut args: &[u16]) -> bool {
    loop {
        let trimmed = trim_leading_ws(args);
        if trimmed.is_empty() {
            return false;
        }
        let (tok, rest) = split_first_token(trimmed);
        if eq_ascii_ci(tok, b"--smoke-test") {
            return true;
        }
        if rest.len() >= trimmed.len() {
            return false;
        }
        args = rest;
    }
}

/// Given the command line after argv[0], strips the original `taskmgr.exe` image path (argv[1])
/// that Windows IFEO prepends, leaving only real passthrough arguments (e.g. `/7`).
fn extract_passthrough_args(after_argv0: &[u16]) -> &[u16] {
    let (first, rest) = split_first_token(after_argv0);
    if first.is_empty() {
        return &[];
    }
    if is_taskmgr_image_token(first) {
        rest
    } else {
        trim_leading_ws(after_argv0)
    }
}

/// Appends `src` UTF-16 code units into `dst` at `pos`, returning new length or `None` if overflow.
fn push_u16s(dst: &mut [u16], pos: usize, src: &[u16]) -> Option<usize> {
    let end = pos.checked_add(src.len())?;
    if end >= dst.len() {
        return None;
    }
    let target = dst.get_mut(pos..end)?;
    target.copy_from_slice(src);
    Some(end)
}

fn push_ascii(dst: &mut [u16], pos: usize, src: &[u8]) -> Option<usize> {
    let end = pos.checked_add(src.len())?;
    if end >= dst.len() {
        return None;
    }
    let target = dst.get_mut(pos..end)?;
    for (slot, &b) in target.iter_mut().zip(src.iter()) {
        *slot = b as u16;
    }
    Some(end)
}

/// Builds `<dir_of_self>\MacTaskMgr.exe\0` in `out`, returning the slice without the NUL.
fn build_sibling_mactaskmgr_path<'a>(self_exe: &[u16], out: &'a mut [u16]) -> Option<&'a [u16]> {
    if self_exe.is_empty() || contains_u16(self_exe, 0) {
        return None;
    }
    let mut last_sep = None;
    for (i, &c) in self_exe.iter().enumerate() {
        if c == b'\\' as u16 || c == b'/' as u16 {
            last_sep = Some(i);
        }
    }
    let dir_prefix = self_exe.get(..last_sep?.checked_add(1)?)?;
    let mut pos = push_u16s(out, 0, dir_prefix)?;
    pos = push_ascii(out, pos, b"MacTaskMgr.exe")?;
    *out.get_mut(pos)? = 0;
    out.get(..pos)
}

/// Builds `<system_dir>\taskmgr.exe\0` in `out`, returning the slice without the NUL.
fn build_stock_taskmgr_path<'a>(sys_dir: &[u16], out: &'a mut [u16]) -> Option<&'a [u16]> {
    if sys_dir.is_empty() || contains_u16(sys_dir, 0) {
        return None;
    }
    let mut pos = push_u16s(out, 0, sys_dir)?;
    if pos > 0
        && out
            .get(pos - 1)
            .is_some_and(|&c| c != b'\\' as u16 && c != b'/' as u16)
    {
        pos = push_ascii(out, pos, b"\\")?;
    }
    pos = push_ascii(out, pos, b"taskmgr.exe")?;
    *out.get_mut(pos)? = 0;
    out.get(..pos)
}

/// Builds `"<exe_path>" [extra_args]\0` in `out`, returning total length including NUL.
/// Rejects empty `exe_path`, trailing backslash (which would escape the closing quote under
/// Windows CRT `CommandLineToArgvW`), embedded quotes or NULs in `exe_path`, and embedded NULs in `extra_args`.
fn build_quoted_cmdline(exe_path: &[u16], extra_args: &[u16], out: &mut [u16]) -> Option<usize> {
    if exe_path.is_empty()
        || exe_path.last() == Some(&(b'\\' as u16))
        || contains_u16(exe_path, b'"' as u16)
        || contains_u16(exe_path, 0)
    {
        return None;
    }
    let extra = trim_leading_ws(extra_args);
    if contains_u16(extra, 0) {
        return None;
    }
    let mut pos = push_ascii(out, 0, b"\"")?;
    pos = push_u16s(out, pos, exe_path)?;
    pos = push_ascii(out, pos, b"\"")?;
    if !extra.is_empty() {
        pos = push_ascii(out, pos, b" ")?;
        pos = push_u16s(out, pos, extra)?;
    }
    *out.get_mut(pos)? = 0;
    Some(pos + 1)
}

unsafe fn wide_ptr_as_slice<'a>(ptr: *const u16, max_len: usize) -> &'a [u16] {
    if ptr.is_null() {
        return &[];
    }
    let mut len = 0;
    while len < max_len && *ptr.add(len) != 0 {
        len += 1;
    }
    core::slice::from_raw_parts(ptr, len)
}

#[inline]
fn is_regular_file_attrs(attrs: u32) -> bool {
    attrs != INVALID_FILE_ATTRIBUTES
        && (attrs & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT)) == 0
}

fn file_exists(path_z: &[u16]) -> bool {
    if path_z.last() != Some(&0) {
        return false;
    }
    let attrs = unsafe { GetFileAttributesW(path_z.as_ptr()) };
    is_regular_file_attrs(attrs)
}

fn resolve_self_exe(buf: &mut [u16; PATH_CAP]) -> Option<&[u16]> {
    let len = unsafe { GetModuleFileNameW(null_mut(), buf.as_mut_ptr(), (buf.len() - 1) as u32) } as usize;
    if len == 0 || len >= buf.len() - 1 {
        return None;
    }
    *buf.get_mut(len)? = 0;
    buf.get(..len)
}

/// Formats `sys_dir` (or falls back to `C:\Windows\System32` if empty/invalid) as a NUL-terminated
/// UTF-16 path in `out`, returning the slice without the trailing NUL.
fn build_system_dir_path<'a>(sys_dir: &[u16], out: &'a mut [u16]) -> Option<&'a [u16]> {
    if !sys_dir.is_empty() && !contains_u16(sys_dir, 0) {
        if let Some(pos) = push_u16s(out, 0, sys_dir) {
            *out.get_mut(pos)? = 0;
            return out.get(..pos);
        }
    }
    let pos = push_ascii(out, 0, FALLBACK_SYSTEM32_ASCII)?;
    *out.get_mut(pos)? = 0;
    out.get(..pos)
}

fn resolve_system_dir(buf: &mut [u16; PATH_CAP]) -> Option<&[u16]> {
    let mut raw = [0u16; PATH_CAP];
    let len = unsafe { GetSystemDirectoryW(raw.as_mut_ptr(), (raw.len() - 1) as u32) } as usize;
    let slice = if len > 0 && len < raw.len() - 1 {
        raw.get(..len).unwrap_or(&[])
    } else {
        &[]
    };
    build_system_dir_path(slice, buf)
}

fn resolve_stock_taskmgr(buf: &mut [u16; PATH_CAP]) -> Option<&[u16]> {
    let mut sys_dir = [0u16; PATH_CAP];
    let dir = resolve_system_dir(&mut sys_dir)?;
    build_stock_taskmgr_path(dir, buf)
}

/// Attempts to launch sibling `MacTaskMgr.exe`.
/// Returns `true` if `MacTaskMgr.exe` launched and either stayed alive for 300 ms
/// or exited cleanly with code 0 (e.g. single-instance IPC handoff).
/// Returns `false` if missing, failed to launch, or crashed within 300 ms.
fn try_launch_mactaskmgr(extra_args: &[u16]) -> bool {
    let mut self_buf = [0u16; PATH_CAP];
    let Some(self_exe) = resolve_self_exe(&mut self_buf) else {
        return false;
    };
    let mut target_buf = [0u16; PATH_CAP];
    let Some(target_len) = build_sibling_mactaskmgr_path(self_exe, &mut target_buf).map(|s| s.len()) else {
        return false;
    };
    let Some(target_slice) = target_buf.get(..target_len) else {
        return false;
    };
    // Guard against self-recursion if the shim binary was ever renamed to MacTaskMgr.exe.
    if eq_u16_ascii_ci(self_exe, target_slice) {
        return false;
    }
    let Some(target_z) = target_buf.get(..=target_len) else {
        return false;
    };
    if !file_exists(target_z) {
        return false;
    }

    let mut cmd_buf = [0u16; CMD_CAP];
    if build_quoted_cmdline(target_slice, extra_args, &mut cmd_buf).is_none()
        && build_quoted_cmdline(target_slice, &[], &mut cmd_buf).is_none()
    {
        return false;
    }

    let mut sys_dir_buf = [0u16; PATH_CAP];
    let work_dir_ptr = if resolve_system_dir(&mut sys_dir_buf).is_some() {
        sys_dir_buf.as_ptr()
    } else {
        null()
    };

    let si = StartupInfoW::new();
    let mut pi = ProcessInformation::zeroed();
    let ok = unsafe {
        CreateProcessW(
            target_buf.as_ptr(),
            cmd_buf.as_mut_ptr(),
            null(),
            null(),
            0,
            0,
            null(),
            work_dir_ptr,
            &si,
            &mut pi,
        )
    };
    if ok == 0 {
        return false;
    }

    unsafe {
        if !pi.h_thread.is_null() {
            let _ = CloseHandle(pi.h_thread);
        }
        if pi.h_process.is_null() {
            return false;
        }
        let wait = WaitForSingleObject(pi.h_process, CRASH_FALLBACK_WINDOW_MS);
        let healthy = match wait {
            WAIT_TIMEOUT => true, // Still running stably after 300 ms
            WAIT_OBJECT_0 => {
                let mut exit_code: u32 = 1;
                if GetExitCodeProcess(pi.h_process, &mut exit_code) != 0 {
                    exit_code == 0 // Clean single-instance handoff exits 0; crash exits non-zero
                } else {
                    false
                }
            }
            _ => false,
        };
        let _ = CloseHandle(pi.h_process);
        healthy
    }
}

/// Pure testable finalizer for the suspended-debug anti-recursion launch sequence.
/// Guarantees that on any partial failure (`DebugActiveProcessStop` failing, null thread handle,
/// or `ResumeThread` returning `u32::MAX`), the suspended child process is terminated and both
/// handles are always closed with zero leaks or orphan suspended processes.
fn finalize_bypass_launch<F1, F2, F3, F4, F5>(
    has_thread: bool,
    has_process: bool,
    mut set_kill_on_exit: F1,
    mut stop_debug: F2,
    mut resume_thread: F3,
    mut terminate_process: F4,
    mut close_handle: F5,
) -> bool
where
    F1: FnMut() -> bool,
    F2: FnMut() -> bool,
    F3: FnMut() -> bool,
    F4: FnMut(),
    F5: FnMut(bool), // true = thread handle, false = process handle
{
    // Best-effort: prevent OS from killing child when shim exits.
    let _ = set_kill_on_exit();
    // Detach debugger while child is suspended; if detach fails, abort & terminate child.
    let detached = stop_debug();
    let resumed = if detached && has_thread {
        resume_thread()
    } else {
        false
    };
    if !resumed && has_process {
        terminate_process();
    }
    if has_thread {
        close_handle(true);
    }
    if has_process {
        close_handle(false);
    }
    resumed
}

/// Elevates `macdock-ifeo-shim.exe` itself via `ShellExecuteW("runas", self_exe, "--bypass-stock ...")`
/// so the elevated shim can spawn stock `taskmgr.exe` with `CREATE_SUSPENDED | DEBUG_ONLY_THIS_PROCESS`.
/// Elevating the shim instead of `taskmgr.exe` strictly avoids re-triggering IFEO recursion.
fn relaunch_self_elevated_for_stock_bypass(extra_args: &[u16]) -> bool {
    let mut self_buf = [0u16; PATH_CAP];
    let Some(self_len) = resolve_self_exe(&mut self_buf).map(|s| s.len()) else {
        return false;
    };
    if self_len == 0 {
        return false;
    }
    let mut params_buf = [0u16; CMD_CAP];
    if build_bypass_stock_args(extra_args, &mut params_buf).is_none()
        && build_bypass_stock_args(&[], &mut params_buf).is_none()
    {
        return false;
    }
    let mut sys_dir_buf = [0u16; PATH_CAP];
    let work_dir_ptr = if resolve_system_dir(&mut sys_dir_buf).is_some() {
        sys_dir_buf.as_ptr()
    } else {
        null()
    };
    let res = unsafe {
        ShellExecuteW(
            null_mut(),
            RUNAS_VERB_W.as_ptr(),
            self_buf.as_ptr(),
            params_buf.as_ptr(),
            work_dir_ptr,
            SW_SHOWNORMAL,
        )
    };
    shell_execute_succeeded(res)
}

/// Spawns stock `%SystemRoot%\System32\taskmgr.exe` without triggering IFEO recursion:
/// `CREATE_SUSPENDED | DEBUG_ONLY_THIS_PROCESS` -> `DebugSetProcessKillOnExit(FALSE)` ->
/// `DebugActiveProcessStop(pid)` -> `ResumeThread(hThread)`.
///
/// If called from an unelevated process and `CreateProcessW` fails with `ERROR_ELEVATION_REQUIRED`
/// (740), falls back cleanly by elevating `macdock-ifeo-shim.exe` itself with `--bypass-stock`
/// (never calling `ShellExecuteW` on `taskmgr.exe` and never elevating twice).
fn launch_stock_taskmgr_bypass(extra_args: &[u16], allow_elevation_fallback: bool) -> bool {
    let mut stock_buf = [0u16; PATH_CAP];
    let Some(stock_len) = resolve_stock_taskmgr(&mut stock_buf).map(|s| s.len()) else {
        return false;
    };
    let Some(stock_slice) = stock_buf.get(..stock_len) else {
        return false;
    };
    let mut cmd_buf = [0u16; CMD_CAP];
    // Never lock the user out of Task Manager if passthrough args exceed CMD_CAP or contain NULs:
    // fall back cleanly to launching stock taskmgr.exe with no extra arguments.
    if build_quoted_cmdline(stock_slice, extra_args, &mut cmd_buf).is_none()
        && build_quoted_cmdline(stock_slice, &[], &mut cmd_buf).is_none()
    {
        return false;
    }

    let mut sys_dir_buf = [0u16; PATH_CAP];
    let work_dir_ptr = if resolve_system_dir(&mut sys_dir_buf).is_some() {
        sys_dir_buf.as_ptr()
    } else {
        null()
    };

    let si = StartupInfoW::new();
    let mut pi = ProcessInformation::zeroed();
    let ok = unsafe {
        CreateProcessW(
            stock_buf.as_ptr(),
            cmd_buf.as_mut_ptr(),
            null(),
            null(),
            0,
            anti_recursion_creation_flags(),
            null(),
            work_dir_ptr,
            &si,
            &mut pi,
        )
    };
    if ok == 0 {
        let last_err = unsafe { GetLastError() };
        if should_fallback_to_elevated_shim(false, last_err, !allow_elevation_fallback) {
            return relaunch_self_elevated_for_stock_bypass(extra_args);
        }
        return false;
    }

    let h_thread = pi.h_thread;
    let h_process = pi.h_process;
    let pid = pi.dw_process_id;
    finalize_bypass_launch(
        !h_thread.is_null(),
        !h_process.is_null(),
        || unsafe { DebugSetProcessKillOnExit(0) != 0 },
        || unsafe { DebugActiveProcessStop(pid) != 0 },
        || unsafe { ResumeThread(h_thread) != u32::MAX },
        || unsafe {
            let _ = TerminateProcess(h_process, 1);
        },
        |is_thread| unsafe {
            let h = if is_thread { h_thread } else { h_process };
            let _ = CloseHandle(h);
        },
    )
}

/// Non-mutating `--smoke-test` self-check: verifies bypass predicate, anti-recursion flags,
/// sibling `MacTaskMgr.exe` path formatting, and stock `taskmgr.exe` resolution.
fn run_smoke_test() -> u32 {
    // 1. Verify Shift / Safe Mode bypass predicate
    if !should_bypass_to_stock(true, 0)
        || !should_bypass_to_stock(false, 1)
        || !should_bypass_to_stock(false, 2)
        || !should_bypass_to_stock(true, 1)
        || should_bypass_to_stock(false, 0)
    {
        return 10;
    }

    // 2. Verify anti-recursion creation flags (CREATE_SUSPENDED | DEBUG_ONLY_THIS_PROCESS)
    if anti_recursion_creation_flags() != (CREATE_SUSPENDED | DEBUG_ONLY_THIS_PROCESS) {
        return 11;
    }

    // 3. Verify binary self-path resolution and sibling MacTaskMgr.exe path construction
    let mut self_buf = [0u16; PATH_CAP];
    let Some(self_exe) = resolve_self_exe(&mut self_buf) else {
        return 12;
    };
    let mut sibling_buf = [0u16; PATH_CAP];
    let Some(sibling) = build_sibling_mactaskmgr_path(self_exe, &mut sibling_buf) else {
        return 13;
    };
    if !ends_with_ascii_ci(sibling, b"\\MacTaskMgr.exe") {
        return 14;
    }

    // 4. Verify stock System32\taskmgr.exe path resolution and presence on Windows
    let mut stock_buf = [0u16; PATH_CAP];
    let Some(stock_len) = resolve_stock_taskmgr(&mut stock_buf).map(|s| s.len()) else {
        return 15;
    };
    let Some(stock_slice) = stock_buf.get(..stock_len) else {
        return 16;
    };
    if !ends_with_ascii_ci(stock_slice, b"\\taskmgr.exe") {
        return 16;
    }
    let Some(stock_z) = stock_buf.get(..=stock_len) else {
        return 17;
    };
    if !file_exists(stock_z) {
        return 17;
    }

    // 5. Verify quoted command line assembly and elevation fallback predicate
    let mut cmd_buf = [0u16; CMD_CAP];
    let sample_arg: [u16; 2] = [b'/' as u16, b'7' as u16];
    if build_quoted_cmdline(stock_slice, &sample_arg, &mut cmd_buf).is_none() {
        return 18;
    }
    if !should_fallback_to_elevated_shim(false, ERROR_ELEVATION_REQUIRED, false)
        || should_fallback_to_elevated_shim(false, ERROR_ELEVATION_REQUIRED, true)
        || should_fallback_to_elevated_shim(false, 5, false)
        || should_fallback_to_elevated_shim(true, ERROR_ELEVATION_REQUIRED, false)
    {
        return 19;
    }

    0
}

fn shim_main() -> u32 {
    harden_dll_search_order();

    let raw_cmd = unsafe { wide_ptr_as_slice(GetCommandLineW(), CMD_CAP - 1) };
    let (_, after_argv0) = split_first_token(raw_cmd);

    if has_smoke_test_flag(after_argv0) {
        return run_smoke_test();
    }

    // Elevated self-relaunch path: bypass directly to stock taskmgr.exe and NEVER elevate again.
    if let Some(after_bypass) = strip_bypass_stock_flag(after_argv0) {
        return if launch_stock_taskmgr_bypass(after_bypass, false) {
            0
        } else {
            2
        };
    }

    let passthrough = extract_passthrough_args(after_argv0);

    let shift_held = unsafe { GetAsyncKeyState(VK_SHIFT) } < 0;
    let clean_boot = unsafe { GetSystemMetrics(SM_CLEANBOOT) };
    if should_bypass_to_stock(shift_held, clean_boot) {
        return if launch_stock_taskmgr_bypass(passthrough, true) { 0 } else { 2 };
    }

    if try_launch_mactaskmgr(passthrough) {
        return 0;
    }

    if launch_stock_taskmgr_bypass(passthrough, true) {
        0
    } else {
        3
    }
}

#[cfg(all(not(test), not(debug_assertions)))]
#[no_mangle]
pub extern "system" fn mainCRTStartup() -> ! {
    let code = shim_main();
    unsafe { ExitProcess(code) }
}

#[cfg(all(not(test), not(debug_assertions)))]
#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    unsafe { ExitProcess(1) }
}

#[cfg(any(test, debug_assertions))]
fn main() {
    let code = shim_main();
    std::process::exit(code as i32);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn to_u16(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    fn from_u16(s: &[u16]) -> String {
        let end = s.iter().position(|&c| c == 0).unwrap_or(s.len());
        String::from_utf16_lossy(&s[..end])
    }

    #[test]
    fn ffi_struct_sizes_match_win32_abi() {
        #[cfg(target_pointer_width = "64")]
        {
            assert_eq!(size_of::<StartupInfoW>(), 104);
            assert_eq!(size_of::<ProcessInformation>(), 24);
        }
        #[cfg(target_pointer_width = "32")]
        {
            assert_eq!(size_of::<StartupInfoW>(), 68);
            assert_eq!(size_of::<ProcessInformation>(), 16);
        }
    }

    #[test]
    fn bypass_predicate_triggers_on_shift_or_safe_mode() {
        assert!(!should_bypass_to_stock(false, 0));
        assert!(should_bypass_to_stock(true, 0));
        assert!(should_bypass_to_stock(false, 1));
        assert!(should_bypass_to_stock(false, 2));
        assert!(should_bypass_to_stock(true, 1));
    }

    #[test]
    fn anti_recursion_flags_include_suspended_and_debug_only() {
        let flags = anti_recursion_creation_flags();
        assert_eq!(flags & CREATE_SUSPENDED, CREATE_SUSPENDED);
        assert_eq!(flags & DEBUG_ONLY_THIS_PROCESS, DEBUG_ONLY_THIS_PROCESS);
    }

    #[test]
    fn extracts_passthrough_args_from_ifeo_cmdline() {
        let cmd = to_u16(r#""C:\Program Files\MacDock\macdock-ifeo-shim.exe" C:\Windows\system32\taskmgr.exe /7"#);
        let (_, after0) = split_first_token(&cmd);
        let extra = extract_passthrough_args(after0);
        assert_eq!(from_u16(extra), "/7");

        let cmd2 = to_u16(r#"macdock-ifeo-shim.exe "C:\Windows\System32\Taskmgr.exe" /4 /d"#);
        let (_, after0_2) = split_first_token(&cmd2);
        let extra2 = extract_passthrough_args(after0_2);
        assert_eq!(from_u16(extra2), "/4 /d");

        let cmd3 = to_u16(r#"macdock-ifeo-shim.exe --smoke-test"#);
        let (_, after0_3) = split_first_token(&cmd3);
        assert!(has_smoke_test_flag(after0_3));
    }

    #[test]
    fn builds_sibling_and_stock_paths_and_quoted_cmdline() {
        let self_exe = to_u16(r"C:\Program Files\MacDock\macdock-ifeo-shim.exe");
        let mut sibling = [0u16; PATH_CAP];
        let sib = build_sibling_mactaskmgr_path(&self_exe, &mut sibling).expect("sibling path");
        assert_eq!(from_u16(sib), r"C:\Program Files\MacDock\MacTaskMgr.exe");

        let sys_dir = to_u16(r"C:\Windows\System32");
        let mut stock = [0u16; PATH_CAP];
        let st = build_stock_taskmgr_path(&sys_dir, &mut stock).expect("stock path");
        assert_eq!(from_u16(st), r"C:\Windows\System32\taskmgr.exe");

        let mut cmd = [0u16; CMD_CAP];
        let extra = to_u16("/7");
        let n = build_quoted_cmdline(st, &extra, &mut cmd).expect("quoted cmd");
        assert_eq!(from_u16(&cmd[..n]), r#""C:\Windows\System32\taskmgr.exe" /7"#);
    }

    #[test]
    fn smoke_test_passes_without_mutating_system() {
        assert_eq!(run_smoke_test(), 0);
    }

    #[test]
    fn smoke_test_flag_survives_empty_quoted_tokens() {
        let cmd = to_u16(r#""" "" --smoke-test"#);
        assert!(has_smoke_test_flag(&cmd));
        let cmd_none = to_u16(r#""" "" /7"#);
        assert!(!has_smoke_test_flag(&cmd_none));
    }

    #[test]
    fn passthrough_args_strip_exact_taskmgr_basename_only() {
        // Without .exe suffix
        let cmd_no_ext = to_u16(r#"C:\Windows\System32\taskmgr /7"#);
        assert_eq!(from_u16(extract_passthrough_args(&cmd_no_ext)), "/7");

        // Non-matching prefix must NOT be stripped as taskmgr.exe
        let cmd_spoof = to_u16(r#"C:\evil\not_taskmgr.exe /7"#);
        assert_eq!(from_u16(extract_passthrough_args(&cmd_spoof)), r#"C:\evil\not_taskmgr.exe /7"#);

        // Forward-slash path
        let cmd_slash = to_u16(r#"C:/Windows/System32/TaskMgr.exe /4"#);
        assert_eq!(from_u16(extract_passthrough_args(&cmd_slash)), "/4");
    }

    #[test]
    fn build_quoted_cmdline_rejects_injection_and_empty_or_nul() {
        let mut out = [0u16; 64];
        // Empty exe path rejected
        assert!(build_quoted_cmdline(&[], &[], &mut out).is_none());
        // Embedded quote in exe path rejected (prevents argument injection)
        let bad_exe = to_u16(r#"C:\bad"path\taskmgr.exe"#);
        assert!(build_quoted_cmdline(&bad_exe, &[], &mut out).is_none());
        // Embedded NUL in exe path rejected
        let mut nul_exe = to_u16(r"C:\Windows\System32\taskmgr.exe");
        nul_exe.push(0);
        assert!(build_quoted_cmdline(&nul_exe, &[], &mut out).is_none());
        // Embedded NUL in extra args rejected
        let good_exe = to_u16(r"C:\Windows\System32\taskmgr.exe");
        let nul_args = [b'/' as u16, 0, b'7' as u16];
        assert!(build_quoted_cmdline(&good_exe, &nul_args, &mut out).is_none());
        // Tiny buffer overflow rejected safely
        let mut tiny = [0u16; 8];
        assert!(build_quoted_cmdline(&good_exe, &[], &mut tiny).is_none());
    }

    #[test]
    fn build_stock_taskmgr_rejects_empty_sysdir_and_self_recursion_check() {
        let mut out = [0u16; PATH_CAP];
        assert!(build_stock_taskmgr_path(&[], &mut out).is_none());

        let self_as_target = to_u16(r"C:\MacDock\MacTaskMgr.exe");
        let mut sib = [0u16; PATH_CAP];
        let target = build_sibling_mactaskmgr_path(&self_as_target, &mut sib).unwrap();
        assert!(eq_u16_ascii_ci(&self_as_target, target));
    }

    #[test]
    fn finalize_bypass_launch_cleans_up_on_partial_failure() {
        // Happy path: no terminate, both handles closed, returns true
        let mut terminated = false;
        let mut closed_t = false;
        let mut closed_p = false;
        let ok = finalize_bypass_launch(
            true,
            true,
            || true,
            || true,
            || true,
            || terminated = true,
            |is_t| if is_t { closed_t = true } else { closed_p = true },
        );
        assert!(ok);
        assert!(!terminated);
        assert!(closed_t && closed_p);

        // DebugActiveProcessStop fails: must NOT resume, MUST terminate child, close both handles
        let mut resumed = false;
        let mut terminated = false;
        let mut closed_t = false;
        let mut closed_p = false;
        let ok = finalize_bypass_launch(
            true,
            true,
            || true,
            || false,
            || {
                resumed = true;
                true
            },
            || terminated = true,
            |is_t| if is_t { closed_t = true } else { closed_p = true },
        );
        assert!(!ok);
        assert!(!resumed);
        assert!(terminated);
        assert!(closed_t && closed_p);

        // ResumeThread fails: MUST terminate child, close both handles
        let mut terminated = false;
        let mut closed_t = false;
        let mut closed_p = false;
        let ok = finalize_bypass_launch(
            true,
            true,
            || true,
            || true,
            || false,
            || terminated = true,
            |is_t| if is_t { closed_t = true } else { closed_p = true },
        );
        assert!(!ok);
        assert!(terminated);
        assert!(closed_t && closed_p);
    }

    #[test]
    fn elevation_fallback_triggers_only_on_740_and_never_recurses() {
        // Unelevated CreateProcessW failed with ERROR_ELEVATION_REQUIRED (740) -> trigger fallback
        assert!(should_fallback_to_elevated_shim(false, ERROR_ELEVATION_REQUIRED, false));
        // Already in --bypass-stock elevated relaunch -> MUST NOT recurse
        assert!(!should_fallback_to_elevated_shim(false, ERROR_ELEVATION_REQUIRED, true));
        // Other errors (e.g. ACCESS_DENIED = 5, FILE_NOT_FOUND = 2) -> do not trigger elevation fallback
        assert!(!should_fallback_to_elevated_shim(false, 5, false));
        assert!(!should_fallback_to_elevated_shim(false, 2, false));
        // CreateProcessW succeeded -> never trigger fallback
        assert!(!should_fallback_to_elevated_shim(true, ERROR_ELEVATION_REQUIRED, false));
    }

    #[test]
    fn bypass_stock_flag_roundtrip_and_sanitization() {
        let mut out = [0u16; CMD_CAP];
        let extra = to_u16("/7 /d");
        let n = build_bypass_stock_args(&extra, &mut out).expect("bypass args");
        let built = from_u16(&out[..n]);
        assert_eq!(built, "--bypass-stock /7 /d");

        let stripped = strip_bypass_stock_flag(&out[..n - 1]).expect("strip --bypass-stock");
        assert_eq!(from_u16(stripped), "/7 /d");

        // Case-insensitive flag detection
        let upper = to_u16("--BYPASS-STOCK /4");
        assert_eq!(from_u16(strip_bypass_stock_flag(&upper).unwrap()), "/4");

        // Non-matching args return None
        let normal = to_u16(r"C:\Windows\System32\taskmgr.exe /7");
        assert!(strip_bypass_stock_flag(&normal).is_none());

        // Embedded NUL rejected
        let nul_extra = [b'/' as u16, 0, b'7' as u16];
        assert!(build_bypass_stock_args(&nul_extra, &mut out).is_none());

        // Empty extra args produce bare --bypass-stock
        let n_empty = build_bypass_stock_args(&[], &mut out).expect("bare bypass args");
        assert_eq!(from_u16(&out[..n_empty]), "--bypass-stock");
        assert_eq!(from_u16(strip_bypass_stock_flag(&out[..n_empty - 1]).unwrap()), "");
    }

    #[test]
    fn regular_file_attrs_rejects_directories_reparse_points_and_invalid() {
        assert!(!is_regular_file_attrs(INVALID_FILE_ATTRIBUTES));
        assert!(!is_regular_file_attrs(FILE_ATTRIBUTE_DIRECTORY));
        assert!(!is_regular_file_attrs(FILE_ATTRIBUTE_REPARSE_POINT));
        assert!(!is_regular_file_attrs(0x0020 | FILE_ATTRIBUTE_REPARSE_POINT));
        assert!(is_regular_file_attrs(0x0020)); // FILE_ATTRIBUTE_ARCHIVE
        assert!(is_regular_file_attrs(0x0080)); // FILE_ATTRIBUTE_NORMAL
    }

    #[test]
    fn sibling_path_and_quoted_cmdline_reject_embedded_nul_and_trailing_backslash() {
        let mut path_buf = [0u16; PATH_CAP];
        let mut bad_self = to_u16(r"C:\Apps\MacDock\shim.exe");
        bad_self[5] = 0;
        assert!(build_sibling_mactaskmgr_path(&bad_self, &mut path_buf).is_none());

        let mut cmd_buf = [0u16; CMD_CAP];
        let trailing_bs = to_u16(r"C:\Program Files\MacDock\");
        assert!(build_quoted_cmdline(&trailing_bs, &[], &mut cmd_buf).is_none());
    }

    #[test]
    fn boundary_and_malformed_slices_never_panic() {
        // Empty and whitespace-only inputs
        assert_eq!(trim_leading_ws(&[]), &[]);
        assert_eq!(trim_leading_ws(&to_u16("   \t  ")), &[]);
        assert_eq!(split_first_token(&[]), (&[][..], &[][..]));
        assert_eq!(split_first_token(&to_u16("   \t ")), (&[][..], &[][..]));

        // Single opening quote / unclosed quoted token / empty quoted token
        let single_quote = to_u16("\"");
        assert_eq!(split_first_token(&single_quote), (&[][..], &[][..]));
        let unclosed = to_u16("\"C:\\Program Files\\taskmgr.exe");
        let (tok, rest) = split_first_token(&unclosed);
        assert_eq!(from_u16(tok), r"C:\Program Files\taskmgr.exe");
        assert!(rest.is_empty());

        // basename_u16 on empty, no separator, and trailing separator
        assert_eq!(basename_u16(&[]), &[]);
        assert_eq!(from_u16(basename_u16(&to_u16("taskmgr.exe"))), "taskmgr.exe");
        assert_eq!(basename_u16(&to_u16("C:\\Windows\\")), &[]);
        assert_eq!(basename_u16(&to_u16("/")), &[]);

        // ends_with_ascii_ci when suffix is longer than slice or empty
        assert!(!ends_with_ascii_ci(&[], b"taskmgr.exe"));
        assert!(!ends_with_ascii_ci(&to_u16("ab"), b"abc"));
        assert!(ends_with_ascii_ci(&[], b""));

        // push_u16s / push_ascii exact capacity, off-by-one overflow, and usize::MAX overflow
        let mut exact = [0u16; 4]; // room for 3 units + NUL
        assert_eq!(push_ascii(&mut exact, 0, b"abc"), Some(3));
        assert_eq!(push_ascii(&mut exact, 0, b"abcd"), None); // no room for NUL
        assert_eq!(push_ascii(&mut exact, usize::MAX, b"a"), None);
        assert_eq!(push_u16s(&mut exact, 0, &[1, 2, 3]), Some(3));
        assert_eq!(push_u16s(&mut exact, 0, &[1, 2, 3, 4]), None);
        assert_eq!(push_u16s(&mut exact, usize::MAX, &[1]), None);
        assert_eq!(push_ascii(&mut [], 0, b""), None);

        // build_bypass_stock_args exact-fit vs off-by-one buffer
        let exact_len = BYPASS_STOCK_FLAG.len() + 1; // flag + NUL
        let mut exact_buf = vec![0u16; exact_len];
        assert_eq!(build_bypass_stock_args(&[], &mut exact_buf), Some(exact_len));
        let mut short_buf = vec![0u16; exact_len - 1];
        assert!(build_bypass_stock_args(&[], &mut short_buf).is_none());

        // build_sibling_mactaskmgr_path with no separator or tiny output buffer
        let mut tiny = [0u16; 4];
        assert!(build_sibling_mactaskmgr_path(&to_u16("shim.exe"), &mut tiny).is_none());
        assert!(build_sibling_mactaskmgr_path(&to_u16(r"C:\MacDock\shim.exe"), &mut tiny).is_none());

        // build_stock_taskmgr_path with trailing slash already present and tiny buffer
        let mut stock_out = [0u16; PATH_CAP];
        let s = build_stock_taskmgr_path(&to_u16(r"C:\Windows\System32\"), &mut stock_out).unwrap();
        assert_eq!(from_u16(s), r"C:\Windows\System32\taskmgr.exe");
        assert!(build_stock_taskmgr_path(&to_u16(r"C:\Windows\System32"), &mut tiny).is_none());
    }

    #[test]
    fn dll_hardening_constants_and_shell_execute_status_check() {
        assert_eq!(LOAD_LIBRARY_SEARCH_SYSTEM32, 0x0000_0800);
        assert_eq!(EMPTY_W, [0u16]);

        assert!(!shell_execute_succeeded(isize::MIN));
        assert!(!shell_execute_succeeded(-1));
        assert!(!shell_execute_succeeded(0));
        assert!(!shell_execute_succeeded(2));
        assert!(!shell_execute_succeeded(5));
        assert!(!shell_execute_succeeded(31));
        assert!(!shell_execute_succeeded(32));
        assert!(shell_execute_succeeded(33));
        assert!(shell_execute_succeeded(isize::MAX));
    }

    #[test]
    fn system_dir_working_directory_uses_valid_sysdir_and_falls_back_safely() {
        let mut out = [0u16; PATH_CAP];
        let custom = to_u16(r"D:\WinOS\System32");
        let built = build_system_dir_path(&custom, &mut out).expect("custom sysdir");
        assert_eq!(from_u16(built), r"D:\WinOS\System32");
        assert_eq!(out[built.len()], 0);

        // Empty or NUL-tainted input falls back cleanly to C:\Windows\System32
        let mut fb = [0u16; PATH_CAP];
        let fb_empty = build_system_dir_path(&[], &mut fb).expect("fallback empty");
        assert_eq!(from_u16(fb_empty), r"C:\Windows\System32");
        assert_eq!(fb[fb_empty.len()], 0);

        let mut tainted = to_u16(r"C:\Windows\System32");
        tainted[3] = 0;
        let fb_nul = build_system_dir_path(&tainted, &mut fb).expect("fallback nul");
        assert_eq!(from_u16(fb_nul), r"C:\Windows\System32");

        // Tiny buffer fails safely without panic
        let mut tiny = [0u16; 4];
        assert!(build_system_dir_path(&[], &mut tiny).is_none());
    }
}
