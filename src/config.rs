//! Pinned-app config persisted to `%APPDATA%\WinBarA\config.json` with one-time v2 Taskband migration.

use std::path::PathBuf;

const CONFIG_VERSION: u64 = 2;

pub struct Config {
    pub pinned: Vec<String>,
}

impl Config {
    fn path() -> Option<PathBuf> {
        let base = std::env::var_os("APPDATA")?;
        let dir = PathBuf::from(base).join("WinBarA");
        let _ = std::fs::create_dir_all(&dir);
        Some(dir.join("config.json"))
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
