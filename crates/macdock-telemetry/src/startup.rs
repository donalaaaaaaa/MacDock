//! Windows Startup items enumeration & StartupApproved toggle (HKCU & HKLM Run keys).

use std::collections::HashMap;

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{ERROR_MORE_DATA, ERROR_NO_MORE_ITEMS, ERROR_SUCCESS};
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegEnumValueW, RegOpenKeyExW, RegSetValueExW, HKEY, HKEY_CURRENT_USER,
    HKEY_LOCAL_MACHINE, KEY_READ, KEY_SET_VALUE, REG_BINARY, REG_EXPAND_SZ, REG_OPTION_NON_VOLATILE, REG_SZ,
    REG_VALUE_TYPE,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartupScope {
    CurrentUser,
    LocalMachine,
}

#[derive(Clone, Debug)]
pub struct StartupItem {
    pub name: String,
    pub command: String,
    pub scope: StartupScope,
    pub enabled: bool,
}

const RUN_KEY: PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Run");
const APPROVED_KEY: PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run");

/// Safe upper bounds for dynamic registry value enumeration buffers.
const MAX_REG_NAME_CHARS: usize = 16_384;
const MAX_REG_DATA_BYTES: usize = 64 * 1024;
const MAX_REG_VALUES: u32 = 4096;

/// RAII guard guaranteeing `RegCloseKey` is called on every exit/error/unwind path.
struct RegKeyGuard(HKEY);

impl Drop for RegKeyGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = RegCloseKey(self.0);
            }
            self.0 = HKEY::default();
        }
    }
}

/// Safely decode a `REG_SZ` / `REG_EXPAND_SZ` byte slice as UTF-16LE up to the first NUL terminator,
/// ignoring any trailing odd byte.
pub(crate) fn decode_reg_utf16_sz(bytes: &[u8]) -> String {
    let mut u16s = Vec::with_capacity(bytes.len() / 2);
    for &c in bytes.as_chunks::<2>().0 {
        let code = u16::from_le_bytes(c);
        if code == 0 {
            break;
        }
        u16s.push(code);
    }
    String::from_utf16_lossy(&u16s)
}

/// Parse Windows `StartupApproved\Run` binary payload: first byte even (e.g. `0x02`) = enabled,
/// odd (e.g. `0x03`) = disabled.
pub(crate) fn is_startup_approved_enabled(data: &[u8]) -> Option<bool> {
    data.first().map(|&b| (b & 1) == 0)
}

enum RegEnumStep {
    Value {
        name_len: usize,
        typ: REG_VALUE_TYPE,
        data_len: usize,
    },
    Skip,
    Done,
}

/// Enumerate one registry value at `idx`, dynamically growing `name_buf`/`data_buf` on `ERROR_MORE_DATA`
/// and skipping oversized/unreadable values instead of aborting the remainder of the scan.
unsafe fn enum_reg_value_dynamic(
    hk: HKEY,
    idx: u32,
    name_buf: &mut Vec<u16>,
    data_buf: &mut Vec<u8>,
) -> RegEnumStep {
    for _ in 0..6 {
        let mut name_len = name_buf.len() as u32;
        let mut typ = REG_VALUE_TYPE(0);
        let mut data_len = data_buf.len() as u32;
        let err = RegEnumValueW(
            hk,
            idx,
            windows::core::PWSTR(name_buf.as_mut_ptr()),
            &mut name_len,
            None,
            Some(&mut typ.0),
            Some(data_buf.as_mut_ptr()),
            Some(&mut data_len),
        );
        if err == ERROR_SUCCESS {
            return RegEnumStep::Value {
                name_len: (name_len as usize).min(name_buf.len()),
                typ,
                data_len: (data_len as usize).min(data_buf.len()),
            };
        }
        if err == ERROR_NO_MORE_ITEMS {
            return RegEnumStep::Done;
        }
        if err == ERROR_MORE_DATA {
            let mut grew = false;
            if data_len as usize > data_buf.len() {
                if data_len as usize > MAX_REG_DATA_BYTES {
                    return RegEnumStep::Skip;
                }
                data_buf.resize(data_len as usize, 0);
                grew = true;
            }
            if !grew {
                let next_name = (name_buf.len().saturating_mul(2)).min(MAX_REG_NAME_CHARS);
                if next_name > name_buf.len() {
                    name_buf.resize(next_name, 0);
                    grew = true;
                }
            }
            if !grew {
                return RegEnumStep::Skip;
            }
            continue;
        }
        // Any other per-entry error: skip this index so subsequent entries are still enumerated.
        return RegEnumStep::Skip;
    }
    RegEnumStep::Skip
}

fn read_approved_map(root: HKEY) -> HashMap<String, bool> {
    let mut map = HashMap::new();
    unsafe {
        let mut hk_raw = HKEY::default();
        if RegOpenKeyExW(root, APPROVED_KEY, 0, KEY_READ, &mut hk_raw).is_err() {
            return map;
        }
        let hk = RegKeyGuard(hk_raw);
        let mut name_buf = vec![0u16; 260];
        let mut data_buf = vec![0u8; 64];
        let mut idx = 0u32;
        let mut consecutive_skips = 0u32;
        while idx < MAX_REG_VALUES {
            match enum_reg_value_dynamic(hk.0, idx, &mut name_buf, &mut data_buf) {
                RegEnumStep::Done => break,
                RegEnumStep::Skip => {
                    idx += 1;
                    consecutive_skips += 1;
                    if consecutive_skips >= 32 {
                        break;
                    }
                }
                RegEnumStep::Value { name_len, typ, data_len } => {
                    idx += 1;
                    consecutive_skips = 0;
                    if typ == REG_BINARY {
                        if let Some(enabled) = is_startup_approved_enabled(&data_buf[..data_len]) {
                            let name = String::from_utf16_lossy(&name_buf[..name_len]).to_ascii_lowercase();
                            map.insert(name, enabled);
                        }
                    }
                }
            }
        }
    }
    map
}

fn read_run_scope(root: HKEY, scope: StartupScope, out: &mut Vec<StartupItem>) {
    let approved = read_approved_map(root);
    unsafe {
        let mut hk_raw = HKEY::default();
        if RegOpenKeyExW(root, RUN_KEY, 0, KEY_READ, &mut hk_raw).is_err() {
            return;
        }
        let hk = RegKeyGuard(hk_raw);
        let mut name_buf = vec![0u16; 260];
        let mut data_buf = vec![0u8; 2048];
        let mut idx = 0u32;
        let mut consecutive_skips = 0u32;
        while idx < MAX_REG_VALUES {
            match enum_reg_value_dynamic(hk.0, idx, &mut name_buf, &mut data_buf) {
                RegEnumStep::Done => break,
                RegEnumStep::Skip => {
                    idx += 1;
                    consecutive_skips += 1;
                    if consecutive_skips >= 32 {
                        break;
                    }
                }
                RegEnumStep::Value { name_len, typ, data_len } => {
                    idx += 1;
                    consecutive_skips = 0;
                    if typ == REG_SZ || typ == REG_EXPAND_SZ {
                        let name = String::from_utf16_lossy(&name_buf[..name_len]);
                        let command = decode_reg_utf16_sz(&data_buf[..data_len]);
                        let enabled = approved.get(&name.to_ascii_lowercase()).copied().unwrap_or(true);
                        out.push(StartupItem {
                            name,
                            command,
                            scope,
                            enabled,
                        });
                    }
                }
            }
        }
    }
}

pub fn list_startup_items() -> Vec<StartupItem> {
    let mut items = Vec::new();
    read_run_scope(HKEY_CURRENT_USER, StartupScope::CurrentUser, &mut items);
    read_run_scope(HKEY_LOCAL_MACHINE, StartupScope::LocalMachine, &mut items);
    items.sort_by_key(|a| a.name.to_ascii_lowercase());
    items
}

/// Toggle enabled/disabled status via Windows native `StartupApproved\Run` binary value (non-destructive).
pub fn set_startup_enabled(item: &StartupItem, enable: bool) -> bool {
    if item.name.is_empty() || item.name.contains('\0') {
        return false;
    }
    let root = match item.scope {
        StartupScope::CurrentUser => HKEY_CURRENT_USER,
        StartupScope::LocalMachine => HKEY_LOCAL_MACHINE,
    };
    let wname: Vec<u16> = item.name.encode_utf16().chain(Some(0)).collect();
    let payload: [u8; 12] = if enable {
        [2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]
    } else {
        [3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]
    };
    unsafe {
        let mut hk_raw = HKEY::default();
        if RegCreateKeyExW(
            root,
            APPROVED_KEY,
            0,
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &mut hk_raw,
            None,
        )
        .is_err()
        {
            return false;
        }
        let hk = RegKeyGuard(hk_raw);
        RegSetValueExW(hk.0, PCWSTR(wname.as_ptr()), 0, REG_BINARY, Some(&payload)).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_startup_enabled_rejects_empty_and_nul_names() {
        for bad in ["", "App\0Bad"] {
            let item = StartupItem {
                name: bad.to_string(),
                command: "app.exe".to_string(),
                scope: StartupScope::CurrentUser,
                enabled: true,
            };
            assert!(!set_startup_enabled(&item, false));
        }
    }

    #[test]
    fn decode_reg_utf16_sz_and_approved_payload_handle_malformed_buffers() {
        assert_eq!(decode_reg_utf16_sz(&[]), "");
        assert_eq!(decode_reg_utf16_sz(&[0x41]), ""); // odd single trailing byte ignored
        let raw: Vec<u8> = "app.exe\0trailing"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        assert_eq!(decode_reg_utf16_sz(&raw), "app.exe");
        let mut no_nul: Vec<u8> = "run.exe"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        no_nul.push(0xFF); // trailing odd byte
        assert_eq!(decode_reg_utf16_sz(&no_nul), "run.exe");

        assert_eq!(is_startup_approved_enabled(&[]), None);
        assert_eq!(is_startup_approved_enabled(&[2, 0, 0, 0]), Some(true));
        assert_eq!(is_startup_approved_enabled(&[3, 0, 0, 0]), Some(false));
    }
}
