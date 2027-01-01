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
        let mut hk = HKEY::default();
        if RegOpenKeyExW(root, APPROVED_KEY, 0, KEY_READ, &mut hk).is_err() {
            return map;
        }
        let mut name_buf = vec![0u16; 260];
        let mut data_buf = vec![0u8; 64];
        let mut idx = 0u32;
        let mut consecutive_skips = 0u32;
        loop {
            match enum_reg_value_dynamic(hk, idx, &mut name_buf, &mut data_buf) {
                RegEnumStep::Done => break,
                RegEnumStep::Skip => {
                    idx = idx.saturating_add(1);
                    consecutive_skips += 1;
                    if consecutive_skips >= 32 {
                        break;
                    }
                }
                RegEnumStep::Value { name_len, typ, data_len } => {
                    idx = idx.saturating_add(1);
                    consecutive_skips = 0;
                    if typ == REG_BINARY && data_len >= 1 {
                        let name = String::from_utf16_lossy(&name_buf[..name_len]).to_ascii_lowercase();
                        // Windows StartupApproved: first byte 0x02 (or even) = enabled; 0x03 (or odd) = disabled
                        let enabled = (data_buf[0] & 1) == 0;
                        map.insert(name, enabled);
                    }
                }
            }
        }
        let _ = RegCloseKey(hk);
    }
    map
}

fn read_run_scope(root: HKEY, scope: StartupScope, out: &mut Vec<StartupItem>) {
    let approved = read_approved_map(root);
    unsafe {
        let mut hk = HKEY::default();
        if RegOpenKeyExW(root, RUN_KEY, 0, KEY_READ, &mut hk).is_err() {
            return;
        }
        let mut name_buf = vec![0u16; 260];
        let mut data_buf = vec![0u8; 2048];
        let mut idx = 0u32;
        let mut consecutive_skips = 0u32;
        loop {
            match enum_reg_value_dynamic(hk, idx, &mut name_buf, &mut data_buf) {
                RegEnumStep::Done => break,
                RegEnumStep::Skip => {
                    idx = idx.saturating_add(1);
                    consecutive_skips += 1;
                    if consecutive_skips >= 32 {
                        break;
                    }
                }
                RegEnumStep::Value { name_len, typ, data_len } => {
                    idx = idx.saturating_add(1);
                    consecutive_skips = 0;
                    if typ == REG_SZ || typ == REG_EXPAND_SZ {
                        let name = String::from_utf16_lossy(&name_buf[..name_len]);
                        let u16s: Vec<u16> = data_buf[..data_len]
                            .as_chunks::<2>()
                            .0
                            .iter()
                            .map(|&c| u16::from_le_bytes(c))
                            .collect();
                        let n = u16s.iter().position(|&c| c == 0).unwrap_or(u16s.len());
                        let command = String::from_utf16_lossy(&u16s[..n]);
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
        let _ = RegCloseKey(hk);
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
        let mut hk = HKEY::default();
        if RegCreateKeyExW(
            root,
            APPROVED_KEY,
            0,
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &mut hk,
            None,
        )
        .is_err()
        {
            return false;
        }
        let ok = RegSetValueExW(hk, PCWSTR(wname.as_ptr()), 0, REG_BINARY, Some(&payload)).is_ok();
        let _ = RegCloseKey(hk);
        ok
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
}
