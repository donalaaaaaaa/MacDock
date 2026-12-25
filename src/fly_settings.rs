//! Lean floating Settings window: immediate live preview for Dock, Motion, Menu Bar, and System.

use crate::config::{Config, DOCK_GAP, GENIE_MS, HIDE_DELAY_MS, ICON_SIZE, MAGNIFY, POSITIONS, SPEED, TINTS, TINT_COLORS};
use crate::flyout::{white, Cmd, Content, Ui, ACCENT4};
use crate::i18n::{self, t};
use crate::Ev;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Key {
    IconSize,
    Magnify,
    DockGap,
    Position,
    AutoHide,
    DockTransparent,
    LiveGlass,
    DockTint,
    DockTintColor,
    DockTintStrength,
    IconTiles,
    ShowRecents,
    DownloadsStack,
    WindowPreview,
    Badges,
    WindowDots,
    ClickCycles,
    SecondaryDocks,
    FullscreenReveal,
    Genie,
    GenieMs,
    MagnifySpeed,
    HideSpeed,
    HideDelay,
    LaunchBounce,
    AttentionRepeat,
    ReduceMotion,
    MenuBar,
    MenuBarSolid,
    MenuBarFullscreen,
    MenuBarHideMenus,
    ShowMenuFile,
    ShowMenuEdit,
    ShowMenuView,
    ShowMenuGo,
    ShowMenuTerminal,
    ShowMenuHistory,
    ShowMenuBookmarks,
    ShowMenuTabs,
    ShowMenuWindow,
    ShowMenuHelp,
    TrayIcons,
    BatteryPct,
    HideTaskbar,
    AppSwitcher,
    AltBacktick,
    SpotlightHotkey,
    WinShellTakeover,
    WinMemoryGuardian,
    RustClipboard,
    RustOsd,
    Language,
    InterfaceFont,
}

pub enum Change {
    Set(Key, f64, bool),
    ResetAnimations,
    ResetAll,
    Restart,
    ReclaimMemory,
    OpenSysMon,
    RestoreMenus,
}

const LANGS: [&str; 4] = ["auto", "en", "zh-CN", "id"];
const LANG_NAMES: [&str; 4] = ["System", "English", "简体中文", "Bahasa Indonesia"];
const POS_NAMES: [&str; 3] = ["Left", "Bottom", "Right"];
const TINT_NAMES: [&str; 5] = ["None", "Auto", "Dark", "Light", "Colour"];

pub fn apply(c: &mut Config, k: Key, v: f64) -> bool {
    let b = v >= 0.5;
    let i = v.round().max(0.0) as usize;
    match k {
        Key::IconSize => set_f(&mut c.icon_size, v.clamp(ICON_SIZE.0, ICON_SIZE.1)),
        Key::Magnify => set_f(&mut c.magnify, v.clamp(MAGNIFY.0, MAGNIFY.1)),
        Key::DockGap => set_f(&mut c.dock_gap, v.clamp(DOCK_GAP.0, DOCK_GAP.1)),
        Key::Position => set_s(&mut c.dock_position, POSITIONS.get(i).copied().unwrap_or("bottom")),
        Key::AutoHide => set_b(&mut c.auto_hide, b),
        Key::DockTransparent => set_b(&mut c.dock_transparent, b),
        Key::LiveGlass => set_b(&mut c.live_glass, b),
        Key::DockTint => set_s(&mut c.dock_tint, TINTS.get(i).copied().unwrap_or("none")),
        Key::DockTintColor => set_s(&mut c.dock_tint_color, TINT_COLORS.get(i).copied().unwrap_or("blue")),
        Key::DockTintStrength => set_f(&mut c.dock_tint_strength, v.clamp(0.0, 1.0)),
        Key::IconTiles => set_b(&mut c.icon_tiles, b),
        Key::ShowRecents => set_b(&mut c.show_recents, b),
        Key::DownloadsStack => set_b(&mut c.downloads_stack, b),
        Key::WindowPreview => set_b(&mut c.window_preview, b),
        Key::Badges => set_b(&mut c.badges, b),
        Key::WindowDots => set_b(&mut c.window_dots, b),
        Key::ClickCycles => set_b(&mut c.click_cycles, b),
        Key::SecondaryDocks => set_b(&mut c.secondary_docks, b),
        Key::FullscreenReveal => set_b(&mut c.fullscreen_reveal, b),
        Key::Genie => set_b(&mut c.genie, b),
        Key::GenieMs => set_f(&mut c.genie_ms, v.clamp(GENIE_MS.0, GENIE_MS.1)),
        Key::MagnifySpeed => set_f(&mut c.magnify_speed, v.clamp(SPEED.0, SPEED.1)),
        Key::HideSpeed => set_f(&mut c.hide_speed, v.clamp(SPEED.0, SPEED.1)),
        Key::HideDelay => set_f(&mut c.hide_delay_ms, v.clamp(HIDE_DELAY_MS.0, HIDE_DELAY_MS.1)),
        Key::LaunchBounce => set_b(&mut c.launch_bounce, b),
        Key::AttentionRepeat => set_b(&mut c.attention_repeat, b),
        Key::ReduceMotion => set_b(&mut c.reduce_motion, b),
        Key::MenuBar => set_b(&mut c.menu_bar, b),
        Key::MenuBarSolid => set_b(&mut c.menu_bar_solid, b),
        Key::MenuBarFullscreen => set_b(&mut c.menu_bar_fullscreen, b),
        Key::MenuBarHideMenus => set_b(&mut c.menu_bar_hide_menus, b),
        Key::ShowMenuFile => set_menu_visible(c, "File", b),
        Key::ShowMenuEdit => set_menu_visible(c, "Edit", b),
        Key::ShowMenuView => set_menu_visible(c, "View", b),
        Key::ShowMenuGo => set_menu_visible(c, "Go", b),
        Key::ShowMenuTerminal => set_menu_visible(c, "Terminal", b),
        Key::ShowMenuHistory => set_menu_visible(c, "History", b),
        Key::ShowMenuBookmarks => set_menu_visible(c, "Bookmarks", b),
        Key::ShowMenuTabs => set_menu_visible(c, "Tabs", b),
        Key::ShowMenuWindow => set_menu_visible(c, "Window", b),
        Key::ShowMenuHelp => set_menu_visible(c, "Help", b),
        Key::TrayIcons => set_b(&mut c.tray_icons, b),
        Key::BatteryPct => set_b(&mut c.battery_percent, b),
        Key::HideTaskbar => set_b(&mut c.hide_taskbar, b),
        Key::AppSwitcher => set_b(&mut c.app_switcher, b),
        Key::AltBacktick => set_b(&mut c.alt_backtick, b),
        Key::SpotlightHotkey => set_b(&mut c.spotlight_hotkey, b),
        Key::WinShellTakeover => set_b(&mut c.win_shell_takeover, b),
        Key::WinMemoryGuardian => set_b(&mut c.win_memory_guardian, b),
        Key::RustClipboard => set_b(&mut c.rust_clipboard, b),
        Key::RustOsd => set_b(&mut c.rust_osd, b),
        Key::Language => set_s(&mut c.language, LANGS.get(i).copied().unwrap_or("auto")),
        Key::InterfaceFont => {
            let fonts = crate::gfx::interface_fonts();
            let face = if i == 0 { "auto" } else { fonts.get(i - 1).map(String::as_str).unwrap_or("auto") };
            set_s(&mut c.interface_font, face)
        }
    }
}

fn set_menu_visible(c: &mut Config, name: &str, visible: bool) -> bool {
    let was_hidden = c.menu_bar_hide_menus || c.hidden_menus.iter().any(|m| m.eq_ignore_ascii_case(name));
    if visible {
        c.menu_bar_hide_menus = false;
        c.hidden_menus.retain(|m| !m.eq_ignore_ascii_case(name));
    } else if !c.hidden_menus.iter().any(|m| m.eq_ignore_ascii_case(name)) {
        c.hidden_menus.push(name.to_string());
    }
    was_hidden == visible
}

fn set_b(dst: &mut bool, v: bool) -> bool {
    let ch = *dst != v;
    *dst = v;
    ch
}
fn set_f(dst: &mut f64, v: f64) -> bool {
    let ch = (*dst - v).abs() > 1e-4;
    *dst = v;
    ch
}
fn set_s(dst: &mut String, v: &str) -> bool {
    let ch = dst != v;
    if ch {
        *dst = v.to_string();
    }
    ch
}

pub fn reset_animations(c: &mut Config) {
    let d = Config::default();
    c.genie = d.genie;
    c.genie_ms = d.genie_ms;
    c.magnify_speed = d.magnify_speed;
    c.hide_speed = d.hide_speed;
    c.hide_delay_ms = d.hide_delay_ms;
    c.launch_bounce = d.launch_bounce;
    c.attention_repeat = d.attention_repeat;
    c.reduce_motion = d.reduce_motion;
}

pub fn defaults_differing(c: &Config) -> Vec<(Key, f64)> {
    let d = Config::default();
    let mut out = Vec::new();
    let mut chk = |k: Key, cur: f64, def: f64| {
        if (cur - def).abs() > 1e-4 {
            out.push((k, def));
        }
    };
    chk(Key::IconSize, c.icon_size, d.icon_size);
    chk(Key::Magnify, c.magnify, d.magnify);
    chk(Key::DockGap, c.dock_gap, d.dock_gap);
    chk(Key::AutoHide, c.auto_hide as u8 as f64, d.auto_hide as u8 as f64);
    chk(Key::DockTransparent, c.dock_transparent as u8 as f64, d.dock_transparent as u8 as f64);
    chk(Key::LiveGlass, c.live_glass as u8 as f64, d.live_glass as u8 as f64);
    chk(Key::IconTiles, c.icon_tiles as u8 as f64, d.icon_tiles as u8 as f64);
    chk(Key::ShowRecents, c.show_recents as u8 as f64, d.show_recents as u8 as f64);
    chk(Key::DownloadsStack, c.downloads_stack as u8 as f64, d.downloads_stack as u8 as f64);
    chk(Key::WindowPreview, c.window_preview as u8 as f64, d.window_preview as u8 as f64);
    chk(Key::Badges, c.badges as u8 as f64, d.badges as u8 as f64);
    chk(Key::Genie, c.genie as u8 as f64, d.genie as u8 as f64);
    chk(Key::GenieMs, c.genie_ms, d.genie_ms);
    chk(Key::MagnifySpeed, c.magnify_speed, d.magnify_speed);
    chk(Key::HideSpeed, c.hide_speed, d.hide_speed);
    chk(Key::HideDelay, c.hide_delay_ms, d.hide_delay_ms);
    chk(Key::LaunchBounce, c.launch_bounce as u8 as f64, d.launch_bounce as u8 as f64);
    chk(Key::ReduceMotion, c.reduce_motion as u8 as f64, d.reduce_motion as u8 as f64);
    chk(Key::MenuBar, c.menu_bar as u8 as f64, d.menu_bar as u8 as f64);
    chk(Key::MenuBarSolid, c.menu_bar_solid as u8 as f64, d.menu_bar_solid as u8 as f64);
    chk(Key::MenuBarHideMenus, c.menu_bar_hide_menus as u8 as f64, d.menu_bar_hide_menus as u8 as f64);
    chk(Key::TrayIcons, c.tray_icons as u8 as f64, d.tray_icons as u8 as f64);
    chk(Key::BatteryPct, c.battery_percent as u8 as f64, d.battery_percent as u8 as f64);
    chk(Key::HideTaskbar, c.hide_taskbar as u8 as f64, d.hide_taskbar as u8 as f64);
    chk(Key::AppSwitcher, c.app_switcher as u8 as f64, d.app_switcher as u8 as f64);
    chk(Key::SpotlightHotkey, c.spotlight_hotkey as u8 as f64, d.spotlight_hotkey as u8 as f64);
    chk(Key::WinShellTakeover, c.win_shell_takeover as u8 as f64, d.win_shell_takeover as u8 as f64);
    chk(Key::WinMemoryGuardian, c.win_memory_guardian as u8 as f64, d.win_memory_guardian as u8 as f64);
    chk(Key::RustClipboard, c.rust_clipboard as u8 as f64, d.rust_clipboard as u8 as f64);
    chk(Key::RustOsd, c.rust_osd as u8 as f64, d.rust_osd as u8 as f64);
    out
}

enum Row {
    Header(&'static str),
    Switch(Key, &'static str),
    Slider(Key, &'static str, f64, f64),
    Cycle(Key, &'static str, &'static [&'static str]),
    Action(u32, &'static str),
}

const ID_TAB_BASE: u32 = 10;
const ID_ROW_BASE: u32 = 100;
const ID_RESET_ANIM: u32 = 901;
const ID_RESET_ALL: u32 = 902;
const ID_RESTART: u32 = 903;
const ID_RECLAIM_NOW: u32 = 904;
const ID_OPEN_SYSMON: u32 = 905;
const ID_RESTORE_MENUS: u32 = 906;

const TABS: [&str; 5] = ["Dock", "Motion", "Menu Bar", "Takeover", "General"];

fn rows_for(tab: usize) -> Vec<Row> {
    match tab {
        0 => vec![
            Row::Header("Layout & Glass"),
            Row::Switch(Key::DockTransparent, "Fully transparent dock"),
            Row::Switch(Key::IconTiles, "macOS icon tiles"),
            Row::Slider(Key::IconSize, "Icon size", ICON_SIZE.0, ICON_SIZE.1),
            Row::Slider(Key::Magnify, "Magnification", MAGNIFY.0, MAGNIFY.1),
            Row::Slider(Key::DockGap, "Edge gap", DOCK_GAP.0, DOCK_GAP.1),
            Row::Cycle(Key::Position, "Position", &POS_NAMES),
            Row::Switch(Key::AutoHide, "Automatically hide and show"),
            Row::Switch(Key::LiveGlass, "Live glass backdrop"),
            Row::Cycle(Key::DockTint, "Glass tint", &TINT_NAMES),
            Row::Header("Items & Behavior"),
            Row::Switch(Key::ShowRecents, "Show recent apps"),
            Row::Switch(Key::DownloadsStack, "Show Downloads stack"),
            Row::Switch(Key::WindowPreview, "Window hover previews"),
            Row::Switch(Key::Badges, "Unread badges"),
            Row::Switch(Key::WindowDots, "One dot per window"),
            Row::Switch(Key::ClickCycles, "Click cycles windows"),
            Row::Switch(Key::SecondaryDocks, "Show on all displays"),
            Row::Switch(Key::FullscreenReveal, "Reveal over full-screen apps"),
        ],
        1 => vec![
            Row::Header("GPU Genie & Springs"),
            Row::Switch(Key::Genie, "GPU Genie minimize effect"),
            Row::Slider(Key::GenieMs, "Genie duration (ms)", GENIE_MS.0, GENIE_MS.1),
            Row::Slider(Key::MagnifySpeed, "Magnification spring speed", SPEED.0, SPEED.1),
            Row::Slider(Key::HideSpeed, "Auto-hide spring speed", SPEED.0, SPEED.1),
            Row::Slider(Key::HideDelay, "Auto-hide delay (ms)", HIDE_DELAY_MS.0, HIDE_DELAY_MS.1),
            Row::Switch(Key::LaunchBounce, "Bounce icons on launch"),
            Row::Switch(Key::AttentionRepeat, "Keep bouncing for attention"),
            Row::Switch(Key::ReduceMotion, "Reduce motion"),
            Row::Action(ID_RESET_ANIM, "Reset motion defaults"),
        ],
        2 => vec![
            Row::Header("Menu Bar"),
            Row::Switch(Key::MenuBar, "Show menu bar (restart)"),
            Row::Switch(Key::MenuBarSolid, "Solid bar over maximized windows"),
            Row::Switch(Key::MenuBarFullscreen, "Keep bar over full-screen apps"),
            Row::Switch(Key::TrayIcons, "Show system tray chevron"),
            Row::Switch(Key::BatteryPct, "Show battery percentage"),
            Row::Header("Customize Menu Items"),
            Row::Switch(Key::ShowMenuFile, "Show \"File\" menu"),
            Row::Switch(Key::ShowMenuEdit, "Show \"Edit\" menu"),
            Row::Switch(Key::ShowMenuView, "Show \"View\" menu"),
            Row::Switch(Key::ShowMenuGo, "Show \"Go\" menu"),
            Row::Switch(Key::ShowMenuTerminal, "Show \"Terminal\" menu"),
            Row::Switch(Key::ShowMenuHistory, "Show \"History\" menu"),
            Row::Switch(Key::ShowMenuBookmarks, "Show \"Bookmarks\" menu"),
            Row::Switch(Key::ShowMenuTabs, "Show \"Tabs\" menu"),
            Row::Switch(Key::ShowMenuWindow, "Show \"Window\" menu"),
            Row::Switch(Key::ShowMenuHelp, "Show \"Help\" menu"),
            Row::Action(ID_RESTORE_MENUS, "Restore hidden menu items"),
        ],
        3 => vec![
            Row::Header("Rust Windows Takeover"),
            Row::Switch(Key::WinShellTakeover, "Take over Win / Win+S / Win+A / Win+N"),
            Row::Switch(Key::WinMemoryGuardian, "Reclaim Windows Shell RAM"),
            Row::Switch(Key::RustClipboard, "Native Rust Clipboard History (Win+V)"),
            Row::Switch(Key::RustOsd, "Native Rust Volume HUD OSD"),
            Row::Action(ID_RECLAIM_NOW, "Reclaim Windows Memory Now"),
            Row::Action(ID_OPEN_SYSMON, "Open Activity & Memory Monitor"),
        ],
        _ => vec![
            Row::Header("System & Shortcuts"),
            Row::Switch(Key::HideTaskbar, "Hide Windows taskbar"),
            Row::Switch(Key::AppSwitcher, "macOS Alt+Tab switcher (restart)"),
            Row::Switch(Key::AltBacktick, "Alt+` cycles app windows"),
            Row::Switch(Key::SpotlightHotkey, "Alt+Space opens Spotlight"),
            Row::Cycle(Key::Language, "Language", &LANG_NAMES),
            Row::Action(ID_RESET_ALL, "Reset all settings"),
        ],
    }
}

pub struct Settings {
    cfg: Config,
    started: [bool; 2], // [menu_bar, app_switcher]
    tab: usize,
    rows: Vec<Row>,
}

impl Settings {
    pub fn new(cfg: Config, started: [bool; 2]) -> Self {
        Self::new_tab(cfg, started, 0)
    }

    pub fn new_tab(cfg: Config, started: [bool; 2], tab: usize) -> Self {
        let tab = tab.min(TABS.len() - 1);
        Self { cfg, started, tab, rows: rows_for(tab) }
    }

    fn menu_shown(&self, name: &str) -> bool {
        !self.cfg.menu_bar_hide_menus && !self.cfg.hidden_menus.iter().any(|m| m.eq_ignore_ascii_case(name))
    }

    fn bool_of(&self, k: Key) -> bool {
        match k {
            Key::AutoHide => self.cfg.auto_hide,
            Key::DockTransparent => self.cfg.dock_transparent,
            Key::LiveGlass => self.cfg.live_glass,
            Key::IconTiles => self.cfg.icon_tiles,
            Key::ShowRecents => self.cfg.show_recents,
            Key::DownloadsStack => self.cfg.downloads_stack,
            Key::WindowPreview => self.cfg.window_preview,
            Key::Badges => self.cfg.badges,
            Key::WindowDots => self.cfg.window_dots,
            Key::ClickCycles => self.cfg.click_cycles,
            Key::SecondaryDocks => self.cfg.secondary_docks,
            Key::FullscreenReveal => self.cfg.fullscreen_reveal,
            Key::Genie => self.cfg.genie,
            Key::LaunchBounce => self.cfg.launch_bounce,
            Key::AttentionRepeat => self.cfg.attention_repeat,
            Key::ReduceMotion => self.cfg.reduce_motion,
            Key::MenuBar => self.cfg.menu_bar,
            Key::MenuBarSolid => self.cfg.menu_bar_solid,
            Key::MenuBarFullscreen => self.cfg.menu_bar_fullscreen,
            Key::MenuBarHideMenus => self.cfg.menu_bar_hide_menus,
            Key::ShowMenuFile => self.menu_shown("File"),
            Key::ShowMenuEdit => self.menu_shown("Edit"),
            Key::ShowMenuView => self.menu_shown("View"),
            Key::ShowMenuGo => self.menu_shown("Go"),
            Key::ShowMenuTerminal => self.menu_shown("Terminal"),
            Key::ShowMenuHistory => self.menu_shown("History"),
            Key::ShowMenuBookmarks => self.menu_shown("Bookmarks"),
            Key::ShowMenuTabs => self.menu_shown("Tabs"),
            Key::ShowMenuWindow => self.menu_shown("Window"),
            Key::ShowMenuHelp => self.menu_shown("Help"),
            Key::TrayIcons => self.cfg.tray_icons,
            Key::BatteryPct => self.cfg.battery_percent,
            Key::HideTaskbar => self.cfg.hide_taskbar,
            Key::AppSwitcher => self.cfg.app_switcher,
            Key::AltBacktick => self.cfg.alt_backtick,
            Key::SpotlightHotkey => self.cfg.spotlight_hotkey,
            Key::WinShellTakeover => self.cfg.win_shell_takeover,
            Key::WinMemoryGuardian => self.cfg.win_memory_guardian,
            Key::RustClipboard => self.cfg.rust_clipboard,
            Key::RustOsd => self.cfg.rust_osd,
            _ => false,
        }
    }

    fn num_of(&self, k: Key) -> f64 {
        match k {
            Key::IconSize => self.cfg.icon_size,
            Key::Magnify => self.cfg.magnify,
            Key::DockGap => self.cfg.dock_gap,
            Key::GenieMs => self.cfg.genie_ms,
            Key::MagnifySpeed => self.cfg.magnify_speed,
            Key::HideSpeed => self.cfg.hide_speed,
            Key::HideDelay => self.cfg.hide_delay_ms,
            Key::DockTintStrength => self.cfg.dock_tint_strength,
            _ => 0.0,
        }
    }

    fn idx_of(&self, k: Key) -> usize {
        match k {
            Key::Position => POSITIONS.iter().position(|&s| s == self.cfg.dock_position).unwrap_or(1),
            Key::DockTint => TINTS.iter().position(|&s| s == self.cfg.dock_tint).unwrap_or(0),
            Key::Language => LANGS.iter().position(|&s| s == self.cfg.language).unwrap_or(0),
            _ => 0,
        }
    }

    fn needs_restart(&self) -> bool {
        self.cfg.menu_bar != self.started[0] || self.cfg.app_switcher != self.started[1]
    }
}

impl Content for Settings {
    fn width(&self) -> f32 {
        520.0
    }

    fn sync_settings(&mut self, cfg: &Config) {
        self.cfg = cfg.clone();
    }

    fn draw(&mut self, ui: &mut Ui) -> f32 {
        let w = ui.w;
        let mut y = 2.0;

        // Top segmented tabs
        let tab_w = w / TABS.len() as f32;
        ui.fill(0.0, y, w, 30.0, 9.0, white(16));
        for (i, &name) in TABS.iter().enumerate() {
            let tx = i as f32 * tab_w;
            let active = i == self.tab;
            let hot = ui.hit(ID_TAB_BASE + i as u32, tx, y, tab_w, 30.0);
            if active {
                ui.fill(tx + 2.0, y + 2.0, tab_w - 4.0, 26.0, 7.0, ACCENT4);
            } else if hot {
                ui.fill(tx + 2.0, y + 2.0, tab_w - 4.0, 26.0, 7.0, white(20));
            }
            let lbl = t(name);
            let tw = ui.text_w(lbl, 12.5, if active { 600 } else { 500 });
            ui.text(
                tx + (tab_w - tw) * 0.5,
                y + 7.0,
                lbl,
                12.5,
                if active { 600 } else { 500 },
                white(if active { 255 } else { 210 }),
                tab_w - 6.0,
            );
        }
        y += 40.0;

        if self.needs_restart() {
            let hot = ui.hit(ID_RESTART, 0.0, y, w, 32.0);
            ui.fill(0.0, y, w, 32.0, 8.0, if hot { (10, 148, 255, 220) } else { (10, 132, 255, 175) });
            ui.text(12.0, y + 8.0, t("Restart MacDock to apply changes"), 12.5, 600, white(255), w - 24.0);
            y += 40.0;
        }

        for (idx, row) in self.rows.iter().enumerate() {
            let id = ID_ROW_BASE + idx as u32;
            match *row {
                Row::Header(title) => {
                    if idx > 0 {
                        y += 8.0;
                    }
                    ui.text(4.0, y, t(title), 12.0, 600, white(155), w - 8.0);
                    y += 22.0;
                }
                Row::Switch(k, label) => {
                    let hot = ui.hit(id, 0.0, y, w, 34.0);
                    ui.fill(0.0, y, w, 34.0, 8.0, white(if hot { 22 } else { 12 }));
                    ui.text(12.0, y + 9.0, t(label), 13.0, 400, white(238), w - 68.0);
                    ui.switch(id, w - 48.0, y + 7.0, self.bool_of(k));
                    y += 38.0;
                }
                Row::Slider(k, label, lo, hi) => {
                    ui.fill(0.0, y, w, 38.0, 8.0, white(12));
                    ui.text(12.0, y + 10.0, t(label), 13.0, 400, white(238), w - 212.0);
                    let val = self.num_of(k);
                    let frac = ((val - lo) / (hi - lo)).clamp(0.0, 1.0) as f32;
                    let (sx, sy, sw) = (w - 190.0, y + 16.0, 128.0);
                    let _ = ui.hit(id, sx - 6.0, y + 4.0, sw + 12.0, 30.0);
                    ui.fill(sx, sy, sw, 6.0, 3.0, white(44));
                    ui.fill(sx, sy, (sw * frac).max(6.0), 6.0, 3.0, ACCENT4);
                    ui.circle(sx + sw * frac, sy + 3.0, 7.5, white(255));
                    let txt = if hi <= 5.0 { format!("{val:.2}") } else { format!("{val:.0}") };
                    ui.text(w - 50.0, y + 11.0, &txt, 12.0, 500, white(180), 40.0);
                    y += 42.0;
                }
                Row::Cycle(k, label, names) => {
                    let hot = ui.hit(id, 0.0, y, w, 34.0);
                    ui.fill(0.0, y, w, 34.0, 8.0, white(if hot { 22 } else { 12 }));
                    ui.text(12.0, y + 9.0, t(label), 13.0, 400, white(238), w - 132.0);
                    let cur = names.get(self.idx_of(k)).copied().unwrap_or("");
                    let cur = if k == Key::Language && cur != "System" { cur } else { t(cur) };
                    let tw = ui.text_w(cur, 12.5, 500);
                    ui.fill(w - tw - 32.0, y + 5.0, tw + 20.0, 24.0, 6.0, white(24));
                    ui.text(w - tw - 22.0, y + 9.0, cur, 12.5, 500, white(240), tw + 4.0);
                    y += 38.0;
                }
                Row::Action(aid, label) => {
                    y += 6.0;
                    let hot = ui.hit(aid, 0.0, y, w, 34.0);
                    ui.fill(0.0, y, w, 34.0, 8.0, white(if hot { 32 } else { 18 }));
                    let lbl = t(label);
                    let tw = ui.text_w(lbl, 13.0, 500);
                    ui.text((w - tw) * 0.5, y + 9.0, lbl, 13.0, 500, white(235), w - 24.0);
                    y += 40.0;
                }
            }
        }
        y + 4.0
    }

    fn click(&mut self, id: u32, fx: f32) -> Cmd {
        if (ID_TAB_BASE..ID_TAB_BASE + TABS.len() as u32).contains(&id) {
            self.tab = (id - ID_TAB_BASE) as usize;
            self.rows = rows_for(self.tab);
            return Cmd::None;
        }
        match id {
            ID_RESET_ANIM => {
                reset_animations(&mut self.cfg);
                return Cmd::Emit(Ev::Settings(Change::ResetAnimations));
            }
            ID_RESET_ALL => return Cmd::Emit(Ev::Settings(Change::ResetAll)),
            ID_RESTART => return Cmd::Emit(Ev::Settings(Change::Restart)),
            ID_RECLAIM_NOW => return Cmd::Emit(Ev::Settings(Change::ReclaimMemory)),
            ID_OPEN_SYSMON => return Cmd::Emit(Ev::Settings(Change::OpenSysMon)),
            ID_RESTORE_MENUS => {
                self.cfg.menu_bar_hide_menus = false;
                self.cfg.hidden_menus.clear();
                return Cmd::Emit(Ev::Settings(Change::RestoreMenus));
            }
            _ if id >= ID_ROW_BASE => {
                let idx = (id - ID_ROW_BASE) as usize;
                match self.rows.get(idx) {
                    Some(&Row::Switch(k, _)) => {
                        let next = (!self.bool_of(k)) as u8 as f64;
                        apply(&mut self.cfg, k, next);
                        return Cmd::Emit(Ev::Settings(Change::Set(k, next, true)));
                    }
                    Some(&Row::Slider(k, _, lo, hi)) => {
                        let raw = lo + (hi - lo) * fx.clamp(0.0, 1.0) as f64;
                        let val = if hi <= 5.0 { (raw * 20.0).round() / 20.0 } else { raw.round() };
                        apply(&mut self.cfg, k, val);
                        return Cmd::Emit(Ev::Settings(Change::Set(k, val, true)));
                    }
                    Some(&Row::Cycle(k, _, names)) => {
                        let next = ((self.idx_of(k) + 1) % names.len()) as f64;
                        apply(&mut self.cfg, k, next);
                        if k == Key::Language {
                            i18n::set(&self.cfg.language);
                        }
                        return Cmd::Emit(Ev::Settings(Change::Set(k, next, true)));
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        Cmd::None
    }

    fn drag(&mut self, id: u32, fx: f32) -> Cmd {
        if id < ID_ROW_BASE {
            return Cmd::None;
        }
        let idx = (id - ID_ROW_BASE) as usize;
        let Some(&Row::Slider(k, _, lo, hi)) = self.rows.get(idx) else { return Cmd::None };
        let raw = lo + (hi - lo) * fx.clamp(0.0, 1.0) as f64;
        let val = if hi <= 5.0 { (raw * 20.0).round() / 20.0 } else { raw.round() };
        apply(&mut self.cfg, k, val);
        Cmd::Emit(Ev::Settings(Change::Set(k, val, false)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_apply_and_tab_rows_cover_switches_sliders_and_cycles() {
        let mut cfg = Config::default();
        assert!(apply(&mut cfg, Key::IconSize, 64.0));
        assert_eq!(cfg.icon_size, 64.0);
        assert!(apply(&mut cfg, Key::AutoHide, 1.0));
        assert!(cfg.auto_hide);
        assert!(apply(&mut cfg, Key::DockTransparent, 1.0));
        assert!(cfg.dock_transparent);
        assert!(apply(&mut cfg, Key::Position, 0.0));
        assert_eq!(cfg.dock_position, POSITIONS[0]);

        cfg.magnify_speed = 2.0;
        cfg.hide_delay_ms = 900.0;
        reset_animations(&mut cfg);
        assert_eq!(cfg.magnify_speed, Config::default().magnify_speed);
        assert_eq!(cfg.hide_delay_ms, Config::default().hide_delay_ms);

        for tab in 0..TABS.len() {
            assert!(!rows_for(tab).is_empty(), "settings tab {tab} must have rows");
        }
    }
}
