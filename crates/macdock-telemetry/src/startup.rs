//! Windows Startup items enumeration & StartupApproved toggle (HKCU & HKLM Run keys).

use std::collections::HashMap;

use windows::core::{w, PCWSTR};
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

fn read_approved_map(root: HKEY) -> HashMap<String, bool> {
    let mut map = HashMap::new();
    unsafe {
        let mut hk = HKEY::default();
        if RegOpenKeyExW(root, APPROVED_KEY, 0, KEY_READ, &mut hk).is_err() {
            return map;
        }
        let mut idx = 0u32;
        loop {
            let mut name_buf = [0u16; 260];
            let mut name_len = name_buf.len() as u32;
            let mut typ = REG_VALUE_TYPE(0);
            let mut data = [0u8; 32];
            let mut data_len = data.len() as u32;
            if RegEnumValueW(
                hk,
                idx,
                windows::core::PWSTR(name_buf.as_mut_ptr()),
                &mut name_len,
                None,
                Some(&mut typ.0),
                Some(data.as_mut_ptr()),
                Some(&mut data_len),
            )
            .is_err()
            {
                break;
            }
            idx += 1;
            if typ == REG_BINARY && data_len >= 1 {
                let name = String::from_utf16_lossy(&name_buf[..name_len as usize]).to_ascii_lowercase();
                // Windows StartupApproved: first byte 0x02 (or even) = enabled; 0x03 (or odd) = disabled
                let enabled = (data[0] & 1) == 0;
                map.insert(name, enabled);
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
        let mut idx = 0u32;
        loop {
            let mut name_buf = [0u16; 260];
            let mut name_len = name_buf.len() as u32;
            let mut typ = REG_VALUE_TYPE(0);
            let mut data = [0u8; 2048];
            let mut data_len = data.len() as u32;
            if RegEnumValueW(
                hk,
                idx,
                windows::core::PWSTR(name_buf.as_mut_ptr()),
                &mut name_len,
                None,
                Some(&mut typ.0),
                Some(data.as_mut_ptr()),
                Some(&mut data_len),
            )
            .is_err()
            {
                break;
            }
            idx += 1;
            if typ == REG_SZ || typ == REG_EXPAND_SZ {
                let name = String::from_utf16_lossy(&name_buf[..name_len as usize]);
                let u16s: Vec<u16> = data[..data_len as usize]
                    .chunks_exact(2)
                    .map(|c| u16::from_le_bytes([c[0], c[1]]))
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
        let _ = RegCloseKey(hk);
    }
}

pub fn list_startup_items() -> Vec<StartupItem> {
    let mut items = Vec::new();
    read_run_scope(HKEY_CURRENT_USER, StartupScope::CurrentUser, &mut items);
    read_run_scope(HKEY_LOCAL_MACHINE, StartupScope::LocalMachine, &mut items);
    items.sort_by(|a, b| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()));
    items
}

/// Toggle enabled/disabled status via Windows native `StartupApproved\Run` binary value (non-destructive).
pub fn set_startup_enabled(item: &StartupItem, enable: bool) -> bool {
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
