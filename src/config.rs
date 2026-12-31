//! Pinned-app config, portable-mode data directory resolution, and Windows autostart helpers.
//!
//! Data directory rules:
//! - Portable mode (active when `--portable` is passed OR `portable.flag` / `data\config.json` exists
//!   next to the executable): `<exe_dir>\data\`
//! - Standard / installed mode: `%APPDATA%\WinBarA\`

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use windows::core::{w, PCWSTR};
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW, HKEY,
    HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ,
};

const CONFIG_VERSION: u64 = 2;
const RUN_SUBKEY: PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Run");
const RUN_VALUE: PCWSTR = w!("MacDock");

static PORTABLE_CLI_FLAG: OnceLock<bool> = OnceLock::new();

pub fn enable_portable_mode() {
    let _ = PORTABLE_CLI_FLAG.set(true);
}

fn exe_dir() -> Option<PathBuf> {
    std::env::current_exe().ok()?.parent().map(Path::to_path_buf)
}

fn is_portable_dir(dir: &Path) -> bool {
    dir.join("portable.flag").is_file() || dir.join("data").join("config.json").is_file()
}

pub fn is_portable_mode() -> bool {
    if PORTABLE_CLI_FLAG.get().copied().unwrap_or(false) {
        return true;
    }
    exe_dir().is_some_and(|d| is_portable_dir(&d))
}

fn resolve_data_dir(portable: bool, exe_parent: Option<&Path>, appdata: Option<&Path>) -> Option<PathBuf> {
    if portable {
        if let Some(dir) = exe_parent {
            return Some(dir.join("data"));
        }
    }
    appdata.map(|base| base.join("WinBarA"))
}

pub fn data_dir() -> Option<PathBuf> {
    let exe_parent = exe_dir();
    let appdata = std::env::var_os("APPDATA").map(PathBuf::from);
    let dir = resolve_data_dir(is_portable_mode(), exe_parent.as_deref(), appdata.as_deref())?;
    let _ = std::fs::create_dir_all(&dir);
    Some(dir)
}

pub fn is_autostart_enabled() -> bool {
    unsafe {
        let mut hkey = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, RUN_SUBKEY, Some(0), KEY_READ, &mut hkey).is_err() {
            return false;
        }
        let mut len = 0u32;
        let exists = RegQueryValueExW(hkey, RUN_VALUE, None, None, None, Some(&mut len)).is_ok() && len > 2;
        let _ = RegCloseKey(hkey);
        exists
    }
}

pub fn set_autostart_enabled(enable: bool) -> bool {
    unsafe {
        let mut hkey = HKEY::default();
        if RegCreateKeyExW(
            HKEY_CURRENT_USER,
            RUN_SUBKEY,
            Some(0),
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &mut hkey,
            None,
        )
        .is_err()
        {
            return false;
        }
        let ok = if enable {
            if let Ok(exe) = std::env::current_exe() {
                let mut cmd = format!("\"{}\"", exe.display());
                if PORTABLE_CLI_FLAG.get().copied().unwrap_or(false)
                    && !exe.parent().is_some_and(is_portable_dir)
                {
                    cmd.push_str(" --portable");
                }
                let wide: Vec<u16> = cmd.encode_utf16().chain(Some(0)).collect();
                let bytes = std::slice::from_raw_parts(wide.as_ptr() as *const u8, wide.len() * 2);
                RegSetValueExW(hkey, RUN_VALUE, Some(0), REG_SZ, Some(bytes)).is_ok()
            } else {
                false
            }
        } else {
            let _ = RegDeleteValueW(hkey, RUN_VALUE);
            true
        };
        let _ = RegCloseKey(hkey);
        ok
    }
}

pub struct Config {
    pub pinned: Vec<String>,
}

impl Config {
    fn path() -> Option<PathBuf> {
        Some(data_dir()?.join("config.json"))
    }

    pub fn load(default_pinned: impl FnOnce() -> Vec<String>) -> Self {
        if let Some(p) = Self::path() {
            if let Ok(raw) = std::fs::read_to_string(&p) {
                if let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) {
                    let ver = val.get("version").and_then(|v| v.as_u64()).unwrap_or(1);
                    if ver >= CONFIG_VERSION {
                        if let Some(arr) = val.get("pinned").and_then(|v| v.as_array()) {
                            let list: Vec<String> = arr
                                .iter()
                                .filter_map(|v| v.as_str().map(str::to_string))
                                .filter(|s| !s.is_empty())
                                .collect();
                            if !list.is_empty() {
                                return Self { pinned: list };
                            }
                        }
                    }
                }
            }
        }
        // First run or one-time migration from v1 (.lnk-only) to v2 (full Taskband\Favorites + UWP)
        let cfg = Self {
            pinned: default_pinned(),
        };
        cfg.save();
        cfg
    }

    pub fn save(&self) {
        let Some(p) = Self::path() else { return };
        let val = serde_json::json!({
            "version": CONFIG_VERSION,
            "pinned": self.pinned,
        });
        if let Ok(text) = serde_json::to_string_pretty(&val) {
            let _ = std::fs::write(p, text);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_data_dir_switches_cleanly_between_portable_and_appdata() {
        let exe = Path::new(r"C:\Portable\MacDock");
        let appdata = Path::new(r"C:\Users\Demo\AppData\Roaming");
        assert_eq!(
            resolve_data_dir(true, Some(exe), Some(appdata)),
            Some(PathBuf::from(r"C:\Portable\MacDock\data"))
        );
        assert_eq!(
            resolve_data_dir(false, Some(exe), Some(appdata)),
            Some(PathBuf::from(r"C:\Users\Demo\AppData\Roaming\WinBarA"))
        );
    }
}
