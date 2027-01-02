//! Pure-Rust Windows Recycle Bin engine for MacExplorer (zero COM hangs, strict safety):
//! - Binary `$I` metadata parser supporting both Vista/7/8 (v1) and Windows 10/11 (v2) formats
//! - Fast fixed-drive `$Recycle.Bin\<SID>\` enumeration pairing `$I<id>` with `$R<id>`
//! - Fast summary via `SHQueryRecycleBinW`
//! - Zero-data-loss restore with path traversal/UNC guards, missing parent recreation,
//!   and automatic non-colliding rename (`stem (2).ext`, `name (2)`)
//! - Symlink/junction-safe permanent deletion (`FILE_ATTRIBUTE_REPARSE_POINT` checked before any recursion)
//! - Silent empty via `SHEmptyRecycleBinW` (paired with MacExplorer's 3-second inline double-confirm)

use std::ffi::c_void;
use std::fs;
use std::os::windows::fs::MetadataExt;
use std::path::{Component, Path, PathBuf, Prefix};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{E_UNEXPECTED, FILETIME, HWND, SYSTEMTIME};
use windows::Win32::Storage::FileSystem::{
    FileTimeToLocalFileTime, FindFirstFileExW, FindNextFileW, FindExInfoBasic, FindExSearchNameMatch,
    GetDriveTypeW, GetFileAttributesW, GetLogicalDrives, MoveFileExW, FILE_ATTRIBUTE_DIRECTORY,
    FILE_ATTRIBUTE_REPARSE_POINT, FIND_FIRST_EX_LARGE_FETCH, INVALID_FILE_ATTRIBUTES, MOVEFILE_COPY_ALLOWED,
    MOVEFILE_WRITE_THROUGH, WIN32_FIND_DATAW,
};
use windows::Win32::System::Time::FileTimeToSystemTime;
use windows::Win32::UI::Shell::{
    FOLDERID_RecycleBinFolder, ILFree, SHChangeNotify, SHEmptyRecycleBinW, SHGetKnownFolderIDList,
    SHQueryRecycleBinW, KF_FLAG_DEFAULT, SHCNE_UPDATEDIR, SHCNE_UPDATEITEM, SHCNF_IDLIST, SHCNF_PATHW,
    SHERB_NOCONFIRMATION, SHERB_NOPROGRESSUI, SHERB_NOSOUND, SHQUERYRBINFO,
};

use crate::fs_engine::{
    cmp_ascii_ci, is_reserved_windows_device_name, is_unc_or_device_path, safe_remove_path, wide_z,
    win32_long_path_wide_z, FindHandleGuard,
};

/// Maximum accepted `$I` metadata file size (64 KiB) to guard against crafted/corrupt files.
pub const MAX_RECYCLE_I_BYTES: usize = 64 * 1024;
/// Windows Vista/7/8 `$I` v1 fixed record size: 24B header + 520B (260 UTF-16LE chars) path buffer.
const RECYCLE_V1_RECORD_BYTES: usize = 24 + 520;
/// 100-nanosecond ticks between Windows FILETIME epoch (1601-01-01) and Unix epoch (1970-01-01).
const WINDOWS_TO_UNIX_EPOCH_100NS: u64 = 116_444_736_000_000_000;
const TICKS_PER_SEC: u64 = 10_000_000;
const DRIVE_FIXED: u32 = 3;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedRecycleMeta {
    #[cfg(test)]
    pub version: u64,
    pub original_size: u64,
    pub deleted_filetime: u64,
    pub deleted_unix_secs: i64,
    pub deleted_str: String,
    pub original_path: PathBuf,
}

#[derive(Clone, Debug)]
pub struct RecycleEntry {
    pub i_path: PathBuf,
    pub r_path: PathBuf,
    pub original_path: PathBuf,
    pub original_name: String,
    pub original_dir: String,
    pub is_dir: bool,
    pub size: u64,
    pub deleted_filetime: u64,
    pub deleted_unix_secs: i64,
    pub deleted_str: String,
}

/// Convert a Windows FILETIME (100ns ticks since 1601-01-01 UTC) to Unix seconds.
pub fn filetime_to_unix_secs(ft: u64) -> i64 {
    if ft == 0 {
        return 0;
    }
    if ft >= WINDOWS_TO_UNIX_EPOCH_100NS {
        ((ft - WINDOWS_TO_UNIX_EPOCH_100NS) / TICKS_PER_SEC) as i64
    } else {
        -(((WINDOWS_TO_UNIX_EPOCH_100NS - ft).div_ceil(TICKS_PER_SEC)) as i64)
    }
}

/// Format a raw u64 Windows FILETIME into local `YYYY/MM/DD HH:MM` matching `fs_engine.rs`.
pub fn format_filetime_u64(raw: u64) -> String {
    if raw == 0 {
        return String::new();
    }
    let ft = FILETIME {
        dwLowDateTime: raw as u32,
        dwHighDateTime: (raw >> 32) as u32,
    };
    unsafe {
        let mut local_ft = FILETIME::default();
        if FileTimeToLocalFileTime(&ft, &mut local_ft).is_ok() {
            let mut st = SYSTEMTIME::default();
            if FileTimeToSystemTime(&local_ft, &mut st).is_ok() {
                return format!(
                    "{:04}/{:02}/{:02} {:02}:{:02}",
                    st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute
                );
            }
        }
    }
    String::new()
}

/// Parse a binary Windows Recycle Bin `$I` metadata file (supports both v1 and v2 formats).
/// Returns `None` cleanly on truncated, oversized (>64 KiB), or corrupt buffers without panicking.
pub fn parse_recycle_i_bytes(bytes: &[u8]) -> Option<ParsedRecycleMeta> {
    if bytes.len() < 24 || bytes.len() > MAX_RECYCLE_I_BYTES {
        return None;
    }

    let version = u64::from_le_bytes(bytes[0..8].try_into().ok()?);
    let raw_size = i64::from_le_bytes(bytes[8..16].try_into().ok()?);
    if raw_size < 0 {
        return None;
    }
    let original_size = raw_size as u64;
    let deleted_filetime = u64::from_le_bytes(bytes[16..24].try_into().ok()?);

    let units: Vec<u16> = match version {
        1 => {
            if bytes.len() < RECYCLE_V1_RECORD_BYTES {
                return None;
            }
            let path_bytes = &bytes[24..RECYCLE_V1_RECORD_BYTES];
            let mut out = Vec::with_capacity(260);
            for chunk in path_bytes.as_chunks::<2>().0 {
                let u = u16::from_le_bytes(*chunk);
                if u == 0 {
                    break;
                }
                out.push(u);
            }
            out
        }
        2 => {
            if bytes.len() < 28 {
                return None;
            }
            let path_char_len = u32::from_le_bytes(bytes[24..28].try_into().ok()?) as usize;
            if path_char_len == 0 {
                return None;
            }
            let path_byte_len = path_char_len.checked_mul(2)?;
            let path_end = 28usize.checked_add(path_byte_len)?;
            if path_end > bytes.len() {
                return None;
            }
            let path_bytes = &bytes[28..path_end];
            let mut out = Vec::with_capacity(path_char_len.min((MAX_RECYCLE_I_BYTES - 28) / 2));
            for chunk in path_bytes.as_chunks::<2>().0 {
                let u = u16::from_le_bytes(*chunk);
                if u == 0 {
                    break;
                }
                out.push(u);
            }
            out
        }
        _ => return None,
    };

    if units.is_empty() {
        return None;
    }
    let raw_path = String::from_utf16_lossy(&units);
    let trimmed = raw_path.trim_end_matches('\0');
    if trimmed.trim().is_empty() {
        return None;
    }

    let deleted_unix_secs = filetime_to_unix_secs(deleted_filetime);
    let deleted_str = format_filetime_u64(deleted_filetime);

    Some(ParsedRecycleMeta {
        #[cfg(test)]
        version,
        original_size,
        deleted_filetime,
        deleted_unix_secs,
        deleted_str,
        original_path: PathBuf::from(trimmed),
    })
}

/// Enumerate fixed local drive roots (`C:\`, `D:\`, ...) via `GetLogicalDrives` + `GetDriveTypeW`.
fn fixed_drive_roots() -> Vec<String> {
    let mask = unsafe { GetLogicalDrives() };
    let mut roots = Vec::new();
    for bit in 0..26u32 {
        if (mask & (1u32 << bit)) == 0 {
            continue;
        }
        let letter = (b'A' + bit as u8) as char;
        let root = format!("{letter}:\\");
        let wroot = wide_z(&root);
        let dtype = unsafe { GetDriveTypeW(PCWSTR(wroot.as_ptr())) };
        if dtype == DRIVE_FIXED {
            roots.push(root);
        }
    }
    roots
}

/// Enumerate all Recycle Bin items for the current user across fixed local drives.
/// Sorted by `deleted_unix_secs` descending by default.
pub fn enumerate_recycle_bin() -> Result<Vec<RecycleEntry>, String> {
    let sid = macdock_ipc::pipe::current_user_sid()
        .ok_or_else(|| "无法获取当前用户 SID，无法读取回收站".to_string())?;

    let mut entries = Vec::new();
    for root in fixed_drive_roots() {
        let bin_dir = PathBuf::from(&root).join("$Recycle.Bin").join(&sid);
        let pattern = format!("{}\\$I*", bin_dir.to_string_lossy());
        let wpat = win32_long_path_wide_z(&pattern);

        let mut data = WIN32_FIND_DATAW::default();
        let Ok(handle) = (unsafe {
            FindFirstFileExW(
                PCWSTR(wpat.as_ptr()),
                FindExInfoBasic,
                &mut data as *mut WIN32_FIND_DATAW as *mut c_void,
                FindExSearchNameMatch,
                None,
                FIND_FIRST_EX_LARGE_FETCH,
            )
        }) else {
            continue;
        };
        let _find_guard = FindHandleGuard(handle);

        loop {
            let name_len = data
                .cFileName
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(data.cFileName.len());
            let i_name = String::from_utf16_lossy(&data.cFileName[..name_len]);
            let is_i_dir = (data.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) != 0;
            let is_i_reparse = (data.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0;

            if !is_i_dir && !is_i_reparse {
                let suffix = i_name
                    .strip_prefix("$I")
                    .or_else(|| i_name.strip_prefix("$i"));
                if let Some(sfx) = suffix {
                    if !sfx.is_empty() {
                        let i_path = bin_dir.join(&i_name);
                        let r_path = bin_dir.join(format!("$R{sfx}"));
                        if let Ok(r_meta) = fs::symlink_metadata(&r_path) {
                            let i_file_size =
                                ((data.nFileSizeHigh as u64) << 32) | (data.nFileSizeLow as u64);
                            if i_file_size > 0 && i_file_size <= MAX_RECYCLE_I_BYTES as u64 {
                                if let Ok(bytes) = fs::read(&i_path) {
                                    if let Some(meta) = parse_recycle_i_bytes(&bytes) {
                                        let wr = win32_long_path_wide_z(&r_path.to_string_lossy());
                                        let r_attrs = unsafe { GetFileAttributesW(PCWSTR(wr.as_ptr())) };
                                        let is_dir = if r_attrs != INVALID_FILE_ATTRIBUTES {
                                            (r_attrs & FILE_ATTRIBUTE_DIRECTORY.0) != 0
                                        } else {
                                            r_meta.is_dir()
                                        };
                                        let size = if meta.original_size == 0 && !is_dir {
                                            r_meta.len()
                                        } else {
                                            meta.original_size
                                        };
                                        let original_name = meta
                                            .original_path
                                            .file_name()
                                            .map(|s| s.to_string_lossy().to_string())
                                            .filter(|s| !s.is_empty())
                                            .unwrap_or_else(|| {
                                                meta.original_path.to_string_lossy().to_string()
                                            });
                                        let original_dir = meta
                                            .original_path
                                            .parent()
                                            .map(|p| p.to_string_lossy().to_string())
                                            .unwrap_or_default();

                                        entries.push(RecycleEntry {
                                            i_path,
                                            r_path,
                                            original_path: meta.original_path,
                                            original_name,
                                            original_dir,
                                            is_dir,
                                            size,
                                            deleted_filetime: meta.deleted_filetime,
                                            deleted_unix_secs: meta.deleted_unix_secs,
                                            deleted_str: meta.deleted_str,
                                        });
                                    }
                                }
                            }
                        }
                    }
                }
            }

            if unsafe { FindNextFileW(handle, &mut data) }.is_err() {
                break;
            }
        }
    }

    entries.sort_by(|a, b| {
        b.deleted_unix_secs
            .cmp(&a.deleted_unix_secs)
            .then_with(|| b.deleted_filetime.cmp(&a.deleted_filetime))
            .then_with(|| cmp_ascii_ci(&a.original_name, &b.original_name))
    });

    Ok(entries)
}

/// Query Windows Recycle Bin summary `(item_count, total_bytes)` via `SHQueryRecycleBinW`.
pub fn query_recycle_bin_summary() -> (u64, u64) {
    let mut info = SHQUERYRBINFO {
        cbSize: std::mem::size_of::<SHQUERYRBINFO>() as u32,
        ..Default::default()
    };
    unsafe {
        if SHQueryRecycleBinW(PCWSTR::null(), &mut info).is_ok() {
            (
                info.i64NumItems.max(0) as u64,
                info.i64Size.max(0) as u64,
            )
        } else {
            (0, 0)
        }
    }
}

/// Place the suffix according to the incoming item, even if the existing item has another type.
fn resolve_non_colliding_path(target: &Path, incoming_is_dir: bool) -> PathBuf {
    if fs::symlink_metadata(target).is_err() {
        return target.to_path_buf();
    }

    let parent = target.parent().unwrap_or_else(|| Path::new(""));
    let file_name = target
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    if file_name.is_empty() {
        return target.to_path_buf();
    }

    let (stem, ext) = if incoming_is_dir {
        (file_name.as_str(), None)
    } else {
        match (
            target.file_stem().and_then(|s| s.to_str()),
            target.extension().and_then(|e| e.to_str()),
        ) {
            (Some(s), Some(e)) if !s.is_empty() && !e.is_empty() => (s, Some(e)),
            _ => (file_name.as_str(), None),
        }
    };

    for n in 2u32..=999_999 {
        let cand_name = match ext {
            Some(e) => format!("{stem} ({n}).{e}"),
            None => format!("{stem} ({n})"),
        };
        let cand = parent.join(cand_name);
        if fs::symlink_metadata(&cand).is_err() {
            return cand;
        }
    }

    parent.join(match ext {
        Some(e) => format!("{stem} (restored).{e}"),
        None => format!("{stem} (restored)"),
    })
}

fn validate_restore_target(path: &Path) -> Result<(), String> {
    if path.as_os_str().is_empty() {
        return Err("回收站元数据缺少原始路径".to_string());
    }
    let raw = path.to_string_lossy();
    if raw.chars().any(|c| c.is_control()) {
        return Err("已阻止包含非法控制字符的还原路径".to_string());
    }
    if is_unc_or_device_path(path) {
        return Err("已阻止还原到远程 UNC 或设备路径".to_string());
    }
    if raw.split(['/', '\\']).any(|seg| seg == ".." || seg == ".") {
        return Err("已阻止包含相对目录遍历 (. / ..) 的不安全还原路径".to_string());
    }
    let mut comps = path.components();
    match comps.next() {
        Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_)) => {}
        _ => return Err("已阻止还原到非本地盘符路径".to_string()),
    }
    if !matches!(comps.next(), Some(Component::RootDir)) {
        return Err("已阻止还原到非绝对路径".to_string());
    }
    for comp in comps {
        match comp {
            Component::ParentDir | Component::CurDir => {
                return Err("已阻止包含上级目录遍历 (..) 的不安全还原路径".to_string());
            }
            Component::Normal(seg) => {
                let s = seg.to_string_lossy();
                if s.ends_with('.') || s.ends_with(' ') {
                    return Err("已阻止包含非法结尾字符的还原路径".to_string());
                }
                if s.chars()
                    .any(|c| matches!(c, ':' | '*' | '?' | '"' | '<' | '>' | '|'))
                {
                    return Err("已阻止包含非法文件名或 ADS 字符的还原路径".to_string());
                }
                let stem = s.split('.').next().unwrap_or(&s).trim_end();
                if is_reserved_windows_device_name(stem) {
                    return Err("已阻止还原到 Windows 保留设备名路径".to_string());
                }
            }
            Component::Prefix(_) | Component::RootDir => {
                return Err("原始还原路径无效".to_string());
            }
        }
    }
    if !path.is_absolute() {
        return Err("已阻止还原到非绝对路径".to_string());
    }
    if path.file_name().is_none() || path.parent().is_none() {
        return Err("原始还原路径无效".to_string());
    }
    Ok(())
}

/// Walk each directory component from the drive root down to `parent`, rejecting any existing
/// symlink/junction (`FILE_ATTRIBUTE_REPARSE_POINT`) or non-directory ancestor, and creating
/// missing subdirectories one component at a time so restore never traverses through a reparse point.
fn ensure_safe_restore_parent(parent: &Path) -> Result<(), String> {
    if is_unc_or_device_path(parent) {
        return Err("已阻止还原到远程 UNC 或设备路径".to_string());
    }
    let mut cur = PathBuf::new();
    for comp in parent.components() {
        match comp {
            Component::Prefix(p) => {
                if !matches!(p.kind(), Prefix::Disk(_)) {
                    return Err("已阻止还原到非本地盘符路径".to_string());
                }
                cur.push(comp.as_os_str());
            }
            Component::RootDir => {
                cur.push(comp.as_os_str());
            }
            Component::Normal(seg) => {
                cur.push(seg);
                match fs::symlink_metadata(&cur) {
                    Ok(meta) => {
                        if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0
                            || meta.file_type().is_symlink()
                        {
                            return Err("已阻止还原到包含符号链接或重解析点的路径".to_string());
                        }
                        if !meta.is_dir() {
                            return Err("原父路径不是有效目录".to_string());
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        match fs::create_dir(&cur) {
                            Ok(()) => {}
                            Err(ce) if ce.kind() == std::io::ErrorKind::AlreadyExists => {
                                let meta = fs::symlink_metadata(&cur)
                                    .map_err(|me| format!("无法校验重建的父目录: {me}"))?;
                                if (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0
                                    || meta.file_type().is_symlink()
                                {
                                    return Err("已阻止还原到包含符号链接或重解析点的路径".to_string());
                                }
                                if !meta.is_dir() {
                                    return Err("原父路径不是有效目录".to_string());
                                }
                            }
                            Err(ce) => return Err(format!("无法重建原目录: {ce}")),
                        }
                    }
                    Err(e) => return Err(format!("无法访问原父目录: {e}")),
                }
            }
            Component::ParentDir | Component::CurDir => {
                return Err("已阻止包含相对目录遍历 (. / ..) 的不安全还原路径".to_string());
            }
        }
    }
    Ok(())
}

fn notify_shell_recycle_change(updated_item: Option<&Path>, updated_dir: Option<&Path>) {
    unsafe {
        if let Some(dir) = updated_dir {
            let wdir = wide_z(&dir.to_string_lossy());
            SHChangeNotify(
                SHCNE_UPDATEDIR,
                SHCNF_PATHW,
                Some(wdir.as_ptr() as *const c_void),
                None,
            );
        }
        if let Some(item) = updated_item {
            let witem = wide_z(&item.to_string_lossy());
            SHChangeNotify(
                SHCNE_UPDATEITEM,
                SHCNF_PATHW,
                Some(witem.as_ptr() as *const c_void),
                None,
            );
        }
        if let Ok(pidl) = SHGetKnownFolderIDList(&FOLDERID_RecycleBinFolder, KF_FLAG_DEFAULT.0 as u32, None) {
            if !pidl.is_null() {
                SHChangeNotify(SHCNE_UPDATEDIR, SHCNF_IDLIST, Some(pidl as *const c_void), None);
                ILFree(Some(pidl));
            }
        }
    }
}

/// Restore a single Recycle Bin entry with zero data loss:
/// - Rejects UNC/device paths and `..` traversal
/// - Recreates missing parent directories
/// - Numbers files before their extension and folders after their full name
/// - Moves the payload without replacing a file created after the name check
/// - Removes `$I` metadata file and notifies Windows Shell (`SHChangeNotify`)
pub fn restore_entry(entry: &RecycleEntry) -> Result<PathBuf, String> {
    validate_restore_target(&entry.original_path)?;

    if fs::symlink_metadata(&entry.r_path).is_err() {
        return Err(format!("找不到回收站数据文件: {}", entry.original_name));
    }

    let parent = entry
        .original_path
        .parent()
        .ok_or_else(|| "无法确定原父目录".to_string())?;
    ensure_safe_restore_parent(parent)?;

    let dest = resolve_non_colliding_path(&entry.original_path, entry.is_dir);
    let wsrc = win32_long_path_wide_z(&entry.r_path.to_string_lossy());
    let wdst = win32_long_path_wide_z(&dest.to_string_lossy());

    // A competing restore may have claimed the name. Never retry with a replacing rename.
    unsafe {
        MoveFileExW(
            PCWSTR(wsrc.as_ptr()),
            PCWSTR(wdst.as_ptr()),
            MOVEFILE_COPY_ALLOWED | MOVEFILE_WRITE_THROUGH,
        )
    }
    .map_err(|e| format!("还原「{}」失败: {e}", entry.original_name))?;

    let _ = safe_remove_path(&entry.i_path);
    #[cfg(not(test))]
    notify_shell_recycle_change(Some(&dest), Some(parent));
    Ok(dest)
}

/// Restore all given Recycle Bin entries. Returns `(restored_count, failed_count, first_error)`.
pub fn restore_all(entries: &[RecycleEntry]) -> (usize, usize, Option<String>) {
    let mut ok = 0usize;
    let mut fail = 0usize;
    let mut first_err = None;
    for entry in entries {
        match restore_entry(entry) {
            Ok(_) => ok += 1,
            Err(e) => {
                fail += 1;
                if first_err.is_none() {
                    first_err = Some(e);
                }
            }
        }
    }
    (ok, fail, first_err)
}

/// Permanently delete a single Recycle Bin entry (`$R` data + `$I` metadata) with reparse-point safety.
pub fn permanently_delete_entry(entry: &RecycleEntry) -> Result<(), String> {
    safe_remove_path(&entry.r_path)?;
    safe_remove_path(&entry.i_path)?;
    notify_shell_recycle_change(None, entry.i_path.parent());
    Ok(())
}

/// Silently empty the Windows Recycle Bin (`SHERB_NOCONFIRMATION | SHERB_NOPROGRESSUI | SHERB_NOSOUND`).
/// Caller must perform MacExplorer's 3-second inline double-click confirmation before invoking this.
pub fn empty_recycle_bin(hwnd: HWND) -> Result<(), String> {
    let flags = SHERB_NOCONFIRMATION | SHERB_NOPROGRESSUI | SHERB_NOSOUND;
    let res = unsafe { SHEmptyRecycleBinW(hwnd, PCWSTR::null(), flags) };
    match res {
        Ok(()) => {
            notify_shell_recycle_change(None, None);
            Ok(())
        }
        Err(e) if e.code() == E_UNEXPECTED => {
            // Windows returns E_UNEXPECTED when the Recycle Bin is already empty.
            if query_recycle_bin_summary().0 == 0 {
                notify_shell_recycle_change(None, None);
                Ok(())
            } else {
                Err(format!("清空回收站失败: {e}"))
            }
        }
        Err(e) => Err(format!("清空回收站失败: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_v1_i_bytes(size: i64, ft: u64, path: &str) -> Vec<u8> {
        let mut buf = vec![0u8; RECYCLE_V1_RECORD_BYTES];
        buf[0..8].copy_from_slice(&1u64.to_le_bytes());
        buf[8..16].copy_from_slice(&size.to_le_bytes());
        buf[16..24].copy_from_slice(&ft.to_le_bytes());
        let wide: Vec<u16> = path.encode_utf16().chain(Some(0)).collect();
        for (i, u) in wide.iter().take(260).enumerate() {
            let off = 24 + i * 2;
            buf[off..off + 2].copy_from_slice(&u.to_le_bytes());
        }
        buf
    }

    fn make_v2_i_bytes(size: i64, ft: u64, path: &str, trailing_nuls: usize) -> Vec<u8> {
        let mut wide: Vec<u16> = path.encode_utf16().collect();
        wide.resize(wide.len() + trailing_nuls, 0);
        let mut buf = Vec::with_capacity(28 + wide.len() * 2);
        buf.extend_from_slice(&2u64.to_le_bytes());
        buf.extend_from_slice(&size.to_le_bytes());
        buf.extend_from_slice(&ft.to_le_bytes());
        buf.extend_from_slice(&(wide.len() as u32).to_le_bytes());
        for u in wide {
            buf.extend_from_slice(&u.to_le_bytes());
        }
        buf
    }

    #[test]
    fn parse_recycle_i_supports_v1_and_v2_including_cjk_and_trailing_nuls() {
        // 2026-01-01 00:00:00 UTC = unix 1767225600
        let unix_secs: u64 = 1_767_225_600;
        let ft = WINDOWS_TO_UNIX_EPOCH_100NS + unix_secs * TICKS_PER_SEC;

        let mut v1 = make_v1_i_bytes(4096, ft, r"C:\Users\测试用户\文档\报告.pdf");
        // Put non-zero garbage after the NUL terminator in the fixed 520B v1 buffer
        v1[RECYCLE_V1_RECORD_BYTES - 2] = 0xAA;
        v1[RECYCLE_V1_RECORD_BYTES - 1] = 0xBB;
        let parsed_v1 = parse_recycle_i_bytes(&v1).expect("parse v1");
        assert_eq!(parsed_v1.version, 1);
        assert_eq!(parsed_v1.original_size, 4096);
        assert_eq!(parsed_v1.deleted_filetime, ft);
        assert_eq!(parsed_v1.deleted_unix_secs, unix_secs as i64);
        assert_eq!(parsed_v1.original_path, PathBuf::from(r"C:\Users\测试用户\文档\报告.pdf"));
        assert!(!parsed_v1.deleted_str.is_empty());

        let v2 = make_v2_i_bytes(123_456, ft, r"D:\工作区\项目Alpha\笔记.md", 2);
        let parsed_v2 = parse_recycle_i_bytes(&v2).expect("parse v2");
        assert_eq!(parsed_v2.version, 2);
        assert_eq!(parsed_v2.original_size, 123_456);
        assert_eq!(parsed_v2.deleted_unix_secs, unix_secs as i64);
        assert_eq!(parsed_v2.original_path, PathBuf::from(r"D:\工作区\项目Alpha\笔记.md"));
    }

    #[test]
    fn parse_recycle_i_rejects_truncated_oversized_and_corrupt_headers() {
        assert_eq!(parse_recycle_i_bytes(&[]), None);
        assert_eq!(parse_recycle_i_bytes(&[0u8; 23]), None);

        // Oversized (>64 KiB)
        let huge = vec![0u8; MAX_RECYCLE_I_BYTES + 1];
        assert_eq!(parse_recycle_i_bytes(&huge), None);

        // Unknown version 0 / 3
        let mut bad_ver = make_v2_i_bytes(10, 0, r"C:\a.txt", 1);
        bad_ver[0..8].copy_from_slice(&3u64.to_le_bytes());
        assert_eq!(parse_recycle_i_bytes(&bad_ver), None);

        // Negative size
        let neg = make_v2_i_bytes(-1, 0, r"C:\a.txt", 1);
        assert_eq!(parse_recycle_i_bytes(&neg), None);

        // Truncated v1 (<544 bytes)
        let mut trunc_v1 = make_v1_i_bytes(10, 0, r"C:\a.txt");
        trunc_v1.truncate(200);
        assert_eq!(parse_recycle_i_bytes(&trunc_v1), None);

        // Truncated v2 (declared char len larger than remaining bytes)
        let mut trunc_v2 = make_v2_i_bytes(10, 0, r"C:\Users\Demo\file.txt", 1);
        trunc_v2.truncate(trunc_v2.len() - 4);
        assert_eq!(parse_recycle_i_bytes(&trunc_v2), None);

        // Empty path in v2
        let empty_v2 = make_v2_i_bytes(10, 0, "", 1);
        assert_eq!(parse_recycle_i_bytes(&empty_v2), None);
    }

    #[test]
    fn resolve_non_colliding_path_handles_files_and_folders() {
        let root = std::env::temp_dir().join(format!(
            "macexplorer_rb_collide_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("create temp dir");

        // File collision: report.txt -> report (2).txt -> report (3).txt
        let report = root.join("report.txt");
        assert_eq!(resolve_non_colliding_path(&report, false), report);

        fs::write(&report, b"v1").expect("write report.txt");
        let report2 = resolve_non_colliding_path(&report, false);
        assert_eq!(report2, root.join("report (2).txt"));

        fs::write(&report2, b"v2").expect("write report (2).txt");
        let report3 = resolve_non_colliding_path(&report, false);
        assert_eq!(report3, root.join("report (3).txt"));

        // Extensionless file: Makefile -> Makefile (2)
        let mf = root.join("Makefile");
        fs::write(&mf, b"all:").expect("write Makefile");
        assert_eq!(resolve_non_colliding_path(&mf, false), root.join("Makefile (2)"));

        // Folder collision: Proj -> Proj (2)
        let proj = root.join("Proj");
        fs::create_dir(&proj).expect("create Proj dir");
        assert_eq!(resolve_non_colliding_path(&proj, true), root.join("Proj (2)"));

        // Folder with dot in name: Proj.v1 -> Proj.v1 (2)
        let proj_dot = root.join("Proj.v1");
        fs::create_dir(&proj_dot).expect("create Proj.v1 dir");
        assert_eq!(resolve_non_colliding_path(&proj_dot, true), root.join("Proj.v1 (2)"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn restore_cross_type_collisions_preserves_zip_extension_and_dotted_folder_name() {
        let root = std::env::temp_dir().join(format!("macexplorer_rb_cross_{}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let file = RecycleEntry {
            i_path: root.join("$I001.zip"),
            r_path: root.join("$R001.zip"),
            original_path: root.join("报告.zip"),
            original_name: "报告.zip".into(),
            original_dir: root.to_string_lossy().into(),
            is_dir: false,
            size: 4,
            deleted_filetime: 0,
            deleted_unix_secs: 0,
            deleted_str: String::new(),
        };
        fs::create_dir(&file.original_path).unwrap();
        fs::write(file.original_path.join("keep"), b"existing").unwrap();
        fs::write(&file.i_path, b"meta").unwrap();
        fs::write(&file.r_path, b"data").unwrap();
        let restored = restore_entry(&file).unwrap();
        assert_eq!(restored, root.join("报告 (2).zip"));
        assert!(crate::fs_engine::is_zip_path(&restored));
        assert_eq!(fs::read(&restored).unwrap(), b"data");
        assert_eq!(fs::read(file.original_path.join("keep")).unwrap(), b"existing");

        let folder = RecycleEntry {
            i_path: root.join("$I002.v1"),
            r_path: root.join("$R002.v1"),
            original_path: root.join("项目.v1"),
            original_name: "项目.v1".into(),
            is_dir: true,
            ..file
        };
        fs::write(&folder.original_path, b"existing").unwrap();
        fs::write(&folder.i_path, b"meta").unwrap();
        fs::create_dir(&folder.r_path).unwrap();
        fs::write(folder.r_path.join("child"), b"data").unwrap();
        let restored = restore_entry(&folder).unwrap();
        assert_eq!(restored, root.join("项目.v1 (2)"));
        assert_eq!(fs::read(restored.join("child")).unwrap(), b"data");
        assert_eq!(fs::read(&folder.original_path).unwrap(), b"existing");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn end_to_end_restore_recreates_missing_parent_and_avoids_overwrite() {
        let root = std::env::temp_dir().join(format!(
            "macexplorer_rb_restore_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let fake_bin = root.join("fake_bin");
        fs::create_dir_all(&fake_bin).expect("create fake_bin");

        // Case 1: Missing parent directory is recreated automatically
        let missing_dir_target = root.join("deep").join("nested").join("hello.txt");
        let i1 = fake_bin.join("$IAAA001.txt");
        let r1 = fake_bin.join("$RAAA001.txt");
        fs::write(&i1, make_v2_i_bytes(5, 0, &missing_dir_target.to_string_lossy(), 1)).unwrap();
        fs::write(&r1, b"hello").unwrap();

        let entry1 = RecycleEntry {
            i_path: i1.clone(),
            r_path: r1.clone(),
            original_path: missing_dir_target.clone(),
            original_name: "hello.txt".into(),
            original_dir: missing_dir_target.parent().unwrap().to_string_lossy().into(),
            is_dir: false,
            size: 5,
            deleted_filetime: 0,
            deleted_unix_secs: 0,
            deleted_str: String::new(),
        };
        let restored1 = restore_entry(&entry1).expect("restore into missing parent");
        assert_eq!(restored1, missing_dir_target);
        assert_eq!(fs::read(&restored1).unwrap(), b"hello");
        assert!(!i1.exists(), "$I metadata should be removed after restore");
        assert!(!r1.exists(), "$R data should be moved after restore");

        // Case 2: Collision auto-renames to hello (2).txt without overwriting hello.txt
        let i2 = fake_bin.join("$IAAA002.txt");
        let r2 = fake_bin.join("$RAAA002.txt");
        fs::write(&i2, make_v2_i_bytes(5, 0, &missing_dir_target.to_string_lossy(), 1)).unwrap();
        fs::write(&r2, b"world").unwrap();

        let entry2 = RecycleEntry {
            i_path: i2.clone(),
            r_path: r2.clone(),
            original_path: missing_dir_target.clone(),
            original_name: "hello.txt".into(),
            original_dir: missing_dir_target.parent().unwrap().to_string_lossy().into(),
            is_dir: false,
            size: 5,
            deleted_filetime: 0,
            deleted_unix_secs: 0,
            deleted_str: String::new(),
        };
        let restored2 = restore_entry(&entry2).expect("restore with collision");
        assert_eq!(restored2, root.join("deep").join("nested").join("hello (2).txt"));
        assert_eq!(fs::read(&missing_dir_target).unwrap(), b"hello");
        assert_eq!(fs::read(&restored2).unwrap(), b"world");
        assert!(!i2.exists());
        assert!(!r2.exists());

        // Case 3: Rejects UNC and `..` traversal paths without touching $R or $I
        let i3 = fake_bin.join("$IAAA003.txt");
        let r3 = fake_bin.join("$RAAA003.txt");
        fs::write(&i3, b"meta").unwrap();
        fs::write(&r3, b"data").unwrap();
        for bad_path in [PathBuf::from(r"\\evil\share\a.txt"), root.join("..").join("escape.txt")] {
            let bad_entry = RecycleEntry {
                i_path: i3.clone(),
                r_path: r3.clone(),
                original_path: bad_path,
                original_name: "bad.txt".into(),
                original_dir: String::new(),
                is_dir: false,
                size: 4,
                deleted_filetime: 0,
                deleted_unix_secs: 0,
                deleted_str: String::new(),
            };
            assert!(restore_entry(&bad_entry).is_err());
            assert!(r3.exists());
            assert!(i3.exists());
        }

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn validate_restore_target_rejects_control_chars_reserved_names_and_relative_paths() {
        assert!(validate_restore_target(Path::new(r"C:\Users\Demo\report.txt")).is_ok());
        for bad in [
            "",
            r"relative\path.txt",
            r"\\evil\share\file.txt",
            r"//evil/share/file.txt",
            r"\\?\C:\Windows\win.ini",
            r"\\?\UNC\evil\share\file.txt",
            r"\\.\PhysicalDrive0",
            r"\??\C:\Windows\win.ini",
            r"C:\Users\Demo\..\escape.txt",
            r"C:/Users/Demo/../escape.txt",
            r"C:\Users\Demo\.\file.txt",
            r"C:drive_relative.txt",
            r"\rooted_without_drive.txt",
            "C:\\Users\\Demo\\bad\nname.txt",
            r"C:\Users\Demo\CON.txt",
            r"C:\Users\NUL\file.txt",
            r"C:\Users\Demo\COM1",
            r"C:\Users\Demo\LPT9.log",
            r"C:\",
            r"C:\Users\Demo\file.txt:evil.exe",
            r"C:\Users\Demo\bad<name>.txt",
            r"C:\Users\Demo\trailingdot.",
            r"C:\Users\Demo\trailingspace ",
        ] {
            assert!(
                validate_restore_target(Path::new(bad)).is_err(),
                "expected restore target rejection for {bad:?}"
            );
        }
    }

    #[test]
    fn ensure_safe_restore_parent_rejects_unc_traversal_and_file_ancestor() {
        let root = std::env::temp_dir().join(format!(
            "macexplorer_rb_safe_parent_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();

        // Reject UNC and traversal paths before touching disk
        assert!(ensure_safe_restore_parent(Path::new(r"\\evil\share\dir")).is_err());
        assert!(ensure_safe_restore_parent(Path::new(r"C:\Users\Demo\..\Escape")).is_err());
        assert!(ensure_safe_restore_parent(Path::new(r"C:\Users\Demo\.\Sub")).is_err());

        // Reject when an ancestor segment is a regular file instead of a directory
        let blocking_file = root.join("not_a_dir");
        fs::write(&blocking_file, b"x").unwrap();
        assert!(ensure_safe_restore_parent(&blocking_file.join("child")).is_err());

        // Creates missing nested directories safely when all ancestors are real dirs
        let nested = root.join("a").join("b");
        assert!(ensure_safe_restore_parent(&nested).is_ok());
        assert!(nested.is_dir());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn parse_recycle_i_handles_overflow_truncation_unpaired_surrogates_and_long_paths() {
        // v2 with u32::MAX path_char_len (must not overflow or panic)
        let mut max_len = vec![0u8; 32];
        max_len[0..8].copy_from_slice(&2u64.to_le_bytes());
        max_len[8..16].copy_from_slice(&0i64.to_le_bytes());
        max_len[16..24].copy_from_slice(&0u64.to_le_bytes());
        max_len[24..28].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(parse_recycle_i_bytes(&max_len), None);

        // v2 with path_char_len == 0
        let mut zero_len = vec![0u8; 28];
        zero_len[0..8].copy_from_slice(&2u64.to_le_bytes());
        assert_eq!(parse_recycle_i_bytes(&zero_len), None);

        // v2 truncated header (< 28 bytes)
        let mut short_v2 = vec![0u8; 27];
        short_v2[0..8].copy_from_slice(&2u64.to_le_bytes());
        assert_eq!(parse_recycle_i_bytes(&short_v2), None);

        // i64::MIN negative size
        let min_size = make_v2_i_bytes(i64::MIN, 0, r"C:\a.txt", 1);
        assert_eq!(parse_recycle_i_bytes(&min_size), None);

        // Whitespace-only path must be rejected
        let ws = make_v2_i_bytes(10, 0, "   \t  ", 1);
        assert_eq!(parse_recycle_i_bytes(&ws), None);

        // Embedded NUL truncates path cleanly without reading trailing garbage
        let mut emb_nul = Vec::new();
        emb_nul.extend_from_slice(&2u64.to_le_bytes());
        emb_nul.extend_from_slice(&42i64.to_le_bytes());
        emb_nul.extend_from_slice(&0u64.to_le_bytes());
        let units: Vec<u16> = "C:\\ok.txt\0\\evil".encode_utf16().collect();
        emb_nul.extend_from_slice(&(units.len() as u32).to_le_bytes());
        for u in units {
            emb_nul.extend_from_slice(&u.to_le_bytes());
        }
        let parsed_emb = parse_recycle_i_bytes(&emb_nul).expect("embedded NUL stops cleanly");
        assert_eq!(parsed_emb.original_path, PathBuf::from(r"C:\ok.txt"));

        // Unpaired UTF-16 surrogate does not panic (lossy replacement)
        let mut surr = Vec::new();
        surr.extend_from_slice(&2u64.to_le_bytes());
        surr.extend_from_slice(&12i64.to_le_bytes());
        surr.extend_from_slice(&0u64.to_le_bytes());
        let surr_units: [u16; 6] = [b'C' as u16, b':' as u16, b'\\' as u16, 0xD800, b'a' as u16, 0];
        surr.extend_from_slice(&(surr_units.len() as u32).to_le_bytes());
        for u in surr_units {
            surr.extend_from_slice(&u.to_le_bytes());
        }
        let parsed_surr = parse_recycle_i_bytes(&surr).expect("unpaired surrogate decodes lossily");
        assert!(parsed_surr.original_path.to_string_lossy().contains('\u{FFFD}'));

        // Long (>300 chars) non-ASCII v2 path parses intact
        let long_seg = "中文目录_".repeat(40);
        let long_path = format!(r"C:\Users\Demo\{long_seg}\文件_😀.txt");
        assert!(long_path.encode_utf16().count() > 300);
        let long_v2 = make_v2_i_bytes(999, 0, &long_path, 1);
        let parsed_long = parse_recycle_i_bytes(&long_v2).expect("long non-ASCII v2 path parses");
        assert_eq!(parsed_long.original_path, PathBuf::from(&long_path));

        // Extreme FILETIME values never overflow
        let _ = filetime_to_unix_secs(0);
        let _ = filetime_to_unix_secs(1);
        let _ = filetime_to_unix_secs(u64::MAX);
    }
}
