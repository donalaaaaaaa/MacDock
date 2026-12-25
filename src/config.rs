//! Persistent configuration stored in `%APPDATA%\MacDock-Preview-V2\config.json`.
//! Unknown keys from older or newer builds survive save/load via `extra`.

use serde_json::{json, Map, Value};

pub const APPS_ITEM: &str = "macdock:apps";
pub const ICON_SIZE: (f64, f64) = (24.0, 96.0);
pub const MAGNIFY: (f64, f64) = (1.0, 2.5);
pub const GENIE_MS: (f64, f64) = (150.0, 1000.0);
pub const HIDE_DELAY_MS: (f64, f64) = (0.0, 2000.0);
pub const SPEED: (f64, f64) = (0.25, 4.0);
pub const DOCK_GAP: (f64, f64) = (0.0, 24.0);
pub const DEFAULT_MAX_AUTO_PINNED: usize = 10;
pub const MAX_AUTO_PINNED: (usize, usize) = (2, 20);
pub const POSITIONS: [&str; 3] = ["left", "bottom", "right"];
pub const TINTS: [&str; 5] = ["none", "auto", "dark", "light", "color"];
pub const TINT_COLORS: [&str; 5] = ["blue", "purple", "pink", "orange", "green"];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DockEdge {
    Left,
    Bottom,
    Right,
}

impl DockEdge {
    pub fn parse(s: &str) -> Self {
        match s {
            "left" => Self::Left,
            "right" => Self::Right,
            _ => Self::Bottom,
        }
    }

    pub fn vertical(self) -> bool {
        !matches!(self, Self::Bottom)
    }
}

pub fn icon_cross(edge: DockEdge, outer: f64, pad: f64, size: f64, bounce: f64) -> f64 {
    match edge {
        DockEdge::Left => outer + pad + bounce,
        DockEdge::Right | DockEdge::Bottom => outer - pad - size - bounce,
    }
}

pub const CONFIG_VERSION: u64 = 2;

#[derive(Clone)]
pub struct Config {
    pub pinned: Vec<String>,
    pub icon_size: f64,
    pub magnify: f64,
    pub dock_gap: f64,
    pub dock_position: String,
    pub hide_taskbar: bool,
    pub menu_bar: bool,
    pub genie: bool,
    pub dock_transparent: bool,
    pub icon_tiles: bool,
    pub auto_hide: bool,
    pub badges: bool,
    pub tray_icons: bool,
    pub menu_bar_solid: bool,
    pub icon_overrides: Map<String, Value>,
    pub recent: Vec<Value>,
    pub show_recents: bool,
    pub window_preview: bool,
    pub spotlight_hotkey: bool,
    pub downloads_stack: bool,
    pub battery_percent: bool,
    pub secondary_docks: bool,
    pub app_switcher: bool,
    pub switcher_this_screen: bool,
    pub switcher_per_window: bool,
    pub alt_backtick: bool,
    pub genie_ms: f64,
    pub magnify_speed: f64,
    pub hide_delay_ms: f64,
    pub hide_speed: f64,
    pub reduce_motion: bool,
    pub live_glass: bool,
    pub launch_bounce: bool,
    pub attention_repeat: bool,
    pub dock_tint: String,
    pub dock_tint_color: String,
    pub dock_tint_strength: f64,
    pub language: String,
    pub interface_font: String,
    pub fullscreen_reveal: bool,
    pub window_dots: bool,
    pub click_cycles: bool,
    pub menu_bar_fullscreen: bool,
    pub menu_bar_hide_menus: bool,
    pub hidden_menus: Vec<String>,
    pub max_auto_pinned: usize,
    pub win_shell_takeover: bool,
    pub win_memory_guardian: bool,
    pub rust_clipboard: bool,
    pub rust_osd: bool,
    extra: Map<String, Value>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            pinned: vec![
                "shell:AppsFolder\\Microsoft.Windows.Explorer".into(),
                APPS_ITEM.into(),
                "shell:AppsFolder\\Microsoft.WindowsTerminal_8wekyb3d8bbwe!App".into(),
                "shell:AppsFolder\\windows.immersivecontrolpanel_cw5n1h2txyewy!microsoft.windows.immersivecontrolpanel".into(),
            ],
            icon_size: 40.0,
            magnify: 1.50,
            dock_gap: 6.0,
            dock_position: "bottom".into(),
            hide_taskbar: true,
            menu_bar: true,
            genie: true,
            dock_transparent: false,
            icon_tiles: false,
            auto_hide: false,
            badges: true,
            tray_icons: true,
            menu_bar_solid: true,
            icon_overrides: Map::new(),
            recent: Vec::new(),
            show_recents: true,
            window_preview: true,
            spotlight_hotkey: true,
            downloads_stack: true,
            battery_percent: false,
            secondary_docks: false,
            app_switcher: true,
            switcher_this_screen: false,
            switcher_per_window: false,
            alt_backtick: true,
            genie_ms: 340.0,
            magnify_speed: 1.0,
            hide_delay_ms: 450.0,
            hide_speed: 1.0,
            reduce_motion: false,
            live_glass: true,
            launch_bounce: true,
            attention_repeat: false,
            dock_tint: "none".into(),
            dock_tint_color: "blue".into(),
            dock_tint_strength: 0.40,
            language: "auto".into(),
            interface_font: "auto".into(),
            fullscreen_reveal: false,
            window_dots: false,
            click_cycles: false,
            menu_bar_fullscreen: false,
            menu_bar_hide_menus: false,
            hidden_menus: Vec::new(),
            max_auto_pinned: DEFAULT_MAX_AUTO_PINNED,
            win_shell_takeover: true,
            win_memory_guardian: true,
            rust_clipboard: true,
            rust_osd: true,
            extra: Map::new(),
        }
    }
}

pub fn dir() -> String {
    let base = std::env::var("APPDATA").unwrap_or_else(|_| ".".into());
    format!("{base}\\MacDock-Preview-V2")
}

fn path() -> String {
    format!("{}\\config.json", dir())
}

pub fn switcher_this_screen() -> bool {
    read_bool_key("SwitcherThisScreen", false)
}

pub fn switcher_per_window() -> bool {
    read_bool_key("SwitcherPerWindow", false)
}

fn read_bool_key(key: &str, default: bool) -> bool {
    std::fs::read_to_string(path())
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v.get(key)?.as_bool())
        .unwrap_or(default)
}

fn get_f64(m: &Map<String, Value>, k: &str, def: f64, (lo, hi): (f64, f64)) -> f64 {
    m.get(k).and_then(Value::as_f64).unwrap_or(def).clamp(lo, hi)
}

fn get_bool(m: &Map<String, Value>, k: &str, def: bool) -> bool {
    m.get(k).and_then(Value::as_bool).unwrap_or(def)
}

fn get_str(m: &Map<String, Value>, k: &str, def: &str) -> String {
    m.get(k).and_then(Value::as_str).unwrap_or(def).to_string()
}

fn parse_hex_color(s: &str) -> Option<(u8, u8, u8)> {
    let hex = s.strip_prefix('#')?;
    if hex.len() != 6 {
        return None;
    }
    Some((
        u8::from_str_radix(&hex[0..2], 16).ok()?,
        u8::from_str_radix(&hex[2..4], 16).ok()?,
        u8::from_str_radix(&hex[4..6], 16).ok()?,
    ))
}

impl Config {
    pub fn load() -> Self {
        let mut cfg = Self::default();
        let Ok(raw) = std::fs::read_to_string(path()) else {
            cfg.pinned = crate::shell::discover_default_pinned(cfg.max_auto_pinned);
            cfg.save();
            return cfg;
        };
        let Ok(Value::Object(mut m)) = serde_json::from_str::<Value>(&raw) else {
            return cfg;
        };
        if let Some(arr) = m.remove("Pinned").and_then(|v| v.as_array().cloned()) {
            cfg.pinned = arr.into_iter().filter_map(|v| v.as_str().map(String::from)).collect();
        }
        cfg.icon_size = get_f64(&m, "IconSize", cfg.icon_size, ICON_SIZE);
        cfg.magnify = get_f64(&m, "Magnify", cfg.magnify, MAGNIFY);
        cfg.dock_gap = get_f64(&m, "DockGap", cfg.dock_gap, DOCK_GAP);
        cfg.dock_position = get_str(&m, "DockPosition", &cfg.dock_position);
        cfg.hide_taskbar = get_bool(&m, "HideTaskbar", cfg.hide_taskbar);
        cfg.menu_bar = get_bool(&m, "MenuBar", cfg.menu_bar);
        cfg.genie = get_bool(&m, "Genie", cfg.genie);
        cfg.dock_transparent = get_bool(&m, "DockTransparent", cfg.dock_transparent);
        cfg.icon_tiles = get_bool(&m, "IconTiles", cfg.icon_tiles);
        cfg.auto_hide = get_bool(&m, "AutoHide", cfg.auto_hide);
        cfg.badges = get_bool(&m, "Badges", cfg.badges);
        cfg.tray_icons = get_bool(&m, "TrayIcons", cfg.tray_icons);
        cfg.menu_bar_solid = get_bool(&m, "MenuBarSolid", cfg.menu_bar_solid);
        if let Some(Value::Object(ov)) = m.remove("IconOverrides") {
            cfg.icon_overrides = ov;
        }
        if let Some(Value::Array(rec)) = m.remove("Recent") {
            cfg.recent = rec;
        }
        cfg.show_recents = get_bool(&m, "ShowRecents", cfg.show_recents);
        cfg.window_preview = get_bool(&m, "WindowFan", cfg.window_preview);
        cfg.spotlight_hotkey = get_bool(&m, "SpotlightHotkey", cfg.spotlight_hotkey);
        cfg.downloads_stack = get_bool(&m, "DownloadsStack", cfg.downloads_stack);
        cfg.battery_percent = get_bool(&m, "BatteryPercent", cfg.battery_percent);
        cfg.secondary_docks = get_bool(&m, "SecondaryDocks", cfg.secondary_docks);
        cfg.app_switcher = get_bool(&m, "AppSwitcher", cfg.app_switcher);
        cfg.switcher_this_screen = get_bool(&m, "SwitcherThisScreen", cfg.switcher_this_screen);
        cfg.switcher_per_window = get_bool(&m, "SwitcherPerWindow", cfg.switcher_per_window);
        cfg.alt_backtick = get_bool(&m, "AltBacktick", cfg.alt_backtick);
        cfg.genie_ms = get_f64(&m, "GenieMs", cfg.genie_ms, GENIE_MS);
        cfg.magnify_speed = get_f64(&m, "MagnifySpeed", cfg.magnify_speed, SPEED);
        cfg.hide_delay_ms = get_f64(&m, "HideDelayMs", cfg.hide_delay_ms, HIDE_DELAY_MS);
        cfg.hide_speed = get_f64(&m, "HideSpeed", cfg.hide_speed, SPEED);
        cfg.reduce_motion = get_bool(&m, "ReduceMotion", cfg.reduce_motion);
        cfg.live_glass = get_bool(&m, "LiveGlass", cfg.live_glass);
        cfg.launch_bounce = get_bool(&m, "LaunchBounce", cfg.launch_bounce);
        cfg.attention_repeat = get_bool(&m, "AttentionRepeat", cfg.attention_repeat);
        cfg.dock_tint = get_str(&m, "DockTint", &cfg.dock_tint);
        cfg.dock_tint_color = get_str(&m, "DockTintColor", &cfg.dock_tint_color);
        cfg.dock_tint_strength = get_f64(&m, "DockTintStrength", cfg.dock_tint_strength, (0.0, 1.0));
        cfg.language = get_str(&m, "Language", &cfg.language);
        cfg.interface_font = get_str(&m, "InterfaceFont", &cfg.interface_font);
        cfg.fullscreen_reveal = get_bool(&m, "FullscreenReveal", cfg.fullscreen_reveal);
        cfg.window_dots = get_bool(&m, "WindowDots", cfg.window_dots);
        cfg.click_cycles = get_bool(&m, "ClickCycles", cfg.click_cycles);
        cfg.menu_bar_fullscreen = get_bool(&m, "MenuBarFullscreen", cfg.menu_bar_fullscreen);
        cfg.menu_bar_hide_menus = get_bool(&m, "MenuBarHideMenus", cfg.menu_bar_hide_menus);
        if let Some(arr) = m.remove("HiddenMenus").and_then(|v| v.as_array().cloned()) {
            cfg.hidden_menus = arr.into_iter().filter_map(|v| v.as_str().map(String::from)).collect();
        }
        cfg.max_auto_pinned = m
            .get("MaxAutoPinned")
            .and_then(Value::as_u64)
            .map(|v| (v as usize).clamp(MAX_AUTO_PINNED.0, MAX_AUTO_PINNED.1))
            .unwrap_or(DEFAULT_MAX_AUTO_PINNED);
        cfg.win_shell_takeover = get_bool(&m, "WinShellTakeover", cfg.win_shell_takeover);
        cfg.win_memory_guardian = get_bool(&m, "WinMemoryGuardian", cfg.win_memory_guardian);
        cfg.rust_clipboard = get_bool(&m, "RustClipboard", cfg.rust_clipboard);
        cfg.rust_osd = get_bool(&m, "RustOsd", cfg.rust_osd);

        let version = m.get("ConfigVersion").and_then(Value::as_u64).unwrap_or(0);
        if version < CONFIG_VERSION {
            // Migrate pre-v51.1 configs: restore translucent Liquid Glass dock plate while keeping icons frameless.
            cfg.dock_transparent = false;
            cfg.icon_tiles = false;
        }

        // Preserve any unknown keys cleanly
        for k in [
            "ConfigVersion", "IconSize", "Magnify", "DockGap", "DockPosition", "HideTaskbar", "MenuBar", "Genie", "DockTransparent", "IconTiles",
            "AutoHide", "Badges", "TrayIcons", "MenuBarSolid", "ShowRecents", "WindowFan", "SpotlightHotkey",
            "DownloadsStack", "BatteryPercent", "SecondaryDocks", "AppSwitcher", "SwitcherThisScreen",
            "SwitcherPerWindow", "AltBacktick", "GenieMs", "MagnifySpeed", "HideDelayMs", "HideSpeed",
            "ReduceMotion", "LiveGlass", "LaunchBounce", "AttentionRepeat", "DockTint", "DockTintColor",
            "DockTintStrength", "Language", "InterfaceFont", "FullscreenReveal", "WindowDots", "ClickCycles",
            "MenuBarFullscreen", "MenuBarHideMenus", "MaxAutoPinned", "WinShellTakeover", "WinMemoryGuardian", "RustClipboard", "RustOsd",
        ] {
            m.remove(k);
        }
        cfg.extra = m;
        if version < CONFIG_VERSION {
            cfg.save();
        }
        cfg
    }

    pub fn save(&self) {
        let mut obj = self.extra.clone();
        let known = json!({
            "ConfigVersion": CONFIG_VERSION,
            "Pinned": self.pinned,
            "IconSize": self.icon_size,
            "Magnify": self.magnify,
            "DockGap": self.dock_gap,
            "DockPosition": self.dock_position,
            "HideTaskbar": self.hide_taskbar,
            "MenuBar": self.menu_bar,
            "Genie": self.genie,
            "DockTransparent": self.dock_transparent,
            "IconTiles": self.icon_tiles,
            "AutoHide": self.auto_hide,
            "Badges": self.badges,
            "TrayIcons": self.tray_icons,
            "MenuBarSolid": self.menu_bar_solid,
            "IconOverrides": self.icon_overrides,
            "Recent": self.recent,
            "ShowRecents": self.show_recents,
            "WindowFan": self.window_preview,
            "SpotlightHotkey": self.spotlight_hotkey,
            "DownloadsStack": self.downloads_stack,
            "BatteryPercent": self.battery_percent,
            "SecondaryDocks": self.secondary_docks,
            "AppSwitcher": self.app_switcher,
            "SwitcherThisScreen": self.switcher_this_screen,
            "SwitcherPerWindow": self.switcher_per_window,
            "AltBacktick": self.alt_backtick,
            "GenieMs": self.genie_ms,
            "MagnifySpeed": self.magnify_speed,
            "HideDelayMs": self.hide_delay_ms,
            "HideSpeed": self.hide_speed,
            "ReduceMotion": self.reduce_motion,
            "LiveGlass": self.live_glass,
            "LaunchBounce": self.launch_bounce,
            "AttentionRepeat": self.attention_repeat,
            "DockTint": self.dock_tint,
            "DockTintColor": self.dock_tint_color,
            "DockTintStrength": self.dock_tint_strength,
            "Language": self.language,
            "InterfaceFont": self.interface_font,
            "FullscreenReveal": self.fullscreen_reveal,
            "WindowDots": self.window_dots,
            "ClickCycles": self.click_cycles,
            "MenuBarFullscreen": self.menu_bar_fullscreen,
            "MenuBarHideMenus": self.menu_bar_hide_menus,
            "HiddenMenus": self.hidden_menus,
            "MaxAutoPinned": self.max_auto_pinned,
            "WinShellTakeover": self.win_shell_takeover,
            "WinMemoryGuardian": self.win_memory_guardian,
            "RustClipboard": self.rust_clipboard,
            "RustOsd": self.rust_osd,
        });
        if let Value::Object(k) = known {
            for (key, val) in k {
                obj.insert(key, val);
            }
        }
        let _ = std::fs::create_dir_all(dir());
        if let Ok(s) = serde_json::to_string_pretty(&Value::Object(obj)) {
            let tmp = format!("{}.tmp", path());
            if std::fs::write(&tmp, s).is_ok() {
                let _ = std::fs::rename(&tmp, path());
            }
        }
    }

    pub fn extra_str(&self, key: &str) -> Option<String> {
        self.extra.get(key).and_then(Value::as_str).map(String::from)
    }

    pub fn genie_secs(&self, restore: bool) -> f64 {
        if self.reduce_motion {
            return 0.08;
        }
        let ms = self.genie_ms.clamp(GENIE_MS.0, GENIE_MS.1);
        (if restore { ms * 0.88 } else { ms }) / 1000.0
    }

    pub fn dock_tint_rgba(&self, system_dark: bool) -> Option<(u8, u8, u8, u8)> {
        let strength = self.dock_tint_strength.clamp(0.0, 1.0);
        if strength <= 0.001 {
            return None;
        }
        let rgb = match self.dock_tint.as_str() {
            "none" | "" => return None,
            "auto" => if system_dark { (16, 18, 24) } else { (246, 248, 252) },
            "dark" => (16, 18, 24),
            "light" => (246, 248, 252),
            "color" => match self.dock_tint_color.as_str() {
                "purple" => (124, 72, 232),
                "pink" => (236, 72, 153),
                "orange" => (249, 115, 22),
                "green" => (34, 197, 94),
                other => parse_hex_color(other).unwrap_or((10, 132, 255)),
            },
            _ => return None,
        };
        Some((rgb.0, rgb.1, rgb.2, (strength * 145.0).round() as u8))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_tint_clamp_cleanly() {
        let mut c = Config::default();
        assert_eq!(c.max_auto_pinned, DEFAULT_MAX_AUTO_PINNED);
        assert!(!c.dock_transparent);
        assert!(!c.icon_tiles);
        assert!(c.win_shell_takeover);
        assert!(c.win_memory_guardian);
        assert!(c.rust_clipboard);
        assert!(c.rust_osd);
        assert!(c.dock_tint_rgba(true).is_none());
        c.dock_tint = "color".into();
        c.dock_tint_color = "#102030".into();
        assert_eq!(c.dock_tint_rgba(true).map(|(r, g, b, _)| (r, g, b)), Some((0x10, 0x20, 0x30)));
        c.reduce_motion = true;
        assert!(c.genie_secs(false) < 0.1);
    }

    #[test]
    fn icon_cross_grows_inward_on_all_edges() {
        assert_eq!(icon_cross(DockEdge::Bottom, 61.0, 13.0, 38.0, 0.0), 10.0);
        assert_eq!(icon_cross(DockEdge::Left, 0.0, 9.0, 38.0, 5.0), 14.0);
        assert_eq!(icon_cross(DockEdge::Right, 60.0, 9.0, 38.0, 5.0), 8.0);
    }
}
