//! Write-ahead transactional registry snapshot (`restore_manifest.json`) for atomic L2 rollback
//! (supports HKCU/HKLM and dual 64-bit / WOW6432Node views for Explorer & Task Manager takeover).

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    CloseHandle, ERROR_FILE_NOT_FOUND, ERROR_SUCCESS, HANDLE, WAIT_ABANDONED, WAIT_OBJECT_0,
};
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY,
    HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, KEY_SET_VALUE, KEY_WOW64_32KEY, KEY_WOW64_64KEY,
    REG_DWORD, REG_EXPAND_SZ, REG_OPTION_NON_VOLATILE, REG_SAM_FLAGS, REG_SZ, REG_VALUE_TYPE,
};
use windows::Win32::System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegRoot {
    Hkcu,
    Hklm,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RegView {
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
pub struct RegEntrySnapshot {
    pub tag: String,
    pub root: RegRoot,
    pub view: RegView,
    pub subkey: String,
    pub value_name: String,
    pub previous: RegValue,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RestoreManifest {
    pub entries: Vec<RegEntrySnapshot>,
}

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

/// Read the current registry value so it can be snapshotted prior to L2 takeover mutation.
pub fn snapshot_current_value(
    tag: &str,
    root: RegRoot,
    view: RegView,
    subkey: &str,
    value_name: &str,
) -> RegEntrySnapshot {
    let previous = read_reg_value(root, view, subkey, value_name);
    RegEntrySnapshot {
        tag: tag.to_string(),
        root,
        view,
        subkey: subkey.to_string(),
        value_name: value_name.to_string(),
        previous,
    }
}

pub fn read_reg_value(root: RegRoot, view: RegView, subkey: &str, value_name: &str) -> RegValue {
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
                    .chunks_exact(2)
                    .map(|c| u16::from_le_bytes([c[0], c[1]]))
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

pub fn write_reg_value(root: RegRoot, view: RegView, subkey: &str, value_name: &str, val: &RegValue) -> bool {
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

/// Deterministic FNV-1a 64-bit hash used to map a normalized file path to a Win32 Named Mutex name.
fn fnv1a_path_hash(path: &Path) -> u64 {
    let norm = path.to_string_lossy().replace('/', "\\").to_ascii_lowercase();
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
            if handle.0.is_null() {
                return Self {
                    handle: HANDLE::default(),
                    acquired: false,
                };
            }
            let wait = WaitForSingleObject(handle, 5_000);
            let acquired = wait == WAIT_OBJECT_0 || wait == WAIT_ABANDONED;
            Self { handle, acquired }
        }
    }
}

impl Drop for FileLock {
    fn drop(&mut self) {
        unsafe {
            if !self.handle.0.is_null() {
                if self.acquired {
                    let _ = ReleaseMutex(self.handle);
                }
                let _ = CloseHandle(self.handle);
                self.handle = HANDLE::default();
            }
        }
    }
}

/// Write `bytes` atomically to `path` using a unique `create_new` temp file in the same directory,
/// rejecting reparse points (symlinks/junctions) on both ancestor chain and target before write and replace.
pub(crate) fn write_file_atomic_no_reparse(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

    if has_reparse_point_in_chain(path) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "refusing to overwrite symlink/reparse point file or directory",
        ));
    }

    let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
    if let Some(p) = parent {
        fs::create_dir_all(p)?;
        if has_reparse_point_in_chain(p) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "refusing to write file into reparse point directory",
            ));
        }
    }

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
        let mut file = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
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
pub fn is_allowed_restore_target(root: RegRoot, subkey: &str, value_name: &str) -> bool {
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
            (is_explorer_l2_subkey
                && (value_name.is_empty() || value_name.eq_ignore_ascii_case("DelegateExecute")))
                || (subkey.eq_ignore_ascii_case(
                    r"Software\Microsoft\Windows\CurrentVersion\Explorer\StuckRects3",
                ) && value_name.eq_ignore_ascii_case("Settings"))
        }
    }
}

impl RestoreManifest {
    pub fn manifest_path(data_dir: &Path) -> PathBuf {
        data_dir.join("restore_manifest.json")
    }

    pub fn load(path: &Path) -> Self {
        if is_reparse_point(path) {
            return Self::default();
        }
        let Ok(raw) = fs::read_to_string(path) else {
            return Self::default();
        };
        let raw = raw
            .trim_start_matches('\u{feff}')
            .trim_matches(|c: char| c == '\0' || c.is_whitespace());
        let Ok(val) = serde_json::from_str::<serde_json::Value>(raw) else {
            return Self::default();
        };
        let mut entries = Vec::new();
        if let Some(arr) = val.get("entries").and_then(|v| v.as_array()) {
            for item in arr {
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

    /// Persist atomically via unique `create_new` temp file + rename BEFORE mutating Windows registry.
    pub fn save_atomic(&self, path: &Path) -> std::io::Result<()> {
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
    pub fn record_once(&mut self, snap: RegEntrySnapshot) {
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
        let mut restored = 0usize;
        let mut failed = 0usize;
        let mut remaining = Vec::new();
        for entry in self.entries.drain(..).rev() {
            let matches = tag_filter.map(|t| entry.tag == t).unwrap_or(true);
            if !matches {
                remaining.push(entry);
                continue;
            }
            if !is_allowed_restore_target(entry.root, &entry.subkey, &entry.value_name) {
                // Drop disallowed/tampered entries rather than writing arbitrary registry paths.
                failed += 1;
                continue;
            }
            let safe_value = if entry.root == RegRoot::Hklm
                && entry
                    .subkey
                    .eq_ignore_ascii_case(crate::ifeo::TASKMGR_IFEO_SUBKEY)
                && entry
                    .value_name
                    .eq_ignore_ascii_case(crate::ifeo::IFEO_DEBUGGER_VALUE)
            {
                crate::ifeo::sanitize_ifeo_previous_value(&entry.previous)
            } else {
                entry.previous.clone()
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
}
