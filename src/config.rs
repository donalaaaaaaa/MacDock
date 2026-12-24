//! Preview settings use %APPDATA%\MacDock-Preview-V2\config.json, separate from the installed app.

use serde_json::{json, Map, Value};

#[derive(Clone)]
pub struct Config {
    pub pinned: Vec<String>,
    pub icon_size: f64,
    pub magnify: f64,
    /// Gap between the dock and the screen edge it sits on, in DIPs (0: the plate touches the edge).
    pub dock_gap: f64,
    /// Which screen edge the dock sits on: "left", "bottom" or "right".
    pub dock_position: String,
    pub hide_taskbar: bool,
    pub menu_bar: bool,
    pub genie: bool,
    /// Put every app icon on a macOS-style squircle tile.
    pub icon_tiles: bool,
    /// Slide the dock away until the pointer touches the bottom edge (no space reserved for it).
    pub auto_hide: bool,
    /// Red unread badges from window titles and Action Center toasts.
    pub badges: bool,
    /// Host the notification-area icons behind a ^ item in the menu bar.
    pub tray_icons: bool,
    /// A maximized window under the menu bar turns the bar solid (dark or light by theme), as macOS does; off keeps
    /// the bar as it is over every window.
    pub menu_bar_solid: bool,
    /// Claude Code / Codex token burn and limits in the menu bar, read from their local logs.
    pub ai_usage: bool,
    /// Tokens per 5-hour Claude block that count as 100% (Claude Code logs no limit itself). None = no %.
    pub claude_limit_5h: Option<u64>,
    /// Ask Anthropic's usage endpoint (with Claude Code's own login) for Claude's real 5-hour / weekly limits.
    pub claude_usage_oauth: bool,
    /// Dock item key → image or exe the user picked as its icon (right-click → Change Icon…).
    pub icon_overrides: Map<String, Value>,
    /// Up to 3 apps that ran unpinned and quit, newest first, shown after a divider like macOS
    /// ({Key, Launch, Exe, Aumid, Name}).
    pub recent: Vec<Value>,
    pub show_recents: bool,
    /// Ask GitHub for a newer MacDock release at start and every 6 hours (nothing installs without a click).
    pub update_check: bool,
    /// Hovering an app with two or more windows fans their snapshots out above its icon.
    pub window_fan: bool,
    /// A tap of the Windows key opens Spotlight instead of Start.
    pub win_spotlight: bool,
    /// Alt+Space opens Spotlight. On by default as it always was; off leaves the key to launchers such as Flow Launcher.
    pub spotlight_hotkey: bool,
    /// Christmas touches (snow, festive dock dots, calendar countdown): "auto" (December only), "on", "off"
    pub seasonal: String,
    /// snow drifting through the menu bar while the Christmas theme is on
    pub snow: bool,
    pub precipitation: String,
    /// A Downloads folder item before the Trash; click lists the newest files.
    pub downloads_stack: bool,
    /// A Batteries tile before Downloads: the charge of wireless mice, keyboards and headsets (wireless.rs).
    pub dock_batteries: bool,
    /// The battery percentage next to the battery icon (off like macOS; still shown at 20% or less).
    pub battery_percent: bool,
    /// Show a dock on secondary monitors, in addition to the primary monitor.
    pub secondary_docks: bool,
    pub stage_manager: bool,
    pub stage_sidebar: bool,
    /// macOS-style widgets on the desktop (clock, date, battery, system).
    pub desktop_widgets: bool,
    // the widget layout is its own "Widgets" object (widget_cfg.rs), written by the widget window
    /// macOS-style Alt+Tab: one icon per app in a frosted panel (replaces the Windows switcher).
    pub app_switcher: bool,
    /// Alt+Tab lists only the windows on the monitor it opens on (and the current virtual desktop always).
    pub switcher_this_screen: bool,
    /// Alt+Tab lists each window on its own (titled, in Z-order) instead of one icon per app.
    pub switcher_per_window: bool,
    /// Alt+` cycles through the windows of the app in front while the Alt+Tab switcher is on (Alt+Shift+` goes back).
    pub alt_backtick: bool,
    /// How long the Genie minimize takes, in ms (restoring takes a little less).
    pub genie_ms: f64,
    /// Multiplier on how fast icons grow and shrink under the pointer.
    pub magnify_speed: f64,
    /// How long a hidden dock lingers after the pointer leaves, in ms.
    pub hide_delay_ms: f64,
    /// Multiplier on how fast an auto-hiding dock slides in and out.
    pub hide_speed: f64,
    /// Snap instead of animating: magnification, auto-hide and a very short minimize.
    pub reduce_motion: bool,
    /// The dock's glass shows the app windows behind it, captured live (backdrop.rs). Off: the wallpaper only,
    /// for GPUs or drivers that struggle with window capture.
    pub live_glass: bool,
    /// An app's icon bounces while it starts, as on macOS (#18: some want it still).
    pub launch_bounce: bool,
    /// An app asking for attention (a new message) keeps bouncing until it is opened, instead of five times (#32).
    pub attention_repeat: bool,
    /// A colour laid over the dock's glass: "none" (clear, the default), "auto" (dark in Windows dark mode,
    /// light otherwise), "dark", "light" or "color" (dock_tint_color).
    pub dock_tint: String,
    /// For "color": blue, purple, pink, orange, green, or any "#RRGGBB".
    pub dock_tint_color: String,
    /// How strong the tint is, 0 to 1.
    pub dock_tint_strength: f64,
    /// Interface language: "auto" (follow Windows), "en", "id" or "zh-CN".
    pub language: String,
    pub interface_font: String,
    /// All apps: "apps" (the macOS 26 Apps window, the default) or "classic" (the full-screen Launchpad).
    pub launchpad_style: String,
    /// While a full-screen app is in front (a browser in F11, a video, a borderless game), resting the pointer on
    /// the bottom edge slides the dock up over it, as on macOS. Off (the default): the dock stays away until that
    /// app leaves.
    pub fullscreen_reveal: bool,
    /// What hovering an app with several windows shows: "fan" (the hand of cards, the default) or "picker" (a row
    /// of live previews with titles and close buttons).
    pub window_preview: String,
    /// An app with two windows gets two running dots, with three or more three (off, the default: always one, as
    /// on macOS).
    pub window_dots: bool,
    /// Clicking the icon of the app in front goes to its next window when it has several (off, the default: the
    /// click minimizes them all, as it does for an app with one window).
    pub click_cycles: bool,
    /// The menu bar stays where it is, on top, while a full-screen app is in front (off, the default: it goes
    /// away with the dock until that app leaves). Exclusive full screen, which nothing can be drawn over, still
    /// sends it away.
    pub menu_bar_fullscreen: bool,
    /// Maximum number of apps auto-populated on first launch (adaptive discovery, default 10).
    pub max_auto_pinned: usize,
    /// Keys we don't know (written by a newer build) survive a save.
    extra: Map<String, Value>,
}

/// Allowed ranges (min, max) of the numeric settings.
pub const ICON_SIZE: (f64, f64) = (16.0, 128.0);
pub const MAGNIFY: (f64, f64) = (1.0, 3.0);
pub const GENIE_MS: (f64, f64) = (150.0, 1500.0);
pub const HIDE_DELAY_MS: (f64, f64) = (0.0, 2000.0);
pub const SPEED: (f64, f64) = (0.25, 4.0);
/// Settings slider range for the gap under the dock, in DIPs
pub const DOCK_GAP: (f64, f64) = (0.0, 24.0);
/// Default and allowed range for adaptive first-run pinned app discovery.
pub const DEFAULT_MAX_AUTO_PINNED: usize = 10;
pub const MAX_AUTO_PINNED: (usize, usize) = (2, 20);

/// `DockPosition` values, in the order Settings shows them.
pub const POSITIONS: [&str; 3] = ["left", "bottom", "right"];

/// Screen edge the dock sits on.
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

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Bottom => "bottom",
            Self::Right => "right",
        }
    }

    /// Icons stack vertically on a side edge.
    pub fn vertical(self) -> bool {
        !matches!(self, Self::Bottom)
    }

    /// Which way magnification grows: left is +X, right is −X, bottom is −Y (up).
    pub fn cross_sign(self) -> f64 {
        match self {
            Self::Left => 1.0,
            Self::Right | Self::Bottom => -1.0,
        }
    }
}

/// Centers of items laid out along the dock, in DIPs from the start of the content.
pub fn along_centers(widths: &[f64], gap: f64) -> Vec<f64> {
    let mut x = 0.0;
    let mut out = Vec::with_capacity(widths.len());
    for &w in widths {
        out.push(x + w / 2.0);
        x += w + gap;
    }
    out
}

/// Cross-axis position of an icon's top-left (x on a side dock, y on the bottom).
/// `outer` is the plate edge that touches the screen side: the bottom, the left, or the right.
/// A larger icon stays on that edge and grows inward (`cross_sign`).
pub fn icon_cross(edge: DockEdge, outer: f64, pad: f64, size: f64, bounce: f64) -> f64 {
    match edge {
        DockEdge::Left => outer + pad + bounce,
        DockEdge::Right | DockEdge::Bottom => outer - pad - size - bounce,
    }
}

impl Config {
    /// Per-frame smoothing factor for a rate (1/s) scaled by a speed setting; 1 = jump there now.
    pub fn ease(&self, dt: f64, rate: f64, speed: f64) -> f64 {
        if self.reduce_motion {
            1.0
        } else {
            1.0 - (-dt * rate * speed).exp()
        }
    }

    /// Genie length in seconds for a minimize (false) or a restore (true).
    /// The Christmas theme is on now: always, never, or (auto) through December.
    pub fn festive(&self) -> bool {
        match self.seasonal.as_str() {
            "on" => true,
            "off" => false,
            _ => unsafe { windows::Win32::System::SystemInformation::GetLocalTime() }.wMonth == 12,
        }
    }

    /// Resolved mode shared by all displays.
    pub fn snowing(&self) -> bool {
        !self.reduce_motion && crate::snow::snowing()
    }

    pub fn genie_secs(&self, _restore: bool) -> f64 {
        if self.reduce_motion { 0.15 } else { self.genie_ms / 1000.0 }
    }
}

pub fn dir() -> String {
    // A test build keeps to a folder of its own: Config::from_value saves a config that has no AppsInDock yet, so
    // a round-trip test would otherwise replace the config.json of whoever runs `cargo test`, and the dock they
    // have running would pick that up (seen.json, the logs and the widget notes live here too).
    if cfg!(test) {
        return std::env::temp_dir().join(format!("macdock-test-{}", std::process::id())).to_string_lossy().into_owned();
    }
    format!("{}\\MacDock-Preview-V2", std::env::var("APPDATA").unwrap_or_default())
}

pub fn path() -> String {
    format!("{}\\config.json", dir())
}

/// The dock's Apps item (macOS 26's Launchpad icon): opens the Apps window, or the full-screen Launchpad.
pub const APPS_ITEM: &str = "macdock:apps";

/// Values of DockTint, in the order Settings shows them.
pub const TINTS: [&str; 5] = ["none", "auto", "dark", "light", "color"];
/// Named DockTintColor values, in the order Settings shows them (macOS accent colours).
pub const TINT_COLORS: [(&str, (u8, u8, u8)); 5] =
    [("blue", (10, 132, 255)), ("purple", (191, 90, 242)), ("pink", (255, 55, 95)), ("orange", (255, 159, 10)), ("green", (48, 209, 88))];

#[cfg(test)]
mod tint_tests {
    use super::*;
    #[test]
    fn tint_defaults_clear_and_parses_colours() {
        let mut c = Config::default();
        assert_eq!(c.dock_tint_rgba(true), None, "clear glass by default, as in 0.7.0");
        c.dock_tint = "auto".into();
        assert_eq!(c.dock_tint_rgba(true), Some((36, 31, 28, 89)));
        assert_eq!(c.dock_tint_rgba(false), Some((249, 247, 245, 89)));
        c.dock_tint = "color".into();
        c.dock_tint_color = "#FF8000".into();
        c.dock_tint_strength = 1.0;
        assert_eq!(c.dock_tint_rgba(false), Some((255, 128, 0, 255)));
        c.dock_tint_strength = 0.0;
        assert_eq!(c.dock_tint_rgba(false), None);
        assert_eq!(tint_rgb("Purple"), Some((191, 90, 242)));
        assert_eq!(tint_rgb("#12345"), None);
        assert_eq!(tint_rgb("nope"), None);
        let v = Config::from_value(Some(serde_json::json!({"DockTint": "dark", "DockTintColor": "#00ff00", "DockTintStrength": 3.0, "AppsInDock": true}))).unwrap();
        assert_eq!((v.dock_tint.as_str(), v.dock_tint_color.as_str(), v.dock_tint_strength), ("dark", "#00ff00", 1.0));
        let back = Config::from_value(Some(v.to_value())).unwrap();
        assert_eq!(back.dock_tint, "dark");
    }
}

/// A DockTintColor as RGB: a name from TINT_COLORS or "#RRGGBB".
pub fn tint_rgb(s: &str) -> Option<(u8, u8, u8)> {
    if let Some(&(_, c)) = TINT_COLORS.iter().find(|(n, _)| n.eq_ignore_ascii_case(s)) {
        return Some(c);
    }
    let h = s.strip_prefix('#')?;
    if h.len() != 6 || !h.is_ascii() {
        return None;
    }
    let p = |i: usize| u8::from_str_radix(&h[i..i + 2], 16).ok();
    Some((p(0)?, p(2)?, p(4)?))
}

impl Config {
    /// The colour laid over the dock's glass (RGBA), or None for clear glass.
    pub fn dock_tint_rgba(&self, system_dark: bool) -> Option<(u8, u8, u8, u8)> {
        const DARK: (u8, u8, u8) = (36, 31, 28);
        const LIGHT: (u8, u8, u8) = (249, 247, 245);
        let rgb = match self.dock_tint.as_str() {
            "auto" => if system_dark { DARK } else { LIGHT },
            "dark" => DARK,
            "light" => LIGHT,
            "color" => tint_rgb(&self.dock_tint_color)?,
            _ => return None,
        };
        let a = (self.dock_tint_strength.clamp(0.0, 1.0) * 255.0).round() as u8;
        (a > 0).then_some((rgb.0, rgb.1, rgb.2, a))
    }
}

impl Default for Config {
    fn default() -> Self {
        Config {
            pinned: [
                r"shell:AppsFolder\Microsoft.Windows.Explorer",
                APPS_ITEM,
                r"shell:AppsFolder\windows.immersivecontrolpanel_cw5n1h2txyewy!microsoft.windows.immersivecontrolpanel",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect(),
            icon_size: 38.0,
            magnify: 1.55,
            dock_gap: 5.0,
            dock_position: "bottom".into(),
            hide_taskbar: true,
            menu_bar: true,
            genie: true,
            icon_tiles: false,
            auto_hide: false,
            badges: true,
            tray_icons: true,
            menu_bar_solid: false,
            ai_usage: false, // Local agent logs are opt-in.
            claude_limit_5h: None,
            claude_usage_oauth: false,
            icon_overrides: Map::new(),
            recent: Vec::new(),
            show_recents: true,
            update_check: false,
            window_fan: true,
            win_spotlight: false,
            spotlight_hotkey: true, // as it has always been; Flow Launcher and the like can ask for the key off
            seasonal: "auto".into(),
            snow: true,
            precipitation: "weather".into(),
            downloads_stack: true,
            dock_batteries: true,
            desktop_widgets: true,
            app_switcher: true,
            switcher_this_screen: false, // opt in: existing multi-monitor setups keep the all-screens list
            switcher_per_window: false, // opt in: the one-icon-per-app list stays the default
            alt_backtick: true,
            battery_percent: false,
            secondary_docks: true,
            stage_manager: false,
            stage_sidebar: false,
            genie_ms: 500.0,
            magnify_speed: 1.0,
            hide_delay_ms: 350.0,
            hide_speed: 1.0,
            reduce_motion: false,
            live_glass: true,
            launch_bounce: true,
            attention_repeat: false,
            dock_tint: "none".into(),
            dock_tint_color: "blue".into(),
            dock_tint_strength: 0.35,
            language: "auto".into(),
            interface_font: "auto".into(),
            launchpad_style: "apps".into(),
            // the window and full-screen options are opt in: an upgraded dock acts as it did until they are turned on
            fullscreen_reveal: false,
            window_preview: "fan".into(),
            window_dots: false,
            click_cycles: false,
            menu_bar_fullscreen: false, // a full-screen video keeps the whole screen unless asked
            max_auto_pinned: DEFAULT_MAX_AUTO_PINNED,
            extra: Map::new(),
        }
    }
}

/// Write config.json through a temporary file and a rename, so a crash or power cut mid-write never leaves a
/// half-written file (which the next start would read as no config at all).
fn write_atomic(s: &str) {
    let tmp = format!("{}.tmp", path());
    if std::fs::write(&tmp, s).is_ok() && std::fs::rename(&tmp, path()).is_err() {
        let _ = std::fs::remove_file(&tmp);
        let _ = std::fs::write(path(), s);
    }
}

impl Config {
    fn clean_visuals(v: &mut Value) {
        if let Some(m) = v.as_object_mut() {
            for key in ["IconSize","Magnify","DockGap","DockPosition","IconTiles","IconOverrides",
                "InterfaceFont","LaunchpadStyle","DockTint","DockTintColor","DockTintStrength",
                "LiveGlass","DockLiquidGlass","Seasonal","GenieDuration","MagnifySpeed",
                "AutoHideSpeed","AutoHideDelay","BounceUntilOpened","WindowDots","WindowPreview",
                "MenuBarSolidWhenMaximized"] { m.remove(key); }
        }
    }

    pub fn load() -> Config {
        let Some(c) = Self::from_value(std::fs::read_to_string(path()).ok().and_then(|s| serde_json::from_str::<Value>(s.trim_start_matches('\u{feff}')).ok()).map(|mut v| { Self::clean_visuals(&mut v); v })) else {
            let mut c = Config::default();
            let discovered = crate::shell::discover_default_pinned(c.max_auto_pinned);
            if !discovered.is_empty() {
                c.pinned = discovered;
            }
            c.extra.insert("AppsInDock".into(), Value::Bool(true));
            c.save();
            return c;
        };
        c
    }

    fn from_value(value: Option<Value>) -> Option<Config> {
        let mut c = Config::default();
        let Some(Value::Object(mut v)) = value else { return None };
        let mut b = |k: &str, d: &mut bool| {
            if let Some(x) = v.remove(k).and_then(|x| x.as_bool()) {
                *d = x;
            }
        };
        b("HideTaskbar", &mut c.hide_taskbar);
        b("MenuBar", &mut c.menu_bar);
        b("Genie", &mut c.genie);
        b("IconTiles", &mut c.icon_tiles);
        b("AutoHide", &mut c.auto_hide);
        b("Badges", &mut c.badges);
        b("TrayIcons", &mut c.tray_icons);
        b("MenuBarSolidWhenMaximized", &mut c.menu_bar_solid);
        b("AiUsage", &mut c.ai_usage);
        b("ClaudeUsageOAuth", &mut c.claude_usage_oauth);
        b("ShowRecents", &mut c.show_recents);
        b("YunineUpdateCheck", &mut c.update_check); // Never inherit opt-in for a different repository.
        b("WindowFan", &mut c.window_fan);
        b("WinKeySpotlight", &mut c.win_spotlight);
        b("SpotlightHotkey", &mut c.spotlight_hotkey);
        b("Snow", &mut c.snow);
        b("DownloadsStack", &mut c.downloads_stack);
        b("DockBatteries", &mut c.dock_batteries);
        b("BatteryPercent", &mut c.battery_percent);
        b("SecondaryDocks", &mut c.secondary_docks);
        b("StageManager", &mut c.stage_manager);
        b("StageSidebar", &mut c.stage_sidebar);
        b("DesktopWidgets", &mut c.desktop_widgets);
        b("AppSwitcher", &mut c.app_switcher);
        b("SwitcherThisScreen", &mut c.switcher_this_screen);
        b("SwitcherPerWindow", &mut c.switcher_per_window);
        b("AltBacktick", &mut c.alt_backtick);
        b("ReduceMotion", &mut c.reduce_motion);
        // "DockLiquidGlass" is the name people guessed for it (#12); LiveGlass wins when both are there
        b("DockLiquidGlass", &mut c.live_glass);
        b("LiveGlass", &mut c.live_glass);
        b("LaunchBounce", &mut c.launch_bounce);
        b("BounceUntilOpened", &mut c.attention_repeat);
        b("FullscreenReveal", &mut c.fullscreen_reveal);
        b("WindowDots", &mut c.window_dots);
        b("ClickCycles", &mut c.click_cycles);
        b("MenuBarFullscreen", &mut c.menu_bar_fullscreen);
        c.precipitation = v.remove("Precipitation").and_then(|v| v.as_str().map(String::from))
            .filter(|s| matches!(s.as_str(), "weather" | "rain" | "snow" | "off"))
            .unwrap_or_else(|| if c.snow { "weather".into() } else { "off".into() });
        if let Some(s) = v.remove("Seasonal").and_then(|x| x.as_str().map(String::from)) {
            if ["auto", "on", "off"].contains(&s.as_str()) {
                c.seasonal = s;
            }
        }
        let mut f = |k: &str, d: &mut f64, lo: f64, hi: f64| {
            if let Some(x) = v.remove(k).and_then(|x| x.as_f64()) {
                *d = x.clamp(lo, hi);
            }
        };
        f("GenieDuration", &mut c.genie_ms, GENIE_MS.0, GENIE_MS.1);
        f("MagnifySpeed", &mut c.magnify_speed, SPEED.0, SPEED.1);
        f("AutoHideDelay", &mut c.hide_delay_ms, HIDE_DELAY_MS.0, HIDE_DELAY_MS.1);
        f("AutoHideSpeed", &mut c.hide_speed, SPEED.0, SPEED.1);
        f("DockTintStrength", &mut c.dock_tint_strength, 0.0, 1.0);
        if let Some(Value::String(face)) = v.remove("InterfaceFont") {
            c.interface_font = face;
        }
        if let Some(l) = v.remove("Language").and_then(|x| x.as_str().map(String::from)) {
            if crate::i18n::LANGUAGES.iter().any(|&(code, _)| code == l) {
                c.language = l;
            }
        }
        if let Some(s) = v.remove("DockTint").and_then(|x| x.as_str().map(String::from)) {
            if TINTS.contains(&s.as_str()) {
                c.dock_tint = s;
            }
        }
        if let Some(s) = v.remove("DockTintColor").and_then(|x| x.as_str().map(String::from)) {
            if tint_rgb(&s).is_some() {
                c.dock_tint_color = s;
            }
        }
        if let Some(l) = v.remove("LaunchpadStyle").and_then(|x| x.as_str().map(String::from)) {
            if ["apps", "classic"].contains(&l.as_str()) {
                c.launchpad_style = l;
            }
        }
        if let Some(l) = v.remove("WindowPreview").and_then(|x| x.as_str().map(String::from)) {
            if ["picker", "fan"].contains(&l.as_str()) {
                c.window_preview = l;
            }
        }
        if let Some(l) = v.remove("DockPosition").and_then(|x| x.as_str().map(String::from)) {
            if POSITIONS.contains(&l.as_str()) {
                c.dock_position = l;
            }
        }
        if let Some(Value::Array(r)) = v.remove("Recent") {
            c.recent = r.into_iter().filter(|x| x["Key"].is_string() && crate::apps::recent_window(x)).take(3).collect();
        }
        c.claude_limit_5h = v.remove("ClaudeLimit5h").and_then(|x| x.as_u64()).filter(|x| *x > 0);
        if let Some(Value::Object(o)) = v.remove("IconOverrides") {
            c.icon_overrides = o;
        }
        if let Some(Value::Array(p)) = v.remove("Pinned") {
            c.pinned = p.iter().filter_map(|s| s.as_str().map(String::from)).collect();
        }
        if let Some(x) = v.remove("IconSize").and_then(|x| x.as_f64()) {
            c.icon_size = x.clamp(ICON_SIZE.0, ICON_SIZE.1);
        }
        if let Some(x) = v.remove("Magnify").and_then(|x| x.as_f64()) {
            c.magnify = x.clamp(MAGNIFY.0, MAGNIFY.1);
        }
        if let Some(x) = v.remove("DockGap").and_then(|x| x.as_f64()) {
            c.dock_gap = x.clamp(DOCK_GAP.0, DOCK_GAP.1);
        }
        if let Some(n) = v.remove("MaxAutoPinned").and_then(|x| x.as_u64()) {
            c.max_auto_pinned = (n as usize).clamp(MAX_AUTO_PINNED.0, MAX_AUTO_PINNED.1);
        }
        c.extra = v;
        // docks set up before the Apps item existed get it once, after Finder (File Explorer) as on macOS;
        // removed later, it stays removed
        if !c.extra.contains_key("AppsInDock") {
            if !c.pinned.iter().any(|p| p == APPS_ITEM) {
                c.pinned.insert(c.pinned.len().min(1), APPS_ITEM.into());
            }
            c.extra.insert("AppsInDock".into(), Value::Bool(true));
            c.save();
        }
        Some(c)
    }

    /// A string setting this build has no field for (read-only, kept as it is on save).
    pub fn extra_str(&self, key: &str) -> Option<String> {
        self.extra.get(key).and_then(|v| v.as_str()).map(String::from)
    }

    fn to_value(&self) -> Value {
        let mut m = self.extra.clone();
        let fields = json!({
            "Pinned": self.pinned,
            "IconSize": self.icon_size,
            "Magnify": self.magnify,
            "HideTaskbar": self.hide_taskbar,
            "MenuBar": self.menu_bar,
            "Genie": self.genie,
            "IconTiles": self.icon_tiles,
            "AutoHide": self.auto_hide,
            "Badges": self.badges,
            "TrayIcons": self.tray_icons,
            "AiUsage": self.ai_usage,
            "ClaudeLimit5h": self.claude_limit_5h,
            "ClaudeUsageOAuth": self.claude_usage_oauth,
            "IconOverrides": self.icon_overrides,
            "Recent": self.recent,
            "ShowRecents": self.show_recents,
            "YunineUpdateCheck": self.update_check,
            "WindowFan": self.window_fan,
            "WinKeySpotlight": self.win_spotlight,
            "SpotlightHotkey": self.spotlight_hotkey,
            "Seasonal": self.seasonal,
            "Snow": self.snow,
            "Precipitation": self.precipitation,
            "DownloadsStack": self.downloads_stack,
            "DockBatteries": self.dock_batteries,
            "BatteryPercent": self.battery_percent,
            "SecondaryDocks": self.secondary_docks,
            "StageManager": self.stage_manager,
            "StageSidebar": self.stage_sidebar,
            "DesktopWidgets": self.desktop_widgets,
            "AppSwitcher": self.app_switcher,
            "SwitcherThisScreen": self.switcher_this_screen,
            "SwitcherPerWindow": self.switcher_per_window,
            "AltBacktick": self.alt_backtick,
            "GenieDuration": self.genie_ms,
            "MagnifySpeed": self.magnify_speed,
            "AutoHideDelay": self.hide_delay_ms,
            "AutoHideSpeed": self.hide_speed,
            "ReduceMotion": self.reduce_motion,
            "LiveGlass": self.live_glass,
            "LaunchBounce": self.launch_bounce,
            "BounceUntilOpened": self.attention_repeat,
            "DockTint": self.dock_tint,
            "DockTintColor": self.dock_tint_color,
            "DockTintStrength": self.dock_tint_strength,
            "Language": self.language,
            "InterfaceFont": self.interface_font,
            "LaunchpadStyle": self.launchpad_style,
            "FullscreenReveal": self.fullscreen_reveal,
            "WindowPreview": self.window_preview,
            "WindowDots": self.window_dots,
            "ClickCycles": self.click_cycles,
            "MenuBarFullscreen": self.menu_bar_fullscreen,
        });
        if let Value::Object(f) = fields {
            m.extend(f);
        }
        // written apart: one more key in the json! above overflows the macro's recursion limit
        m.insert("DockGap".into(), json!(self.dock_gap));
        m.insert("DockPosition".into(), json!(self.dock_position));
        m.insert("MenuBarSolidWhenMaximized".into(), json!(self.menu_bar_solid));
        m.insert("MaxAutoPinned".into(), json!(self.max_auto_pinned));
        Value::Object(m)
    }

    pub fn save(&self) {
        let mut val = self.to_value();
        // the widget window writes its layout on its own: keep what is on disk, not the copy read at start
        if let Some(Value::Object(disk_map)) = read_disk() {
            if let Value::Object(ref mut m) = val {
                for key in ["Widgets", "WidgetItems", "WidgetPosition", "WidgetOffset"] {
                    match disk_map.get(key) {
                        Some(v) => m.insert(key.to_string(), v.clone()),
                        None => m.remove(key),
                    };
                }
            }
        }
        let _ = std::fs::create_dir_all(dir());
        Self::clean_visuals(&mut val);
        if let Ok(s) = serde_json::to_string_pretty(&val) {
            write_atomic(&s);
        }
    }

}

/// The Alt+Tab "this screen only" switch as it is on disk now (read per Alt+Tab, so it applies at once).
pub fn switcher_this_screen() -> bool {
    read_disk().and_then(|v| v.get("SwitcherThisScreen").and_then(Value::as_bool)).unwrap_or(Config::default().switcher_this_screen)
}

/// The Alt+Tab "one entry per window" switch as it is on disk now (read per Alt+Tab, so it applies at once).
pub fn switcher_per_window() -> bool {
    read_disk().and_then(|v| v.get("SwitcherPerWindow").and_then(Value::as_bool)).unwrap_or(Config::default().switcher_per_window)
}

/// config.json as it is on disk now.
pub fn read_disk() -> Option<Value> {
    std::fs::read_to_string(path()).ok().and_then(|s| serde_json::from_str::<Value>(s.trim_start_matches('\u{feff}')).ok())
}

/// Set one top-level key in config.json, leaving the rest as it is on disk.
pub fn save_key(key: &str, value: Value) {
    let mut disk = read_disk().unwrap_or_else(|| Config::default().to_value());
    if let Value::Object(ref mut m) = disk {
        m.insert(key.into(), value);
    }
    let _ = std::fs::create_dir_all(dir());
    if let Ok(s) = serde_json::to_string_pretty(&disk) {
        write_atomic(&s);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ai_usage_is_opt_in_and_preserves_the_users_choice() {
        let fresh = Config::default();
        assert!(!fresh.ai_usage && !fresh.claude_usage_oauth);
        assert_eq!(fresh.to_value()["AiUsage"], Value::Bool(false));
        for settings in [
            json!({"AppsInDock": true}),
            json!({"AppsInDock": true, "AiUsage": null}),
            json!({"AppsInDock": true, "AiUsage": "true"}),
        ] {
            assert!(!Config::from_value(Some(settings)).unwrap().ai_usage);
        }
        for on in [false, true] {
            let cfg = Config::from_value(Some(json!({"AppsInDock": true, "AiUsage": on}))).unwrap();
            assert_eq!(cfg.ai_usage, on);
            let reloaded = Config::from_value(Some(cfg.to_value())).unwrap();
            assert_eq!(reloaded.ai_usage, on);
            assert!(!reloaded.claude_usage_oauth);
        }
    }

    #[test]
    fn spotlight_hotkey_and_alt_backtick_round_trip() {
        // a config from before these settings keeps Alt+Space and Alt+` on, as they were or as the feature's default
        let old = Config::from_value(Some(json!({ "AppsInDock": true }))).unwrap();
        assert!(old.spotlight_hotkey && old.alt_backtick);
        let saved = old.to_value();
        assert_eq!(saved["SpotlightHotkey"], Value::Bool(true));
        assert_eq!(saved["AltBacktick"], Value::Bool(true));

        let off = Config::from_value(Some(json!({ "SpotlightHotkey": false, "AltBacktick": false, "AppsInDock": true }))).unwrap();
        assert!(!off.spotlight_hotkey && !off.alt_backtick);
        let again = Config::from_value(Some(off.to_value())).unwrap();
        assert!(!again.spotlight_hotkey && !again.alt_backtick);
    }

    #[test]
    fn window_and_fullscreen_settings_default_off_and_round_trip() {
        // a config written before these existed (every 0.8.0 one) gets the defaults, which keep the dock as it was,
        // and keeps everything else
        let old = Config::from_value(Some(json!({ "AutoHide": true, "IconSize": 48.0, "AppsInDock": true }))).unwrap();
        assert!(!old.fullscreen_reveal && !old.window_dots && !old.click_cycles && !old.menu_bar_fullscreen);
        assert_eq!(old.window_preview, "fan");
        assert!(old.auto_hide);
        assert_eq!(old.icon_size, 48.0);
        let saved = old.to_value();
        assert_eq!(saved["FullscreenReveal"], Value::Bool(false));
        assert_eq!(saved["WindowDots"], Value::Bool(false));
        assert_eq!(saved["ClickCycles"], Value::Bool(false));
        assert_eq!(saved["MenuBarFullscreen"], Value::Bool(false));
        assert_eq!(saved["WindowPreview"], Value::String("fan".into()));

        // each one turned on survives a save and a load
        let set = Config::from_value(Some(json!({
            "FullscreenReveal": true, "WindowPreview": "picker", "WindowDots": true, "ClickCycles": true,
            "MenuBarFullscreen": true, "AppsInDock": true,
        }))).unwrap();
        assert!(set.fullscreen_reveal && set.window_dots && set.click_cycles && set.menu_bar_fullscreen);
        assert_eq!(set.window_preview, "picker");
        let again = Config::from_value(Some(set.to_value())).unwrap();
        assert!(again.fullscreen_reveal && again.window_dots && again.click_cycles && again.menu_bar_fullscreen);
        assert_eq!(again.window_preview, "picker");
        // a value this build does not know falls back to the default instead of breaking the hover
        let odd = Config::from_value(Some(json!({ "WindowPreview": "grid", "AppsInDock": true }))).unwrap();
        assert_eq!(odd.window_preview, "fan");
    }

    #[test]
    fn tests_never_write_the_real_config() {
        let real = format!("{}\\MacDock", std::env::var("APPDATA").unwrap_or_default()).to_ascii_lowercase();
        assert!(!dir().to_ascii_lowercase().starts_with(&real));
        assert!(path().starts_with(&dir()));
    }

    #[test]
    fn interface_font_round_trips() {
        let mut cfg = Config::default();
        assert_eq!(cfg.interface_font, "auto");
        cfg.interface_font = "测试字体".into();
        assert_eq!(Config::from_value(Some(cfg.to_value())).unwrap().interface_font, "测试字体");
    }

    #[test]
    fn language_choices_round_trip() {
        for &(code, _) in crate::i18n::LANGUAGES {
            let mut cfg = Config::default();
            cfg.language = code.into();
            assert_eq!(Config::from_value(Some(cfg.to_value())).unwrap().language, code);
        }
    }

    #[test]
    fn fork_updates_require_separate_consent(){
        let mut value=Config::default().to_value();
        value["AppsInDock"]=Value::Bool(true);
        value["UpdateCheck"]=Value::Bool(true);
        assert!(!Config::from_value(Some(value.clone())).unwrap().update_check);
        value["YunineUpdateCheck"]=Value::Bool(true);
        let cfg=Config::from_value(Some(value)).unwrap();
        assert!(cfg.update_check && cfg.to_value()["YunineUpdateCheck"]==true);
    }
    #[test]
    fn stage_is_opt_in_and_survives_clean_save(){
        assert!(!Config::default().stage_manager);
        for on in [true,false]{
            let mut c=Config::default();
            c.stage_manager=on; c.stage_sidebar=on;
            let mut v=c.to_value();
            v["AppsInDock"]=Value::Bool(true);
            Config::clean_visuals(&mut v);
            let saved=Config::from_value(Some(v)).unwrap();
            assert_eq!((saved.stage_manager,saved.stage_sidebar),(on,on));
        }
    }
    #[test]
    fn secondary_docks_default_true_and_round_trip() {
        let default = Config::default();
        assert!(default.secondary_docks);
        assert_eq!(default.to_value()["SecondaryDocks"], Value::Bool(true));

        let parsed = Config::from_value(Some(json!({ "SecondaryDocks": false, "AppsInDock": true }))).unwrap();
        assert!(!parsed.secondary_docks);
        let legacy = Config::from_value(Some(json!({ "MenuBar": true, "AppsInDock": true }))).unwrap();
        assert!(legacy.secondary_docks);
        assert_eq!(Config::from_value(Some(json!({ "SecondaryDocks": "false", "AppsInDock": true }))).unwrap().secondary_docks, true);
        let legacy_saved = legacy.to_value();
        assert_eq!(legacy_saved["SecondaryDocks"], Value::Bool(true));
    }

    #[test]
    fn menu_bar_solid_is_off_by_default_and_saved_under_its_name() {
        assert!(!Config::default().menu_bar_solid);
        let on = Config::from_value(Some(json!({ "MenuBarSolidWhenMaximized": true, "AppsInDock": true }))).unwrap();
        assert!(on.menu_bar_solid);
        assert_eq!(on.to_value()["MenuBarSolidWhenMaximized"], Value::Bool(true));
    }

    #[test]
    fn dock_position_round_trips_and_unknown_falls_back() {
        assert_eq!(Config::default().dock_position, "bottom");
        assert_eq!(DockEdge::parse("bottom").as_str(), "bottom");
        assert_eq!(Config::default().to_value()["DockPosition"], Value::String("bottom".into()));
        for pos in ["left", "bottom", "right"] {
            let parsed = Config::from_value(Some(json!({ "DockPosition": pos, "AppsInDock": true }))).unwrap();
            assert_eq!(parsed.dock_position, pos);
            let again = Config::from_value(Some(parsed.to_value())).unwrap();
            assert_eq!(again.dock_position, pos);
        }
        let odd = Config::from_value(Some(json!({ "DockPosition": "top", "AppsInDock": true }))).unwrap();
        assert_eq!(odd.dock_position, "bottom");
        let legacy = Config::from_value(Some(json!({ "IconSize": 40.0, "AppsInDock": true }))).unwrap();
        assert_eq!(legacy.dock_position, "bottom");
        assert_eq!(legacy.icon_size, 40.0);
    }

    #[test]
    fn cross_axis_grows_inward() {
        assert_eq!(DockEdge::Left.cross_sign(), 1.0);
        assert_eq!(DockEdge::Right.cross_sign(), -1.0);
        assert_eq!(DockEdge::Bottom.cross_sign(), -1.0);
        assert!(DockEdge::Left.vertical() && DockEdge::Right.vertical() && !DockEdge::Bottom.vertical());
        assert_eq!(along_centers(&[40.0, 40.0], 8.0), vec![20.0, 68.0]);
        // a bigger icon stays on the screen edge and extends inward
        let left_small = icon_cross(DockEdge::Left, 6.0, 8.0, 40.0, 0.0);
        let left_big = icon_cross(DockEdge::Left, 6.0, 8.0, 70.0, 0.0);
        assert_eq!(left_small, left_big);
        assert!(left_big + 70.0 > left_small + 40.0);
        let right_small = icon_cross(DockEdge::Right, 200.0, 8.0, 40.0, 0.0);
        let right_big = icon_cross(DockEdge::Right, 200.0, 8.0, 70.0, 0.0);
        assert!(right_big < right_small);
        assert!((right_big + 70.0 - (200.0 - 8.0)).abs() < 0.01);
        let bottom_small = icon_cross(DockEdge::Bottom, 800.0, 8.0, 40.0, 0.0);
        let bottom_big = icon_cross(DockEdge::Bottom, 800.0, 8.0, 70.0, 0.0);
        assert!(bottom_big < bottom_small);
    }

    #[test]
    fn live_glass_default_on_and_takes_the_guessed_name() {
        assert!(Config::default().live_glass);
        let off = Config::from_value(Some(json!({ "LiveGlass": false, "AppsInDock": true }))).unwrap();
        assert!(!off.live_glass);
        // #12 wrote "DockLiquidGlass": it now works, and is saved back under the real name
        let guessed = Config::from_value(Some(json!({ "DockLiquidGlass": false, "AppsInDock": true }))).unwrap();
        assert!(!guessed.live_glass);
        let saved = guessed.to_value();
        assert_eq!(saved["LiveGlass"], Value::Bool(false));
        assert!(saved.get("DockLiquidGlass").is_none());
        let both = Config::from_value(Some(json!({ "DockLiquidGlass": false, "LiveGlass": true, "AppsInDock": true }))).unwrap();
        assert!(both.live_glass);
    }
}

#[test]
fn clean_preset_preserves_features() {
    let mut v = json!({"IconSize":90,"IconTiles":true,"Magnify":2,"DockGap":25,
        "IconOverrides":{"test":"icon.png"},"Precipitation":"rain","AutoHide":true,"AppsInDock":true});
    Config::clean_visuals(&mut v);
    let c = Config::from_value(Some(v)).unwrap();
    assert_eq!((c.icon_size,c.magnify,c.dock_gap),(38.,1.55,5.));
    assert!(c.auto_hide && !c.icon_tiles && c.icon_overrides.is_empty());
    assert_eq!(c.precipitation,"rain");
}

#[test]
fn max_auto_pinned_defaults_clamps_and_round_trips() {
    assert_eq!(Config::default().max_auto_pinned, DEFAULT_MAX_AUTO_PINNED);
    assert_eq!(Config::from_value(Some(json!({"AppsInDock": true, "MaxAutoPinned": 1}))).unwrap().max_auto_pinned, MAX_AUTO_PINNED.0);
    assert_eq!(Config::from_value(Some(json!({"AppsInDock": true, "MaxAutoPinned": 99}))).unwrap().max_auto_pinned, MAX_AUTO_PINNED.1);
    let c = Config::from_value(Some(json!({"AppsInDock": true, "MaxAutoPinned": 10}))).unwrap();
    assert_eq!(c.max_auto_pinned, 10);
    assert_eq!(Config::from_value(Some(c.to_value())).unwrap().max_auto_pinned, 10);
}
