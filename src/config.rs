//! Pinned-app & appearance config (`config.json` v3, backwards-compatible with v2),
//! portable-mode data directory resolution, and Windows autostart helpers.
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

const CONFIG_VERSION: u64 = 3;
const MIN_COMPAT_VERSION: u64 = 2;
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

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum ThemeMode {
    #[default]
    Auto,
    Light,
    Dark,
}

impl ThemeMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }

    pub fn from_str(s: &str) -> Self {
        match s.to_ascii_lowercase().as_str() {
            "light" => Self::Light,
            "dark" => Self::Dark,
            _ => Self::Auto,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GlassSettings {
    /// Base interior frost for Dock & Right Status Capsule (`0.0..=1.0`; Flyouts boost automatically).
    pub frost_strength: f32,
    /// Optical rolled-edge bevel refraction multiplier (`0.35..=1.80`).
    pub bevel_scale: f32,
    /// Capsule overall opacity (`0.40..=1.00`).
    pub plate_alpha: f32,
    /// Grounded ambient shadow opacity multiplier (`0.00..=1.50`).
    pub shadow_alpha: f32,
    /// Moving cursor optical lens strength multiplier (`0.00..=1.50`).
    pub lens_strength: f32,
    /// Light / dark ink & glass tint mode.
    pub theme_mode: ThemeMode,
}

impl Default for GlassSettings {
    fn default() -> Self {
        Self {
            frost_strength: 0.16,
            bevel_scale: 1.0,
            plate_alpha: 0.98,
            shadow_alpha: 1.0,
            lens_strength: 1.0,
            theme_mode: ThemeMode::Auto,
        }
    }
}

impl GlassSettings {
    pub fn sanitize(&mut self) {
        self.frost_strength = finite_clamp(self.frost_strength, 0.0, 1.0, 0.16);
        self.bevel_scale = finite_clamp(self.bevel_scale, 0.35, 1.80, 1.0);
        self.plate_alpha = finite_clamp(self.plate_alpha, 0.40, 1.0, 0.98);
        self.shadow_alpha = finite_clamp(self.shadow_alpha, 0.0, 1.50, 1.0);
        self.lens_strength = finite_clamp(self.lens_strength, 0.0, 1.50, 1.0);
    }

    pub fn resolve_dark(self, auto_dark: bool) -> bool {
        match self.theme_mode {
            ThemeMode::Auto => auto_dark,
            ThemeMode::Light => false,
            ThemeMode::Dark => true,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DockSettings {
    /// Bottom glass plate height in DIPs (`42.0..=68.0`).
    pub plate_height_dip: f32,
    /// Bottom glass plate corner radius in DIPs (`8.0..=32.0`).
    pub plate_radius_dip: f32,
    /// Base app icon size in DIPs (`26.0..=48.0`).
    pub icon_size_dip: f32,
    /// Hover magnification scale (`1.00..=1.35`).
    pub hover_scale: f32,
    /// Automatically hide Dock & release AppBar when a fullscreen app is foreground.
    pub auto_hide_fullscreen: bool,
}

impl Default for DockSettings {
    fn default() -> Self {
        Self {
            plate_height_dip: 52.0,
            plate_radius_dip: 20.0,
            icon_size_dip: 36.0,
            hover_scale: 1.14,
            auto_hide_fullscreen: true,
        }
    }
}

impl DockSettings {
    pub fn sanitize(&mut self) {
        self.plate_height_dip = finite_clamp(self.plate_height_dip, 42.0, 68.0, 52.0);
        let max_r = (self.plate_height_dip * 0.5).min(32.0);
        self.plate_radius_dip = finite_clamp(self.plate_radius_dip, 8.0, max_r, 20.0);
        let max_icon = (self.plate_height_dip - 8.0).clamp(26.0, 48.0);
        self.icon_size_dip = finite_clamp(self.icon_size_dip, 26.0, max_icon, 36.0);
        self.hover_scale = finite_clamp(self.hover_scale, 1.0, 1.35, 1.14);
    }

    pub fn reserve_dip(self) -> f32 {
        self.plate_height_dip + 14.0
    }

    pub fn slot_dip(self) -> f32 {
        self.icon_size_dip + 6.0
    }
}

fn finite_clamp(v: f32, lo: f32, hi: f32, fallback: f32) -> f32 {
    if v.is_finite() {
        v.clamp(lo, hi)
    } else {
        fallback
    }
}

#[derive(Clone, Debug)]
pub struct Config {
    pub pinned: Vec<String>,
    pub glass: GlassSettings,
    pub dock: DockSettings,
}

impl Config {
    pub fn path() -> Option<PathBuf> {
        Some(data_dir()?.join("config.json"))
    }

    pub fn parse_json(raw: &str) -> Option<(u64, Self)> {
        let val = serde_json::from_str::<serde_json::Value>(raw).ok()?;
        let ver = val.get("version").and_then(|v| v.as_u64()).unwrap_or(1);
        if ver < MIN_COMPAT_VERSION {
            return None;
        }
        let pinned: Vec<String> = val
            .get("pinned")
            .and_then(|v| v.as_array())?
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .filter(|s| !s.is_empty())
            .collect();
        if pinned.is_empty() {
            return None;
        }

        let mut glass = GlassSettings::default();
        if let Some(g) = val.get("glass").and_then(|v| v.as_object()) {
            if let Some(x) = g.get("frost_strength").and_then(|v| v.as_f64()) {
                glass.frost_strength = x as f32;
            }
            if let Some(x) = g.get("bevel_scale").and_then(|v| v.as_f64()) {
                glass.bevel_scale = x as f32;
            }
            if let Some(x) = g.get("plate_alpha").and_then(|v| v.as_f64()) {
                glass.plate_alpha = x as f32;
            }
            if let Some(x) = g.get("shadow_alpha").and_then(|v| v.as_f64()) {
                glass.shadow_alpha = x as f32;
            }
            if let Some(x) = g.get("lens_strength").and_then(|v| v.as_f64()) {
                glass.lens_strength = x as f32;
            }
            if let Some(s) = g.get("theme_mode").and_then(|v| v.as_str()) {
                glass.theme_mode = ThemeMode::from_str(s);
            }
        }
        glass.sanitize();

        let mut dock = DockSettings::default();
        if let Some(d) = val.get("dock").and_then(|v| v.as_object()) {
            if let Some(x) = d.get("plate_height_dip").and_then(|v| v.as_f64()) {
                dock.plate_height_dip = x as f32;
            }
            if let Some(x) = d.get("plate_radius_dip").and_then(|v| v.as_f64()) {
                dock.plate_radius_dip = x as f32;
            }
            if let Some(x) = d.get("icon_size_dip").and_then(|v| v.as_f64()) {
                dock.icon_size_dip = x as f32;
            }
            if let Some(x) = d.get("hover_scale").and_then(|v| v.as_f64()) {
                dock.hover_scale = x as f32;
            }
            if let Some(b) = d.get("auto_hide_fullscreen").and_then(|v| v.as_bool()) {
                dock.auto_hide_fullscreen = b;
            }
        }
        dock.sanitize();

        Some((ver, Self { pinned, glass, dock }))
    }

    pub fn load(default_pinned: impl FnOnce() -> Vec<String>) -> Self {
        if let Some(p) = Self::path() {
            if let Ok(raw) = std::fs::read_to_string(&p) {
                if let Some((ver, cfg)) = Self::parse_json(&raw) {
                    if ver < CONFIG_VERSION {
                        cfg.save();
                    }
                    return cfg;
                }
            }
        }
        let cfg = Self {
            pinned: default_pinned(),
            glass: GlassSettings::default(),
            dock: DockSettings::default(),
        };
        cfg.save();
        cfg
    }

    pub fn reset_appearance_defaults(&mut self) {
        self.glass = GlassSettings::default();
        self.dock = DockSettings::default();
    }

    pub fn to_json_pretty(&self) -> Option<String> {
        let mut glass = self.glass;
        glass.sanitize();
        let mut dock = self.dock;
        dock.sanitize();
        let val = serde_json::json!({
            "version": CONFIG_VERSION,
            "pinned": self.pinned,
            "glass": {
                "frost_strength": glass.frost_strength,
                "bevel_scale": glass.bevel_scale,
                "plate_alpha": glass.plate_alpha,
                "shadow_alpha": glass.shadow_alpha,
                "lens_strength": glass.lens_strength,
                "theme_mode": glass.theme_mode.as_str(),
            },
            "dock": {
                "plate_height_dip": dock.plate_height_dip,
                "plate_radius_dip": dock.plate_radius_dip,
                "icon_size_dip": dock.icon_size_dip,
                "hover_scale": dock.hover_scale,
                "auto_hide_fullscreen": dock.auto_hide_fullscreen,
            },
        });
        serde_json::to_string_pretty(&val).ok()
    }

    pub fn save(&self) {
        let Some(p) = Self::path() else { return };
        let Some(text) = self.to_json_pretty() else { return };
        // Atomic write via sibling temp file to prevent truncated config on crash/power loss
        let tmp = p.with_extension("json.tmp");
        if std::fs::write(&tmp, &text).is_ok() {
            if std::fs::rename(&tmp, &p).is_err() {
                let _ = std::fs::write(&p, &text);
                let _ = std::fs::remove_file(&tmp);
            }
        } else {
            let _ = std::fs::write(&p, &text);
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

    #[test]
    fn parses_legacy_v2_config_with_default_v3_settings() {
        let raw = r#"{"version": 2, "pinned": ["C:\\Windows\\explorer.exe"]}"#;
        let (ver, cfg) = Config::parse_json(raw).expect("v2 config should parse");
        assert_eq!(ver, 2);
        assert_eq!(cfg.pinned, vec!["C:\\Windows\\explorer.exe"]);
        assert_eq!(cfg.glass, GlassSettings::default());
        assert_eq!(cfg.dock, DockSettings::default());
    }

    #[test]
    fn v3_roundtrip_and_sanitization_clamp_out_of_range_values() {
        let raw = r#"{
            "version": 3,
            "pinned": ["shell:AppsFolder\\MSEdge"],
            "glass": { "frost_strength": 9.9, "bevel_scale": -2.0, "plate_alpha": 0.1, "shadow_alpha": 5.0, "lens_strength": 0.75, "theme_mode": "dark" },
            "dock": { "plate_height_dip": 999.0, "plate_radius_dip": 2.0, "icon_size_dip": 100.0, "hover_scale": 3.0, "auto_hide_fullscreen": false }
        }"#;
        let (ver, cfg) = Config::parse_json(raw).expect("v3 config should parse");
        assert_eq!(ver, 3);
        assert_eq!(cfg.glass.frost_strength, 1.0);
        assert_eq!(cfg.glass.bevel_scale, 0.35);
        assert_eq!(cfg.glass.plate_alpha, 0.40);
        assert_eq!(cfg.glass.shadow_alpha, 1.50);
        assert_eq!(cfg.glass.lens_strength, 0.75);
        assert_eq!(cfg.glass.theme_mode, ThemeMode::Dark);
        assert_eq!(cfg.dock.plate_height_dip, 68.0);
        assert_eq!(cfg.dock.plate_radius_dip, 8.0);
        assert_eq!(cfg.dock.icon_size_dip, 48.0);
        assert_eq!(cfg.dock.hover_scale, 1.35);
        assert!(!cfg.dock.auto_hide_fullscreen);

        let serialized = cfg.to_json_pretty().expect("serialize v3");
        let (ver2, cfg2) = Config::parse_json(&serialized).expect("reparse v3");
        assert_eq!(ver2, 3);
        assert_eq!(cfg2.glass, cfg.glass);
        assert_eq!(cfg2.dock, cfg.dock);
    }
}
