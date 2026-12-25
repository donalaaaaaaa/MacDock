//! Reversible HKCU registry suppression policies and crash-safe JSON backup store.

use super::*;

// ------------------------------------------------------------------ Reversible HKCU Policy Suppression

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PolicyGroup {
    Takeover,
    Guardian,
}

pub(super) struct RegPolicy {
    key_id: &'static str,
    group: PolicyGroup,
    subkey: &'static str,
    value_name: &'static str,
    desired: u32,
}

pub(super) const HKCU_POLICIES: &[RegPolicy] = &[
    // Unbind Windows Snipping Tool from PrtSc while MacDock shell takeover owns PrtSc
    RegPolicy {
        key_id: "PrintScreenKeyForSnippingEnabled",
        group: PolicyGroup::Takeover,
        subkey: r"Control Panel\Keyboard",
        value_name: "PrintScreenKeyForSnippingEnabled",
        desired: 0,
    },
    // Prevent Windows 11 Widgets (Edge WebView2) from auto-launching in the background
    RegPolicy {
        key_id: "TaskbarDa",
        group: PolicyGroup::Guardian,
        subkey: r"Software\Microsoft\Windows\CurrentVersion\Explorer\Advanced",
        value_name: "TaskbarDa",
        desired: 0,
    },
    // Prevent SearchHost from warming Bing WebView2 suggestions in the background
    RegPolicy {
        key_id: "BingSearchEnabled",
        group: PolicyGroup::Guardian,
        subkey: r"Software\Microsoft\Windows\CurrentVersion\Search",
        value_name: "BingSearchEnabled",
        desired: 0,
    },
    // Disable background residency for Microsoft Snipping Tool (ScreenSketch UWP)
    RegPolicy {
        key_id: "ScreenSketchBgDisabled",
        group: PolicyGroup::Guardian,
        subkey: r"Software\Microsoft\Windows\CurrentVersion\BackgroundAccessApplications\Microsoft.ScreenSketch_8wekyb3d8bbwe",
        value_name: "Disabled",
        desired: 1,
    },
    RegPolicy {
        key_id: "ScreenSketchBgDisabledByUser",
        group: PolicyGroup::Guardian,
        subkey: r"Software\Microsoft\Windows\CurrentVersion\BackgroundAccessApplications\Microsoft.ScreenSketch_8wekyb3d8bbwe",
        value_name: "DisabledByUser",
        desired: 1,
    },
];

pub(super) trait PolicyStore {
    fn read_dword(&self, subkey: &str, name: &str) -> Option<u32>;
    fn write_dword(&mut self, subkey: &str, name: &str, value: u32);
    fn delete_value(&mut self, subkey: &str, name: &str);
}

struct HkcuStore;

impl PolicyStore for HkcuStore {
    fn read_dword(&self, subkey: &str, name: &str) -> Option<u32> {
        read_hkcu_dword(subkey, name)
    }

    fn write_dword(&mut self, subkey: &str, name: &str, value: u32) {
        write_hkcu_dword(subkey, name, value);
    }

    fn delete_value(&mut self, subkey: &str, name: &str) {
        delete_hkcu_value(subkey, name);
    }
}

static BACKUP_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

pub(super) fn backup_path() -> String {
    format!("{}\\win_policy_backup.json", crate::config::dir())
}

/// Atomically persist an integer system setting into `win_policy_backup.json` if not already recorded,
/// so `--restore` and cross-thread panic hooks can restore the user's exact pre-MacDock value.
pub fn backup_save_once_i64(key: &str, value: i64) {
    let _g = BACKUP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let bp = backup_path();
    let path = Path::new(&bp);
    let mut map = load_backup_map(path);
    if !map.contains_key(key) {
        map.insert(key.to_string(), json!(value));
        write_backup_atomic(path, &map);
    }
}

/// Atomically read and remove a persisted integer setting from `win_policy_backup.json`.
pub fn backup_take_i64(key: &str) -> Option<i64> {
    let _g = BACKUP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let bp = backup_path();
    let path = Path::new(&bp);
    let mut map = load_backup_map(path);
    let val = map.remove(key).and_then(|v| v.as_i64());
    if val.is_some() {
        if map.is_empty() {
            let _ = std::fs::remove_file(path);
        } else {
            write_backup_atomic(path, &map);
        }
    }
    val
}

fn wide_z(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn read_hkcu_dword(subkey: &str, name: &str) -> Option<u32> {
    unsafe {
        let sk = wide_z(subkey);
        let vn = wide_z(name);
        let mut hkey = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, PCWSTR(sk.as_ptr()), 0, KEY_READ, &mut hkey).is_err() {
            return None;
        }
        let mut val = 0u32;
        let mut len = size_of::<u32>() as u32;
        let mut kind = REG_VALUE_TYPE::default();
        let ok = RegQueryValueExW(
            hkey,
            PCWSTR(vn.as_ptr()),
            None,
            Some(&mut kind),
            Some(&mut val as *mut u32 as *mut u8),
            Some(&mut len),
        )
        .is_ok()
            && kind == REG_DWORD;
        let _ = RegCloseKey(hkey);
        ok.then_some(val)
    }
}

fn write_hkcu_dword(subkey: &str, name: &str, value: u32) {
    unsafe {
        let sk = wide_z(subkey);
        let vn = wide_z(name);
        let mut hkey = HKEY::default();
        if RegCreateKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(sk.as_ptr()),
            0,
            PWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            None,
            &mut hkey,
            None,
        )
        .is_ok()
        {
            let bytes = value.to_le_bytes();
            let _ = RegSetValueExW(hkey, PCWSTR(vn.as_ptr()), 0, REG_DWORD, Some(&bytes));
            let _ = RegCloseKey(hkey);
        }
    }
}

fn delete_hkcu_value(subkey: &str, name: &str) {
    unsafe {
        let sk = wide_z(subkey);
        let vn = wide_z(name);
        let mut hkey = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, PCWSTR(sk.as_ptr()), 0, KEY_WRITE, &mut hkey).is_ok() {
            let _ = RegDeleteValueW(hkey, PCWSTR(vn.as_ptr()));
            let _ = RegCloseKey(hkey);
        }
    }
}

fn write_backup_atomic(path: &Path, map: &serde_json::Map<String, Value>) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let Ok(s) = serde_json::to_string_pretty(&Value::Object(map.clone())) else { return };
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, s).is_ok() {
        if std::fs::rename(&tmp, path).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    }
}

fn load_backup_map(path: &Path) -> serde_json::Map<String, Value> {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return serde_json::Map::new();
    };
    match serde_json::from_str::<Value>(&raw) {
        Ok(Value::Object(map)) => map,
        _ => serde_json::Map::new(),
    }
}

pub(super) fn apply_policies_with(store: &mut dyn PolicyStore, bp: &Path, groups: &[PolicyGroup]) {
    let mut map = load_backup_map(bp);
    let mut dirty = !bp.exists();
    for p in HKCU_POLICIES.iter().filter(|p| groups.contains(&p.group)) {
        // Merge only missing key_ids so already-recorded pre-MacDock values are never overwritten.
        if !map.contains_key(p.key_id) {
            match store.read_dword(p.subkey, p.value_name) {
                Some(v) => {
                    map.insert(p.key_id.to_string(), json!(v));
                }
                None => {
                    map.insert(p.key_id.to_string(), Value::Null);
                }
            }
            dirty = true;
        }
    }
    if dirty {
        write_backup_atomic(bp, &map);
    }
    for p in HKCU_POLICIES.iter().filter(|p| groups.contains(&p.group)) {
        store.write_dword(p.subkey, p.value_name, p.desired);
    }
}

pub(super) fn restore_policies_with(store: &mut dyn PolicyStore, bp: &Path, groups: &[PolicyGroup]) {
    let Ok(raw) = std::fs::read_to_string(bp) else { return };
    let Ok(Value::Object(mut map)) = serde_json::from_str::<Value>(&raw) else { return };
    let mut changed = false;
    for p in HKCU_POLICIES.iter().filter(|p| groups.contains(&p.group)) {
        if let Some(orig) = map.remove(p.key_id) {
            changed = true;
            match orig {
                Value::Number(n) => {
                    if let Some(v) = n.as_u64() {
                        store.write_dword(p.subkey, p.value_name, v as u32);
                    }
                }
                Value::Null => store.delete_value(p.subkey, p.value_name),
                _ => {}
            }
        }
    }
    if map.is_empty() {
        let _ = std::fs::remove_file(bp);
    } else if changed {
        write_backup_atomic(bp, &map);
    }
}

pub(super) fn apply_policy_group(group: PolicyGroup) {
    let flag = match group {
        PolicyGroup::Takeover => &TAKEOVER_POLICIES_APPLIED,
        PolicyGroup::Guardian => &GUARDIAN_POLICIES_APPLIED,
    };
    if flag.swap(true, Ordering::AcqRel) {
        return;
    }
    let _g = BACKUP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let bp = backup_path();
    let mut store = HkcuStore;
    apply_policies_with(&mut store, Path::new(&bp), &[group]);
}

pub(super) fn restore_policy_group(group: PolicyGroup) {
    match group {
        PolicyGroup::Takeover => TAKEOVER_POLICIES_APPLIED.store(false, Ordering::Release),
        PolicyGroup::Guardian => GUARDIAN_POLICIES_APPLIED.store(false, Ordering::Release),
    }
    let _g = BACKUP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let bp = backup_path();
    let mut store = HkcuStore;
    restore_policies_with(&mut store, Path::new(&bp), &[group]);
}

/// Apply reversible per-user HKCU policies, saving exact original values first.
#[allow(dead_code)]
pub fn apply_policies() {
    if ENABLE_HOTKEYS.load(Ordering::Relaxed) {
        apply_policy_group(PolicyGroup::Takeover);
    }
    if ENABLE_GUARDIAN.load(Ordering::Relaxed) {
        apply_policy_group(PolicyGroup::Guardian);
    }
}

/// Restore exact original per-user HKCU values from backup (called on exit, toggle-off, and `--restore`).
pub fn restore_policies() {
    TAKEOVER_POLICIES_APPLIED.store(false, Ordering::Release);
    GUARDIAN_POLICIES_APPLIED.store(false, Ordering::Release);
    let _g = BACKUP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let bp = backup_path();
    let mut store = HkcuStore;
    restore_policies_with(&mut store, Path::new(&bp), &[PolicyGroup::Takeover, PolicyGroup::Guardian]);
}

