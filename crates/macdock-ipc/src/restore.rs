//! Write-ahead transactional registry snapshot (`restore_manifest.json`) for atomic L2 rollback
//! (supports HKCU/HKLM and dual 64-bit / WOW6432Node views for Explorer & Task Manager takeover).

use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    CloseHandle, ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, HANDLE, INVALID_HANDLE_VALUE,
    WAIT_ABANDONED, WAIT_EVENT, WAIT_OBJECT_0,
};
use windows::Win32::Security::{
    GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, GetFileInformationByHandle, GetFinalPathNameByHandleW, GetFullPathNameW,
    GetLongPathNameW, BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAGS_AND_ATTRIBUTES, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_NAME_NORMALIZED, FILE_SHARE_DELETE, FILE_SHARE_READ,
    FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY,
    HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_SET_VALUE, KEY_WOW64_32KEY, KEY_WOW64_64KEY,
    REG_DWORD, REG_EXPAND_SZ, REG_OPTION_NON_VOLATILE, REG_SAM_FLAGS, REG_SZ, REG_VALUE_TYPE,
};
use windows::Win32::System::Threading::{
    CreateMutexW, GetCurrentProcess, OpenProcessToken, ReleaseMutex, WaitForSingleObject,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RegRoot {
    Hkcu,
    Hklm,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RegView {
    Native64,
    Wow6432,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RegValue {
    Absent,
    Sz(String),
    ExpandSz(String),
    Dword(u32),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RegEntrySnapshot {
    pub(crate) tag: String,
    pub(crate) root: RegRoot,
    pub(crate) view: RegView,
    pub(crate) subkey: String,
    pub(crate) value_name: String,
    pub(crate) previous: RegValue,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RestoreManifest {
    pub(crate) entries: Vec<RegEntrySnapshot>,
}

/// Hard upper bound on `restore_manifest.json` size (256 KiB) to prevent OOM DoS during rollback.
pub(crate) const MAX_MANIFEST_BYTES: usize = 256 * 1024;
/// Hard upper bound on parsed entries in `restore_manifest.json` to bound rollback CPU/memory.
pub(crate) const MAX_MANIFEST_ENTRIES: usize = 256;

pub(crate) fn wide_z(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn hkey_of(root: RegRoot) -> HKEY {
    match root {
        RegRoot::Hkcu => HKEY_CURRENT_USER,
        RegRoot::Hklm => HKEY_LOCAL_MACHINE,
    }
}

fn view_flags(view: RegView) -> REG_SAM_FLAGS {
    match view {
        RegView::Native64 => KEY_WOW64_64KEY,
        RegView::Wow6432 => KEY_WOW64_32KEY,
    }
}

pub(crate) fn read_reg_value(root: RegRoot, view: RegView, subkey: &str, value_name: &str) -> RegValue {
    let wkey = wide_z(subkey);
    let wval = wide_z(value_name);
    unsafe {
        let mut hk = HKEY::default();
        if RegOpenKeyExW(
            hkey_of(root),
            PCWSTR(wkey.as_ptr()),
            0,
            KEY_READ | view_flags(view),
            &mut hk,
        )
        .is_err()
        {
            return RegValue::Absent;
        }
        let mut typ = REG_VALUE_TYPE(0);
        let mut len = 0u32;
        let query_sz = RegQueryValueExW(
            hk,
            PCWSTR(wval.as_ptr()),
            None,
            Some(&mut typ),
            None,
            Some(&mut len),
        );
        if query_sz.is_err() {
            let _ = RegCloseKey(hk);
            return RegValue::Absent;
        }
        if len == 0 {
            let _ = RegCloseKey(hk);
            return match typ {
                REG_SZ => RegValue::Sz(String::new()),
                REG_EXPAND_SZ => RegValue::ExpandSz(String::new()),
                _ => RegValue::Absent,
            };
        }
        let mut buf = vec![0u8; len as usize];
        let ok = RegQueryValueExW(
            hk,
            PCWSTR(wval.as_ptr()),
            None,
            Some(&mut typ),
            Some(buf.as_mut_ptr()),
            Some(&mut len),
        )
        .is_ok();
        let _ = RegCloseKey(hk);
        if !ok {
            return RegValue::Absent;
        }
        let actual = &buf[..(len as usize).min(buf.len())];
        match typ {
            REG_DWORD if actual.len() >= 4 => {
                RegValue::Dword(u32::from_le_bytes([actual[0], actual[1], actual[2], actual[3]]))
            }
            REG_SZ | REG_EXPAND_SZ => {
                let u16s: Vec<u16> = actual
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|&c| u16::from_le_bytes(c))
                    .collect();
                let n = u16s.iter().position(|&c| c == 0).unwrap_or(u16s.len());
                let s = String::from_utf16_lossy(&u16s[..n]);
                if typ == REG_EXPAND_SZ {
                    RegValue::ExpandSz(s)
                } else {
                    RegValue::Sz(s)
                }
            }
            _ => RegValue::Absent,
        }
    }
}

pub(crate) fn write_reg_value(root: RegRoot, view: RegView, subkey: &str, value_name: &str, val: &RegValue) -> bool {
    let wkey = wide_z(subkey);
    let wval = wide_z(value_name);
    unsafe {
        let mut hk = HKEY::default();
        match val {
            RegValue::Absent => {
                if matches!(read_reg_value(root, view, subkey, value_name), RegValue::Absent) {
                    return true;
                }
                let open_err = RegOpenKeyExW(
                    hkey_of(root),
                    PCWSTR(wkey.as_ptr()),
                    0,
                    KEY_SET_VALUE | view_flags(view),
                    &mut hk,
                );
                if open_err == ERROR_FILE_NOT_FOUND {
                    return true;
                }
                if open_err != ERROR_SUCCESS {
                    return false;
                }
                let del_err = RegDeleteValueW(hk, PCWSTR(wval.as_ptr()));
                let _ = RegCloseKey(hk);
                del_err == ERROR_SUCCESS || del_err == ERROR_FILE_NOT_FOUND
            }
            RegValue::Dword(d) => {
                if RegCreateKeyExW(
                    hkey_of(root),
                    PCWSTR(wkey.as_ptr()),
                    0,
                    None,
                    REG_OPTION_NON_VOLATILE,
                    KEY_SET_VALUE | view_flags(view),
                    None,
                    &mut hk,
                    None,
                )
                .is_err()
                {
                    return false;
                }
                let bytes = d.to_le_bytes();
                let ok = RegSetValueExW(hk, PCWSTR(wval.as_ptr()), 0, REG_DWORD, Some(&bytes)).is_ok();
                let _ = RegCloseKey(hk);
                ok
            }
            RegValue::Sz(s) | RegValue::ExpandSz(s) => {
                if RegCreateKeyExW(
                    hkey_of(root),
                    PCWSTR(wkey.as_ptr()),
                    0,
                    None,
                    REG_OPTION_NON_VOLATILE,
                    KEY_SET_VALUE | view_flags(view),
                    None,
                    &mut hk,
                    None,
                )
                .is_err()
                {
                    return false;
                }
                let wide = wide_z(s);
                let bytes = std::slice::from_raw_parts(wide.as_ptr() as *const u8, wide.len() * 2);
                let rtype = if matches!(val, RegValue::ExpandSz(_)) {
                    REG_EXPAND_SZ
                } else {
                    REG_SZ
                };
                let ok = RegSetValueExW(hk, PCWSTR(wval.as_ptr()), 0, rtype, Some(bytes)).is_ok();
                let _ = RegCloseKey(hk);
                ok
            }
        }
    }
}

/// Reject NTFS symlinks/junctions (`FILE_ATTRIBUTE_REPARSE_POINT`) to prevent symlink overwrite attacks.
pub(crate) fn is_reparse_point(path: &Path) -> bool {
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
    fs::symlink_metadata(path)
        .map(|m| (m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0)
        .unwrap_or(false)
}

/// Returns `true` if `path` or any of its existing non-root ancestor directories is an NTFS
/// symlink or junction (`FILE_ATTRIBUTE_REPARSE_POINT`).
pub(crate) fn has_reparse_point_in_chain(path: &Path) -> bool {
    for anc in path.ancestors() {
        if anc.parent().is_none() || anc.as_os_str().is_empty() {
            break;
        }
        if is_reparse_point(anc) {
            return true;
        }
    }
    false
}

/// Bounded wait timeout (ms) when acquiring an inter-process `FileLock` Win32 Named Mutex.
const FILE_LOCK_WAIT_TIMEOUT_MS: u32 = 5_000;

/// Returns `true` iff `WaitForSingleObject` granted ownership of the mutex (either normally via
/// `WAIT_OBJECT_0` or by recovering a crashed owner's abandoned mutex via `WAIT_ABANDONED`).
#[inline]
fn mutex_wait_acquired(wait: WAIT_EVENT) -> bool {
    wait == WAIT_OBJECT_0 || wait == WAIT_ABANDONED
}

/// Deterministic FNV-1a 64-bit hash used to map a normalized file path to a Win32 Named Mutex name.
/// Normalizes `.`, `..`, and 8.3 short path segments via `expand_expected_long_path` so two
/// processes referencing the same file via short vs. long paths always contend on the same mutex.
fn fnv1a_path_hash(path: &Path) -> u64 {
    let raw = path.to_string_lossy();
    let norm = expand_expected_long_path(path)
        .or_else(|| normalize_final_path_str(&raw))
        .unwrap_or_else(|| raw.replace('/', "\\").to_ascii_lowercase());
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in norm.bytes() {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

/// Crash-safe, zero-disk-artifact inter-process lock backed by a session-local Win32 Named Mutex.
/// Automatically recovers from `WAIT_ABANDONED` if a prior owner was terminated via `TerminateProcess`.
pub(crate) struct FileLock {
    handle: HANDLE,
    acquired: bool,
}

impl FileLock {
    pub(crate) fn acquire(path: &Path) -> Self {
        let name = format!("Local\\MacDock.FileLock.{:016x}", fnv1a_path_hash(path));
        let wname = wide_z(&name);
        unsafe {
            let Ok(handle) = CreateMutexW(None, false, PCWSTR(wname.as_ptr())) else {
                return Self {
                    handle: HANDLE::default(),
                    acquired: false,
                };
            };
            if handle.0.is_null() || handle == INVALID_HANDLE_VALUE {
                return Self {
                    handle: HANDLE::default(),
                    acquired: false,
                };
            }
            let wait = WaitForSingleObject(handle, FILE_LOCK_WAIT_TIMEOUT_MS);
            let acquired = mutex_wait_acquired(wait);
            Self { handle, acquired }
        }
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        unsafe {
            if !self.handle.0.is_null() && self.handle != INVALID_HANDLE_VALUE {
                if self.acquired {
                    let _ = ReleaseMutex(self.handle);
                }
                let _ = CloseHandle(self.handle);
                self.handle = HANDLE::default();
            }
        }
    }
}

/// Normalize a Win32 path string for final-path comparison, stripping `\\?\` and rejecting UNC paths.
fn normalize_final_path_str(raw: &str) -> Option<String> {
    let replaced = raw.replace('/', "\\");
    let lower = replaced.to_ascii_lowercase();
    if lower.starts_with(r"\\?\unc\") {
        return None;
    }
    let stripped = if let Some(rest) = lower.strip_prefix(r"\\?\") {
        rest
    } else if lower.starts_with(r"\\") {
        return None;
    } else {
        lower.as_str()
    };
    let trimmed = stripped.trim_end_matches('\\');
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.to_string())
}

/// Resolve `.`/`..` and 8.3 short names (e.g. `RUNNER~1`) on `path` via `GetFullPathNameW` +
/// `GetLongPathNameW` so comparing against `GetFinalPathNameByHandleW` never false-positives on
/// short temp paths while still catching any symlink/junction redirection.
fn expand_expected_long_path(path: &Path) -> Option<String> {
    let wpath = wide_z(&path.to_string_lossy());
    unsafe {
        let full_len = GetFullPathNameW(PCWSTR(wpath.as_ptr()), None, None);
        if full_len == 0 {
            return normalize_final_path_str(&path.to_string_lossy());
        }
        let mut full_buf = vec![0u16; full_len as usize + 1];
        let written = GetFullPathNameW(PCWSTR(wpath.as_ptr()), Some(&mut full_buf), None) as usize;
        if written == 0 || written >= full_buf.len() {
            return normalize_final_path_str(&path.to_string_lossy());
        }
        full_buf[written] = 0;

        let long_len = GetLongPathNameW(PCWSTR(full_buf.as_ptr()), None);
        if long_len > 0 {
            let mut long_buf = vec![0u16; long_len as usize + 1];
            let lw = GetLongPathNameW(PCWSTR(full_buf.as_ptr()), Some(&mut long_buf)) as usize;
            if lw > 0 && lw < long_buf.len() {
                let s = String::from_utf16_lossy(&long_buf[..lw]);
                return normalize_final_path_str(&s);
            }
        }
        let s = String::from_utf16_lossy(&full_buf[..written]);
        normalize_final_path_str(&s)
    }
}

/// Verify an already-opened Win32 handle is NOT a reparse point, matches `expect_dir`, and whose
/// kernel-resolved `GetFinalPathNameByHandleW` path matches `expected` (defeating TOCTOU junction swaps).
fn verify_handle_no_reparse_and_final_path(
    handle: HANDLE,
    expected: &Path,
    expect_dir: bool,
) -> std::io::Result<()> {
    unsafe {
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        GetFileInformationByHandle(handle, &mut info).map_err(|e| {
            std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("GetFileInformationByHandle failed: {e}"),
            )
        })?;
        if (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "handle refers to a symlink/reparse point",
            ));
        }
        let is_dir = (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) != 0;
        if is_dir != expect_dir {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "handle file type mismatch",
            ));
        }
        let needed = GetFinalPathNameByHandleW(handle, &mut [], FILE_NAME_NORMALIZED);
        if needed == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "GetFinalPathNameByHandleW failed",
            ));
        }
        let mut buf = vec![0u16; needed as usize + 1];
        let written = GetFinalPathNameByHandleW(handle, &mut buf, FILE_NAME_NORMALIZED) as usize;
        if written == 0 || written >= buf.len() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "GetFinalPathNameByHandleW returned invalid length",
            ));
        }
        let final_str = String::from_utf16_lossy(&buf[..written]);
        let Some(final_norm) = normalize_final_path_str(&final_str) else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "final handle path resolved to forbidden UNC/device target",
            ));
        };
        let Some(expected_norm) = expand_expected_long_path(expected) else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "expected path is invalid for final-path verification",
            ));
        };
        if final_norm != expected_norm {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!(
                    "final handle path mismatch (possible symlink/junction redirection): expected {expected_norm}, got {final_norm}"
                ),
            ));
        }
    }
    Ok(())
}

/// RAII handle that pins a directory open and verifies it is not a reparse point or redirected.
struct PinnedDirHandle(HANDLE);

impl Drop for PinnedDirHandle {
    fn drop(&mut self) {
        if !self.0.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            unsafe {
                let _ = CloseHandle(self.0);
            }
            self.0 = HANDLE::default();
        }
    }
}

fn pin_dir_no_reparse(dir: &Path) -> std::io::Result<PinnedDirHandle> {
    let wdir = wide_z(&dir.to_string_lossy());
    let handle = unsafe {
        CreateFileW(
            PCWSTR(wdir.as_ptr()),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAGS_AND_ATTRIBUTES(
                FILE_FLAG_BACKUP_SEMANTICS.0 | FILE_FLAG_OPEN_REPARSE_POINT.0,
            ),
            None,
        )
    }
    .map_err(|e| {
        std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!("failed to pin directory {}: {e}", dir.display()),
        )
    })?;
    let pinned = PinnedDirHandle(handle);
    verify_handle_no_reparse_and_final_path(pinned.0, dir, true)?;
    Ok(pinned)
}

fn is_process_elevated() -> bool {
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let mut elevation = TOKEN_ELEVATION::default();
        let mut ret_len = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            Some(&mut elevation as *mut _ as *mut _),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret_len,
        )
        .is_ok();
        let _ = CloseHandle(token);
        ok && elevation.TokenIsElevated != 0
    }
}

/// Read a UTF-8 state file up to `max_bytes` while rejecting NTFS reparse points / TOCTOU
/// junction swaps via `FILE_FLAG_OPEN_REPARSE_POINT` + `GetFinalPathNameByHandleW`.
pub(crate) fn read_file_no_reparse(path: &Path, max_bytes: usize) -> std::io::Result<String> {
    if has_reparse_point_in_chain(path) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "refusing to read symlink/reparse point file or directory",
        ));
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(path)?;
    verify_handle_no_reparse_and_final_path(HANDLE(file.as_raw_handle() as _), path, false)?;
    let mut bytes = Vec::new();
    file.take(max_bytes as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > max_bytes {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "state file exceeds maximum allowed size",
        ));
    }
    String::from_utf8(bytes)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

/// Write `bytes` atomically to `path` using a unique `create_new` temp file in the same directory,
/// pinning the parent directory handle and verifying final handle paths via
/// `GetFinalPathNameByHandleW` to reject reparse points and TOCTOU junction swaps.
pub(crate) fn write_file_atomic_no_reparse(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

    if has_reparse_point_in_chain(path) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "refusing to overwrite symlink/reparse point file or directory",
        ));
    }

    let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
    let _pinned_parent = if let Some(p) = parent {
        fs::create_dir_all(p)?;
        if has_reparse_point_in_chain(p) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "refusing to write file into reparse point directory",
            ));
        }
        Some(pin_dir_no_reparse(p)?)
    } else {
        None
    };

    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let base_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("manifest.json");
    let tmp_name = format!(".{base_name}.{}.{seq}.{nanos}.tmp", std::process::id());
    let tmp = match parent {
        Some(p) => p.join(tmp_name),
        None => PathBuf::from(tmp_name),
    };

    if is_reparse_point(&tmp) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "refusing to write temp file to reparse point",
        ));
    }

    let write_res = (|| -> std::io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
            .open(&tmp)?;
        let raw_h = HANDLE(file.as_raw_handle() as _);
        verify_handle_no_reparse_and_final_path(raw_h, &tmp, false)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }

    if has_reparse_point_in_chain(path) {
        let _ = fs::remove_file(&tmp);
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "refusing to overwrite symlink/reparse point file or directory",
        ));
    }

    // Retry briefly on transient Windows sharing/AV-scanner locks during atomic replace.
    let mut last_err = None;
    for attempt in 0..5 {
        match fs::rename(&tmp, path) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied && attempt < 4 => {
                last_err = Some(e);
                std::thread::sleep(Duration::from_millis(25 * (attempt as u64 + 1)));
            }
            Err(e) => {
                last_err = Some(e);
                break;
            }
        }
    }
    let _ = fs::remove_file(&tmp);
    Err(last_err.unwrap_or_else(|| std::io::Error::other("atomic rename failed")))
}

/// Strict allowlist of registry targets that `RestoreManifest::replay_rollback` is allowed to mutate.
/// Prevents an unprivileged attacker tampering with `restore_manifest.json` from writing arbitrary
/// HKLM/HKCU keys when `--restore` runs elevated.
pub(crate) fn is_allowed_restore_target(root: RegRoot, subkey: &str, value_name: &str) -> bool {
    match root {
        RegRoot::Hklm => {
            subkey.eq_ignore_ascii_case(
                r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\Image File Execution Options\taskmgr.exe",
            ) && value_name.eq_ignore_ascii_case("Debugger")
        }
        RegRoot::Hkcu => {
            let is_explorer_l2_subkey = subkey
                .eq_ignore_ascii_case(r"Software\Classes\Directory\shell\open\command")
                || subkey.eq_ignore_ascii_case(r"Software\Classes\Drive\shell\open\command")
                || subkey.eq_ignore_ascii_case(
                    r"Software\Classes\CLSID\{645FF040-5081-101B-9F08-00AA002F954E}\shell\open\command",
                );
            is_explorer_l2_subkey
                && (value_name.is_empty() || value_name.eq_ignore_ascii_case("DelegateExecute"))
        }
    }
}

/// Validates a strict braced COM CLSID GUID `{XXXXXXXX-XXXX-XXXX-XXXX-XXXXXXXXXXXX}`.
pub(crate) fn is_valid_braced_guid(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 38 || b[0] != b'{' || b[37] != b'}' {
        return false;
    }
    for (i, &ch) in b[1..37].iter().enumerate() {
        if matches!(i, 8 | 13 | 18 | 23) {
            if ch != b'-' {
                return false;
            }
        } else if !ch.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

/// Sanitizes a `DelegateExecute` registry value read from `restore_manifest.json`.
/// Accepts only `Absent` or a valid braced COM CLSID GUID (`RegValue::Sz`).
/// Rejects empty strings, `REG_EXPAND_SZ`, `REG_DWORD`, or arbitrary text by clearing to `Absent`.
pub(crate) fn sanitize_delegate_execute_value(val: &RegValue) -> RegValue {
    match val {
        RegValue::Absent => RegValue::Absent,
        RegValue::Sz(s) if is_valid_braced_guid(s) => RegValue::Sz(s.clone()),
        _ => RegValue::Absent,
    }
}

const FORBIDDEN_COMMAND_INTERPRETERS: &[&str] = &[
    "cmd.exe",
    "powershell.exe",
    "pwsh.exe",
    "wscript.exe",
    "cscript.exe",
    "mshta.exe",
    "rundll32.exe",
    "regsvr32.exe",
    "certutil.exe",
    "bitsadmin.exe",
    "msiexec.exe",
    "schtasks.exe",
    "reg.exe",
    "sc.exe",
    "net.exe",
    "wmic.exe",
    "conhost.exe",
    "bash.exe",
    "wsl.exe",
    "forfiles.exe",
    "pcalua.exe",
    "macexplorer.exe",
];

fn has_forbidden_command_chars(s: &str) -> bool {
    s.chars().any(|c| {
        c.is_control() || matches!(c, '&' | '|' | ';' | '<' | '>' | '^' | '`' | '$')
    })
}

fn has_disallowed_percent_expansion(s: &str) -> bool {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 1 >= bytes.len() {
                return true;
            }
            let next = bytes[i + 1];
            // Allow standard Windows Shell command placeholders (%1, %I, %L, %V, %W, %*, %S, %D, %H).
            if matches!(
                next,
                b'0'..=b'9' | b'*' | b'I' | b'i' | b'L' | b'l' | b'V' | b'v' | b'W' | b'w' | b'S' | b's' | b'D' | b'd' | b'H' | b'h'
            ) {
                i += 2;
                continue;
            }
            return true;
        }
        i += 1;
    }
    false
}

fn split_command_executable(raw: &str) -> Option<(&str, &str)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(after_quote) = trimmed.strip_prefix('"') {
        let (exe, rest) = after_quote.split_once('"')?;
        if exe.is_empty() {
            return None;
        }
        if !rest.is_empty() && !rest.starts_with([' ', '\t']) {
            return None;
        }
        Some((exe, rest.trim()))
    } else {
        match trimmed.split_once([' ', '\t']) {
            Some((exe, rest)) => Some((exe, rest.trim())),
            None => Some((trimmed, "")),
        }
    }
}

/// Encodes a Windows Registry Editor Version 5.00 (`.reg`) text body as UTF-16LE with BOM
/// (`0xFF, 0xFE`) so `regedit.exe` and `reg.exe import` preserve non-ASCII / Chinese usernames
/// and paths losslessly without ANSI codepage garbling.
pub fn encode_reg_utf16le_bom(content: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(2 + content.len() * 2);
    out.extend_from_slice(&[0xFF, 0xFE]);
    for unit in content.encode_utf16() {
        out.extend_from_slice(&unit.to_le_bytes());
    }
    out
}

/// Escapes a string value for a Windows Registry Editor Version 5.00 `.reg` `REG_SZ` entry.
/// Escapes backslashes and double quotes and strips CR/LF/NUL to prevent `.reg` line injection.
pub(crate) fn format_reg_sz_escaped(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str(r"\\"),
            '"' => out.push_str(r#"\""#),
            '\r' | '\n' | '\0' => {}
            _ => out.push(ch),
        }
    }
    out.push('"');
    out
}

/// Formats a `REG_EXPAND_SZ` string as a Windows Registry Editor Version 5.00 `hex(2):` UTF-16LE
/// NUL-terminated byte sequence (pure ASCII for universal `regedit.exe` / `reg import` compatibility).
pub(crate) fn format_reg_expand_sz_hex(s: &str) -> String {
    let mut bytes = Vec::with_capacity((s.len() + 1) * 2);
    for unit in s.encode_utf16().chain(std::iter::once(0u16)) {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    let hex_bytes: Vec<String> = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!("hex(2):{}", hex_bytes.join(","))
}

/// Sanitizes an HKCU Explorer L2 `(default)` command value read from `restore_manifest.json`.
/// Rejects `REG_DWORD`, script/LOLBin interpreters, shell metacharacters, UNC paths, traversal,
/// arbitrary `%VAR%` expansions, and MacExplorer itself — clearing unsafe values to `RegValue::Absent`.
pub(crate) fn sanitize_explorer_command_value(val: &RegValue) -> RegValue {
    match val {
        RegValue::Absent => RegValue::Absent,
        RegValue::Dword(_) => RegValue::Absent,
        RegValue::ExpandSz(raw) => {
            if raw.is_empty() || has_forbidden_command_chars(raw) || raw.contains("..") {
                return RegValue::Absent;
            }
            let Some((exe, args)) = split_command_executable(raw) else {
                return RegValue::Absent;
            };
            if has_disallowed_percent_expansion(args) {
                return RegValue::Absent;
            }
            let exe_norm = exe.replace('/', "\\").to_ascii_lowercase();
            let is_stock_explorer =
                exe_norm == r"%systemroot%\explorer.exe" || exe_norm == r"%windir%\explorer.exe";
            if is_stock_explorer {
                return RegValue::ExpandSz(raw.clone());
            }
            // Also permit ACL-protected %ProgramFiles%\... and %ProgramFiles(x86)%\... .exe handlers
            // while still rejecting %TEMP%, %LOCALAPPDATA%, LOLBins, wildcards, and streams.
            let is_trusted_pf_root = exe_norm.starts_with(r"%programfiles%\")
                || exe_norm.starts_with(r"%programfiles(x86)%\");
            if !is_trusted_pf_root {
                return RegValue::Absent;
            }
            if exe
                .chars()
                .any(|c| matches!(c, '?' | '*' | '"' | ':'))
            {
                return RegValue::Absent;
            }
            // Reject any additional `%` after the leading trusted Program Files variable.
            let after_root = exe_norm
                .strip_prefix(r"%programfiles%\")
                .or_else(|| exe_norm.strip_prefix(r"%programfiles(x86)%\"))
                .unwrap_or_default();
            if after_root.is_empty() || after_root.contains('%') {
                return RegValue::Absent;
            }
            let base = after_root.rsplit('\\').next().unwrap_or_default();
            if !base.ends_with(".exe")
                || FORBIDDEN_COMMAND_INTERPRETERS
                    .iter()
                    .any(|&bad| base.eq_ignore_ascii_case(bad))
            {
                return RegValue::Absent;
            }
            RegValue::ExpandSz(raw.clone())
        }
        RegValue::Sz(raw) => {
            if raw.is_empty()
                || has_forbidden_command_chars(raw)
                || raw.contains("..")
                || has_disallowed_percent_expansion(raw)
            {
                return RegValue::Absent;
            }
            let Some((exe, _args)) = split_command_executable(raw) else {
                return RegValue::Absent;
            };
            if exe.starts_with(r"\\") || exe.starts_with("//") {
                return RegValue::Absent;
            }
            let bytes = exe.as_bytes();
            if bytes.len() < 7
                || !bytes[0].is_ascii_alphabetic()
                || bytes[1] != b':'
                || (bytes[2] != b'\\' && bytes[2] != b'/')
            {
                return RegValue::Absent;
            }
            if exe
                .chars()
                .enumerate()
                .any(|(idx, c)| matches!(c, '?' | '*' | '"') || (c == ':' && idx != 1))
            {
                return RegValue::Absent;
            }
            let base = exe.rsplit(['\\', '/']).next().unwrap_or_default();
            if !base.to_ascii_lowercase().ends_with(".exe") {
                return RegValue::Absent;
            }
            if FORBIDDEN_COMMAND_INTERPRETERS
                .iter()
                .any(|&bad| base.eq_ignore_ascii_case(bad))
            {
                return RegValue::Absent;
            }
            RegValue::Sz(raw.clone())
        }
    }
}

/// Strictly validates and sanitizes a `RestoreManifest` entry before replaying it to the registry.
/// Returns `None` if the entry targets a disallowed key OR attempts an unverified HKCU->admin
/// cross-privilege write while elevated.
pub(crate) fn sanitize_restore_entry_value(
    root: RegRoot,
    subkey: &str,
    value_name: &str,
    previous: &RegValue,
    is_elevated: bool,
) -> Option<RegValue> {
    if !is_allowed_restore_target(root, subkey, value_name) {
        return None;
    }
    match root {
        RegRoot::Hklm => Some(crate::ifeo::sanitize_ifeo_previous_value(previous)),
        RegRoot::Hkcu => {
            // Under elevated context, refuse to replay non-Absent HKCU command/CLSID values from a
            // user-writable restore_manifest.json into the elevated administrator's HKCU hive.
            if is_elevated && !matches!(previous, RegValue::Absent) {
                return None;
            }
            if value_name.eq_ignore_ascii_case("DelegateExecute") {
                Some(sanitize_delegate_execute_value(previous))
            } else {
                Some(sanitize_explorer_command_value(previous))
            }
        }
    }
}

impl RestoreManifest {
    pub fn manifest_path(data_dir: &Path) -> PathBuf {
        data_dir.join("restore_manifest.json")
    }

    pub(crate) fn parse_json(raw: &str) -> Self {
        let raw = raw
            .trim_start_matches('\u{feff}')
            .trim_matches(|c: char| c == '\0' || c.is_whitespace());
        let Ok(val) = serde_json::from_str::<serde_json::Value>(raw) else {
            return Self::default();
        };
        let mut entries = Vec::new();
        if let Some(arr) = val.get("entries").and_then(|v| v.as_array()) {
            for item in arr.iter().take(MAX_MANIFEST_ENTRIES) {
                let Some(tag) = item.get("tag").and_then(|v| v.as_str()) else { continue };
                let Some(root_s) = item.get("root").and_then(|v| v.as_str()) else { continue };
                let Some(view_s) = item.get("view").and_then(|v| v.as_str()) else { continue };
                let Some(subkey) = item.get("subkey").and_then(|v| v.as_str()) else { continue };
                let Some(value_name) = item.get("value_name").and_then(|v| v.as_str()) else { continue };
                let root = match root_s {
                    "HKCU" => RegRoot::Hkcu,
                    "HKLM" => RegRoot::Hklm,
                    _ => continue,
                };
                let view = match view_s {
                    "64" => RegView::Native64,
                    "32" => RegView::Wow6432,
                    _ => continue,
                };
                let previous = match item.get("prev_type").and_then(|v| v.as_str()).unwrap_or("absent") {
                    "sz" => RegValue::Sz(
                        item.get("prev_val").and_then(|v| v.as_str()).unwrap_or_default().to_string(),
                    ),
                    "expand_sz" => RegValue::ExpandSz(
                        item.get("prev_val").and_then(|v| v.as_str()).unwrap_or_default().to_string(),
                    ),
                    "dword" => {
                        let Some(v) = item
                            .get("prev_val")
                            .and_then(|v| v.as_u64())
                            .and_then(|n| u32::try_from(n).ok())
                        else {
                            continue;
                        };
                        RegValue::Dword(v)
                    }
                    _ => RegValue::Absent,
                };
                entries.push(RegEntrySnapshot {
                    tag: tag.to_string(),
                    root,
                    view,
                    subkey: subkey.to_string(),
                    value_name: value_name.to_string(),
                    previous,
                });
            }
        }
        Self { entries }
    }

    pub(crate) fn load(path: &Path) -> Self {
        let Ok(raw) = read_file_no_reparse(path, MAX_MANIFEST_BYTES) else {
            return Self::default();
        };
        Self::parse_json(&raw)
    }

    /// Persist atomically via unique `create_new` temp file + rename BEFORE mutating Windows registry.
    pub(crate) fn save_atomic(&self, path: &Path) -> std::io::Result<()> {
        let arr: Vec<serde_json::Value> = self
            .entries
            .iter()
            .map(|e| {
                let (pt, pv) = match &e.previous {
                    RegValue::Absent => ("absent", serde_json::Value::Null),
                    RegValue::Sz(s) => ("sz", serde_json::Value::String(s.clone())),
                    RegValue::ExpandSz(s) => ("expand_sz", serde_json::Value::String(s.clone())),
                    RegValue::Dword(d) => ("dword", serde_json::Value::Number((*d).into())),
                };
                serde_json::json!({
                    "tag": e.tag,
                    "root": match e.root { RegRoot::Hkcu => "HKCU", RegRoot::Hklm => "HKLM" },
                    "view": match e.view { RegView::Native64 => "64", RegView::Wow6432 => "32" },
                    "subkey": e.subkey,
                    "value_name": e.value_name,
                    "prev_type": pt,
                    "prev_val": pv,
                })
            })
            .collect();
        let doc = serde_json::json!({ "version": 1, "entries": arr });
        let body = serde_json::to_string_pretty(&doc)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        write_file_atomic_no_reparse(path, body.as_bytes())
    }

    /// Record original value only once per `(root, view, subkey, value_name)` so repeated toggles
    /// never overwrite the true pre-MacDock baseline.
    pub(crate) fn record_once(&mut self, snap: RegEntrySnapshot) {
        let exists = self.entries.iter().any(|e| {
            e.root == snap.root
                && e.view == snap.view
                && e.subkey.eq_ignore_ascii_case(&snap.subkey)
                && e.value_name.eq_ignore_ascii_case(&snap.value_name)
        });
        if !exists {
            self.entries.push(snap);
        }
    }

    /// Replay all entries matching `tag_filter` (or all entries if `None`) in reverse order.
    /// Retains any entry that failed (e.g. HKLM without elevation) so recovery can retry elevated.
    pub fn replay_rollback(&mut self, tag_filter: Option<&str>) -> (usize, usize) {
        let elevated = is_process_elevated();
        let mut restored = 0usize;
        let mut failed = 0usize;
        let mut remaining = Vec::new();
        for entry in self.entries.drain(..).rev() {
            let matches = tag_filter.map(|t| entry.tag == t).unwrap_or(true);
            if !matches {
                remaining.push(entry);
                continue;
            }
            let Some(safe_value) = sanitize_restore_entry_value(
                entry.root,
                &entry.subkey,
                &entry.value_name,
                &entry.previous,
                elevated,
            ) else {
                // Drop disallowed/tampered or cross-privilege entries rather than writing arbitrary keys.
                failed += 1;
                continue;
            };
            if write_reg_value(entry.root, entry.view, &entry.subkey, &entry.value_name, &safe_value) {
                restored += 1;
            } else {
                failed += 1;
                remaining.push(entry);
            }
        }
        remaining.reverse();
        self.entries = remaining;
        (restored, failed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restore_manifest_persists_and_deduplicates_originals() {
        let tmp = std::env::temp_dir().join(format!("macdock_restore_{}.json", std::process::id()));
        let _ = fs::remove_file(&tmp);

        let mut m = RestoreManifest::default();
        m.record_once(RegEntrySnapshot {
            tag: "taskmgr_ifeo".into(),
            root: RegRoot::Hklm,
            view: RegView::Native64,
            subkey: r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\Image File Execution Options\taskmgr.exe".into(),
            value_name: "Debugger".into(),
            previous: RegValue::Absent,
        });
        // Second call for same key must NOT clobber original Absent baseline
        m.record_once(RegEntrySnapshot {
            tag: "taskmgr_ifeo".into(),
            root: RegRoot::Hklm,
            view: RegView::Native64,
            subkey: r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\Image File Execution Options\taskmgr.exe".into(),
            value_name: "Debugger".into(),
            previous: RegValue::Sz("MacTaskMgr.exe".into()),
        });
        m.record_once(RegEntrySnapshot {
            tag: "explorer_dir".into(),
            root: RegRoot::Hkcu,
            view: RegView::Native64,
            subkey: r"Software\Classes\Directory\shell\open\command".into(),
            value_name: String::new(),
            previous: RegValue::ExpandSz(r"%SystemRoot%\Explorer.exe".into()),
        });

        m.save_atomic(&tmp).expect("atomic save");
        let loaded = RestoreManifest::load(&tmp);
        assert_eq!(loaded.entries.len(), 2);
        assert_eq!(loaded.entries[0].previous, RegValue::Absent);
        assert_eq!(
            loaded.entries[1].previous,
            RegValue::ExpandSz(r"%SystemRoot%\Explorer.exe".into())
        );

        let _ = fs::remove_file(&tmp);
    }

    #[test]
    fn restore_target_allowlist_blocks_arbitrary_hklm_and_hkcu_writes() {
        assert!(is_allowed_restore_target(
            RegRoot::Hklm,
            r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\Image File Execution Options\taskmgr.exe",
            "Debugger",
        ));
        assert!(is_allowed_restore_target(
            RegRoot::Hkcu,
            r"Software\Classes\Directory\shell\open\command",
            "",
        ));
        assert!(is_allowed_restore_target(
            RegRoot::Hkcu,
            r"Software\Classes\Directory\shell\open\command",
            "DelegateExecute",
        ));
        assert!(is_allowed_restore_target(
            RegRoot::Hkcu,
            r"Software\Classes\Drive\shell\open\command",
            "",
        ));
        assert!(is_allowed_restore_target(
            RegRoot::Hkcu,
            r"Software\Classes\Drive\shell\open\command",
            "delegateexecute",
        ));
        assert!(is_allowed_restore_target(
            RegRoot::Hkcu,
            r"Software\Classes\CLSID\{645FF040-5081-101B-9F08-00AA002F954E}\shell\open\command",
            "",
        ));
        assert!(is_allowed_restore_target(
            RegRoot::Hkcu,
            r"software\classes\clsid\{645ff040-5081-101b-9f08-00aa002f954e}\shell\open\command",
            "DelegateExecute",
        ));
        assert!(!is_allowed_restore_target(
            RegRoot::Hkcu,
            r"Software\Classes\CLSID\{645FF040-5081-101B-9F08-00AA002F954E}\shell\open\command",
            "UnexpectedValue",
        ));
        assert!(!is_allowed_restore_target(
            RegRoot::Hkcu,
            r"Software\Classes\CLSID\{20D04FE0-3AEA-1069-A2D8-08002B30309D}\shell\open\command",
            "",
        ));
        assert!(!is_allowed_restore_target(
            RegRoot::Hkcu,
            r"Software\Classes\CLSID\{20D04FE0-3AEA-1069-A2D8-08002B30309D}\shell\open\command",
            "DelegateExecute",
        ));
        assert!(!is_allowed_restore_target(
            RegRoot::Hklm,
            r"Software\Classes\CLSID\{645FF040-5081-101B-9F08-00AA002F954E}\shell\open\command",
            "",
        ));
        assert!(!is_allowed_restore_target(
            RegRoot::Hklm,
            r"Software\Classes\CLSID\{645FF040-5081-101B-9F08-00AA002F954E}\shell\open\command",
            "DelegateExecute",
        ));
        assert!(!is_allowed_restore_target(
            RegRoot::Hkcu,
            r"Software\Classes\Directory\shell\open\command",
            "UnexpectedValue",
        ));
        assert!(!is_allowed_restore_target(
            RegRoot::Hkcu,
            r"Software\Classes\Folder\shell\open\command",
            "DelegateExecute",
        ));
        assert!(!is_allowed_restore_target(
            RegRoot::Hklm,
            r"Software\Classes\Directory\shell\open\command",
            "DelegateExecute",
        ));
        assert!(!is_allowed_restore_target(
            RegRoot::Hklm,
            r"SOFTWARE\Microsoft\Windows NT\CurrentVersion\Winlogon",
            "Shell",
        ));
        assert!(!is_allowed_restore_target(
            RegRoot::Hkcu,
            r"Software\Classes\Folder\shell\open\command",
            "",
        ));
        assert!(!is_allowed_restore_target(
            RegRoot::Hklm,
            r"SOFTWARE\Microsoft\Windows\CurrentVersion\Run",
            "Evil",
        ));
    }

    #[test]
    fn save_atomic_uses_unique_temp_files_and_leaves_no_temp_artifacts() {
        let dir = std::env::temp_dir().join(format!(
            "macdock_restore_atomic_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        let manifest_path = RestoreManifest::manifest_path(&dir);

        let mut m = RestoreManifest::default();
        m.record_once(RegEntrySnapshot {
            tag: "taskmgr_ifeo".into(),
            root: RegRoot::Hklm,
            view: RegView::Native64,
            subkey: crate::ifeo::TASKMGR_IFEO_SUBKEY.into(),
            value_name: crate::ifeo::IFEO_DEBUGGER_VALUE.into(),
            previous: RegValue::Absent,
        });
        for _ in 0..5 {
            m.save_atomic(&manifest_path).expect("repeated atomic save");
        }

        let entries: Vec<String> = fs::read_dir(&dir)
            .expect("read dir")
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["restore_manifest.json"]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_strips_utf8_bom_saved_by_windows_editors() {
        let dir = std::env::temp_dir().join(format!(
            "macdock_restore_bom_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        let manifest_path = RestoreManifest::manifest_path(&dir);

        let mut m = RestoreManifest::default();
        m.record_once(RegEntrySnapshot {
            tag: "explorer_l2".into(),
            root: RegRoot::Hkcu,
            view: RegView::Native64,
            subkey: crate::explorer_l2::EXPLORER_DIR_COMMAND_SUBKEY.into(),
            value_name: "".into(),
            previous: RegValue::Sz(r#""C:\ThirdParty\FM.exe" "%1""#.into()),
        });
        m.save_atomic(&manifest_path).expect("save manifest");
        let body = fs::read_to_string(&manifest_path).expect("read manifest");
        fs::write(&manifest_path, format!("\u{feff}{body}")).expect("write bom manifest");

        let loaded = RestoreManifest::load(&manifest_path);
        assert_eq!(loaded, m);

        // Also recover cleanly when trailing NUL bytes exist (e.g. abrupt power loss)
        fs::write(&manifest_path, format!("\u{feff}{body}\0\0\0")).expect("write bom+nul manifest");
        assert_eq!(RestoreManifest::load(&manifest_path), m);

        // Corrupt JSON recovers safely to empty manifest without panicking
        fs::write(&manifest_path, "{{corrupt").expect("write corrupt manifest");
        assert!(RestoreManifest::load(&manifest_path).entries.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_lock_serializes_concurrent_manifest_updates_without_leaving_lock_files() {
        let dir = std::env::temp_dir().join(format!(
            "macdock_restore_lock_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        let manifest_path = RestoreManifest::manifest_path(&dir);

        let handles: Vec<_> = (0..4)
            .map(|i| {
                let p = manifest_path.clone();
                std::thread::spawn(move || {
                    let _guard = FileLock::acquire(&p);
                    let mut m = RestoreManifest::load(&p);
                    m.record_once(RegEntrySnapshot {
                        tag: format!("tag_{i}"),
                        root: RegRoot::Hkcu,
                        view: RegView::Native64,
                        subkey: format!(r"Software\Classes\Test{i}\shell\open\command"),
                        value_name: String::new(),
                        previous: RegValue::Absent,
                    });
                    m.save_atomic(&p).expect("locked save");
                })
            })
            .collect();
        for h in handles {
            h.join().expect("join worker");
        }

        let loaded = RestoreManifest::load(&manifest_path);
        assert_eq!(loaded.entries.len(), 4);
        let entries: Vec<String> = fs::read_dir(&dir)
            .expect("read dir")
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["restore_manifest.json"]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sanitize_restore_entry_blocks_command_injection_and_elevated_hkcu_writes() {
        let dir_key = r"Software\Classes\Directory\shell\open\command";

        // StuckRects3 is no longer allowlisted (REG_BINARY cannot be safely replayed by RegValue).
        assert!(!is_allowed_restore_target(
            RegRoot::Hkcu,
            r"Software\Microsoft\Windows\CurrentVersion\Explorer\StuckRects3",
            "Settings",
        ));

        // Unelevated: legitimate third-party file manager and stock %SystemRoot%\Explorer.exe allowed.
        let legit_fm = RegValue::Sz(r#""C:\Tools\Files.exe" "%1""#.into());
        assert_eq!(
            sanitize_restore_entry_value(RegRoot::Hkcu, dir_key, "", &legit_fm, false),
            Some(legit_fm.clone())
        );
        let stock_exp = RegValue::ExpandSz(r#"%SystemRoot%\Explorer.exe /idlist,%I,%L"#.into());
        assert_eq!(
            sanitize_restore_entry_value(RegRoot::Hkcu, dir_key, "", &stock_exp, false),
            Some(stock_exp.clone())
        );
        let valid_guid = RegValue::Sz("{11dbb47c-a525-400b-9e80-a54615a090c0}".into());
        assert_eq!(
            sanitize_restore_entry_value(RegRoot::Hkcu, dir_key, "DelegateExecute", &valid_guid, false),
            Some(valid_guid.clone())
        );

        // Unelevated: command injection, LOLBins, bad ExpandSz, Dword, and non-GUID DelegateExecute sanitized to Absent.
        for evil_cmd in [
            RegValue::Sz(r#"C:\Windows\System32\cmd.exe /c calc.exe"#.into()),
            RegValue::Sz(r#""C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe" -enc AAAA"#.into()),
            RegValue::Sz(r#"C:\Tools\FM.exe "%1" & calc.exe"#.into()),
            RegValue::Sz(r#"C:\Tools\FM.exe | evil.exe"#.into()),
            RegValue::Sz(r#"\\attacker\share\evil.exe "%1""#.into()),
            RegValue::Sz(r#"C:\Tools\..\Temp\evil.exe"#.into()),
            RegValue::Sz(r#"C:\Tools\evil.bat "%1""#.into()),
            RegValue::Sz(r#""C:\Program Files\MacDock\MacExplorer.exe" "%1""#.into()),
            RegValue::ExpandSz(r#"%TEMP%\evil.exe "%1""#.into()),
            RegValue::ExpandSz(r#"%SystemRoot%\Explorer.exe & calc.exe"#.into()),
            RegValue::Dword(42),
        ] {
            assert_eq!(
                sanitize_restore_entry_value(RegRoot::Hkcu, dir_key, "", &evil_cmd, false),
                Some(RegValue::Absent),
                "expected malicious command {evil_cmd:?} to be sanitized to Absent"
            );
        }

        for bad_delegate in [
            RegValue::Sz(String::new()),
            RegValue::Sz("not-a-guid".into()),
            RegValue::Sz("{ZZZZZZZZ-0000-0000-0000-000000000000}".into()),
            RegValue::ExpandSz("{11dbb47c-a525-400b-9e80-a54615a090c0}".into()),
            RegValue::Dword(1),
        ] {
            assert_eq!(
                sanitize_restore_entry_value(RegRoot::Hkcu, dir_key, "DelegateExecute", &bad_delegate, false),
                Some(RegValue::Absent),
                "expected invalid DelegateExecute {bad_delegate:?} to be sanitized to Absent"
            );
        }

        // Elevated: cross-privilege HKCU->admin writes of non-Absent values MUST be rejected (None).
        assert_eq!(
            sanitize_restore_entry_value(RegRoot::Hkcu, dir_key, "", &legit_fm, true),
            None
        );
        assert_eq!(
            sanitize_restore_entry_value(RegRoot::Hkcu, dir_key, "DelegateExecute", &valid_guid, true),
            None
        );
        assert_eq!(
            sanitize_restore_entry_value(RegRoot::Hkcu, dir_key, "", &RegValue::Absent, true),
            Some(RegValue::Absent)
        );
    }

    #[test]
    fn normalize_final_path_rejects_unc_and_normalizes_extended_prefix() {
        assert_eq!(
            normalize_final_path_str(r"\\?\C:\Program Files\MacDock\"),
            Some(r"c:\program files\macdock".to_string())
        );
        assert_eq!(
            normalize_final_path_str(r"C:/Program Files/MacDock"),
            Some(r"c:\program files\macdock".to_string())
        );
        assert_eq!(normalize_final_path_str(r"\\?\UNC\attacker\share\file"), None);
        assert_eq!(normalize_final_path_str(r"\\attacker\share\file"), None);
    }

    #[test]
    fn sanitize_explorer_expand_sz_allows_program_files_and_blocks_user_vars_and_lolbins() {
        let dir_key = r"Software\Classes\Directory\shell\open\command";
        let pf_fm = RegValue::ExpandSz(r#""%ProgramFiles%\Files.exe" "%1""#.into());
        assert_eq!(
            sanitize_restore_entry_value(RegRoot::Hkcu, dir_key, "", &pf_fm, false),
            Some(pf_fm)
        );
        let pf86_fm = RegValue::ExpandSz(r#""%ProgramFiles(x86)%\TotalCmd\TOTALCMD.EXE" "%1""#.into());
        assert_eq!(
            sanitize_restore_entry_value(RegRoot::Hkcu, dir_key, "", &pf86_fm, false),
            Some(pf86_fm)
        );
        for blocked in [
            RegValue::ExpandSz(r#""%ProgramFiles%\MacDock\MacExplorer.exe" "%1""#.into()),
            RegValue::ExpandSz(r#""%ProgramFiles%\cmd.exe" /c calc"#.into()),
            RegValue::ExpandSz(r#""%ProgramFiles%\%TEMP%\evil.exe" "%1""#.into()),
            RegValue::ExpandSz(r#""%LOCALAPPDATA%\Programs\evil.exe" "%1""#.into()),
            RegValue::ExpandSz(r#""%ProgramFiles%\Files.exe" "%TEMP%""#.into()),
        ] {
            assert_eq!(
                sanitize_restore_entry_value(RegRoot::Hkcu, dir_key, "", &blocked, false),
                Some(RegValue::Absent),
                "expected {blocked:?} to be sanitized to Absent"
            );
        }
    }

    #[test]
    fn reg_value_formatters_escape_sz_and_encode_expand_sz_utf16le() {
        assert_eq!(
            format_reg_sz_escaped(r#""C:\Tools\FM.exe" "%1""#),
            r#""\"C:\\Tools\\FM.exe\" \"%1\"""#
        );
        assert_eq!(format_reg_sz_escaped(""), r#""""#);
        assert_eq!(format_reg_expand_sz_hex("A"), "hex(2):41,00,00,00");

        // Chinese username path escaping & control-char stripping
        let cn_path = r#""C:\Users\张三\AppData\Local\Programs\MacDock\MacExplorer.exe" "%1""#;
        let escaped = format_reg_sz_escaped(cn_path);
        assert_eq!(
            escaped,
            r#""\"C:\\Users\\张三\\AppData\\Local\\Programs\\MacDock\\MacExplorer.exe\" \"%1\"""#
        );
        assert_eq!(
            format_reg_sz_escaped("line1\r\nline2\0"),
            r#""line1line2""#
        );

        // UTF-16LE with BOM roundtrip for Chinese paths
        let reg_body = format!(
            "Windows Registry Editor Version 5.00\r\n\r\n@={escaped}\r\n"
        );
        let encoded = encode_reg_utf16le_bom(&reg_body);
        assert!(encoded.starts_with(&[0xFF, 0xFE]));
        let u16s: Vec<u16> = encoded[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&c| u16::from_le_bytes(c))
            .collect();
        let decoded = String::from_utf16(&u16s).expect("valid UTF-16LE");
        assert_eq!(decoded, reg_body);
    }

    #[test]
    fn split_command_executable_handles_unicode_chinese_paths_without_slicing_panic() {
        assert_eq!(
            split_command_executable(r#"C:\Users\张三\Tools\工具.exe "%1""#),
            Some((r"C:\Users\张三\Tools\工具.exe", r#""%1""#))
        );
        assert_eq!(
            split_command_executable("C:\\Users\\张三\\FM.exe\t/open %1"),
            Some((r"C:\Users\张三\FM.exe", "/open %1"))
        );
        assert_eq!(
            split_command_executable(r#""C:\Users\张三\我的 工具\FM.exe" "%1""#),
            Some((r"C:\Users\张三\我的 工具\FM.exe", r#""%1""#))
        );
        assert_eq!(
            split_command_executable(r"C:\Users\张三\FM.exe"),
            Some((r"C:\Users\张三\FM.exe", ""))
        );
    }

    #[test]
    fn manifest_load_enforces_size_and_entry_count_dos_caps() {
        let dir = std::env::temp_dir().join(format!(
            "macdock_restore_caps_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        let manifest_path = RestoreManifest::manifest_path(&dir);

        // 1. Oversized file (> MAX_MANIFEST_BYTES) is rejected safely as empty manifest
        let giant = format!(
            "{{\"version\":1,\"entries\":[{{\"tag\":\"x\",\"root\":\"HKCU\",\"view\":\"64\",\"subkey\":\"k\",\"value_name\":\"\",\"prev_type\":\"sz\",\"prev_val\":\"{}\"}}]}}",
            "A".repeat(MAX_MANIFEST_BYTES + 1024)
        );
        assert!(giant.len() > MAX_MANIFEST_BYTES);
        fs::write(&manifest_path, giant.as_bytes()).expect("write oversized manifest");
        assert!(RestoreManifest::load(&manifest_path).entries.is_empty());

        // 2. Entry count > MAX_MANIFEST_ENTRIES is capped at MAX_MANIFEST_ENTRIES
        let many_entries: Vec<serde_json::Value> = (0..(MAX_MANIFEST_ENTRIES + 50))
            .map(|i| {
                serde_json::json!({
                    "tag": "explorer_l2",
                    "root": "HKCU",
                    "view": "64",
                    "subkey": format!(r"Software\Classes\Test{i}\shell\open\command"),
                    "value_name": "",
                    "prev_type": "absent",
                    "prev_val": null
                })
            })
            .collect();
        let doc = serde_json::json!({ "version": 1, "entries": many_entries });
        let parsed = RestoreManifest::parse_json(&doc.to_string());
        assert_eq!(parsed.entries.len(), MAX_MANIFEST_ENTRIES);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn file_lock_wait_predicate_handles_acquired_abandoned_timeout_and_failed() {
        use windows::Win32::Foundation::{WAIT_FAILED, WAIT_TIMEOUT};

        assert!(mutex_wait_acquired(WAIT_OBJECT_0));
        assert!(mutex_wait_acquired(WAIT_ABANDONED));
        assert!(!mutex_wait_acquired(WAIT_TIMEOUT));
        assert!(!mutex_wait_acquired(WAIT_FAILED));
    }

    #[test]
    fn fnv1a_path_hash_is_case_and_separator_invariant() {
        let a = Path::new(r"C:\ProgramData\MacDock\restore_manifest.json");
        let b = Path::new("c:/programdata/macdock/RESTORE_MANIFEST.JSON");
        let c = Path::new(r"C:\ProgramData\MacDock\boot_guard.json");
        assert_eq!(fnv1a_path_hash(a), fnv1a_path_hash(b));
        assert_ne!(fnv1a_path_hash(a), fnv1a_path_hash(c));
    }
}
