//! MacDock: ultra-fast GPU-accelerated macOS-style dock, menu bar, genie, Spotlight, Apps, and Switcher
//! for Windows 11 in pure Rust + Win32 + Direct3D 11 + DirectComposition.

#![windows_subsystem = "windows"]
#![recursion_limit = "256"]

mod alert;
mod anim;
mod apps;
mod backdrop;
mod badges;
mod clipboard;
mod config;
mod display;
mod dock;
mod dock_gpu;
mod dock_wings;
mod dropfiles;
mod dwrite;
mod fly_cc;
mod fly_settings;
mod fly_sysmon;
mod fly_tray;
mod flyout;
mod genie;
mod genie_gpu;
mod gfx;
mod gpu_core;
mod gpu_ui;
mod i18n;
mod icon_adjustments;
mod icon_cache;
mod launchpad;
mod menu;
mod menubar;
mod music;
mod osd;
mod picker;
mod samples;
mod shell;
mod snip;
mod spotlight;
mod switcher;
mod sysctl;
mod taskbar;
mod tile;
mod tray;
mod wechat;
mod win_takeover;
mod win_util;

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};

use windows::core::w;
use windows::Win32::Foundation::{BOOL, HWND, LPARAM, RECT};
use windows::Win32::Graphics::Dwm::DwmFlush;
use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::HiDpi::{SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};
use windows::Win32::UI::WindowsAndMessaging::*;

use config::Config;
use dock::{Act, Dock, DockEv};

pub enum Ev {
    Dock(HWND, DockEv),
    Genie(genie::GenieEv),
    Bar(menubar::BarEv),
    Fly(isize, flyout::FlyEv),
    Foreground(isize),
    MinimizeStart(isize),
    MoveSizeEnd(isize),
    Settings(fly_settings::Change),
    Spotlight,
    Notices,
    BadgesChanged,
    OpenApps,
    OpenControlCenter,
    Clipboard,
    SysMon,
    VolumeOsd,
    AlertWake,
    Alert(alert::AlertEv),
    StartSnip,
    Snip(snip::SnipEv),
    Quit,
}

thread_local! {
    static EVENTS: RefCell<Vec<Ev>> = const { RefCell::new(Vec::new()) };
}

pub fn push(e: Ev) {
    EVENTS.with(|q| q.borrow_mut().push(e));
}

/// Coalesce redundant high-frequency ticks/wakes queued while a modal menu loop ran,
/// preserving focus, quit, alert, hotkey, and user-action events intact.
pub fn coalesce_after_modal() {
    EVENTS.with(|q| {
        let mut q = q.borrow_mut();
        let mut seen_wake = false;
        let mut seen_refresh = false;
        q.retain(|ev| match ev {
            Ev::Dock(_, DockEv::Wake) => {
                if seen_wake { false } else { seen_wake = true; true }
            }
            Ev::Dock(_, DockEv::Refresh) => {
                if seen_refresh { false } else { seen_refresh = true; true }
            }
            Ev::Fly(_, flyout::FlyEv::Tick) => false,
            _ => true,
        });
    });
}

pub fn ensure_no_activate(h: HWND) {
    unsafe {
        let ex = GetWindowLongPtrW(h, GWL_EXSTYLE);
        if ex & WS_EX_NOACTIVATE.0 as isize == 0 {
            SetWindowLongPtrW(h, GWL_EXSTYLE, ex | WS_EX_NOACTIVATE.0 as isize);
        }
    }
}

const EVENT_SYSTEM_FOREGROUND: u32 = 3;
const EVENT_SYSTEM_MOVESIZEEND: u32 = 0xB;
const EVENT_SYSTEM_MINIMIZESTART: u32 = 0x16;
const WINEVENT_SKIPOWNPROCESS: u32 = 2;

unsafe extern "system" fn on_win_event(
    _: HWINEVENTHOOK,
    ev: u32,
    h: HWND,
    obj: i32,
    _: i32,
    _: u32,
    _: u32,
) {
    if obj != 0 || h.0.is_null() {
        return;
    }
    match ev {
        EVENT_SYSTEM_FOREGROUND => push(Ev::Foreground(h.0 as isize)),
        EVENT_SYSTEM_MINIMIZESTART => push(Ev::MinimizeStart(h.0 as isize)),
        EVENT_SYSTEM_MOVESIZEEND => push(Ev::MoveSizeEnd(h.0 as isize)),
        _ => {}
    }
}

struct App {
    dock: Dock,
    secondary: Vec<Dock>,
    genie: Option<genie::Genie>,
    bar: Option<menubar::MenuBar>,
    fly: Option<flyout::Flyout>,
    win: Option<flyout::Flyout>,
    alert: Option<alert::Alert>,
    snip: Option<snip::SnipOverlay>,
    fullscreen: bool,
    bar_away: bool,
    explorer_pid: Option<u32>,
    started: [bool; 2],
}

impl App {
    fn awake(&self) -> bool {
        self.dock.awake
            || self.secondary.iter().any(|d| d.awake)
            || self.genie.as_ref().is_some_and(|g| g.busy())
            || self.bar.as_ref().is_some_and(|b| b.animating())
            || self.fly.as_ref().is_some_and(|f| f.animating())
            || self.win.as_ref().is_some_and(|f| f.animating())
            || self.alert.as_ref().is_some_and(|a| a.animating())
            || osd::animating()
    }

    fn icon_for(&mut self, h: HWND, source: Option<HWND>) -> (genie::R, genie::Pour) {
        use windows::Win32::Graphics::Gdi::{MonitorFromWindow, MONITOR_DEFAULTTONEAREST};
        let mon = unsafe { MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST) };
        let dock = self
            .secondary
            .iter_mut()
            .find(|d| source.map_or(d.display.id == mon, |src| d.hwnd == src))
            .unwrap_or(&mut self.dock);
        let pour = dock.pour();
        let (x, y, w, hh) = dock.icon_rect_for(h);
        let d = dock.dpi;
        (genie::R { x: x * d, y: y * d, w: w * d, h: hh * d }, pour)
    }

    fn act(&mut self, a: Act, source: HWND) -> bool {
        match a {
            Act::Fullscreen => self.update_fullscreen(),
            Act::OpenSettings => self.open_settings(),
            Act::OpenApps => self.open_apps(),
            Act::OpenClipboard => self.open_clipboard(),
            Act::OpenSysMon => self.open_sysmon(),
            Act::RecallWeChat(session) => {
                if !session.restore() {
                    if let Some(b) = self.bar.as_ref() {
                        if let Some((_, r)) = b.extra_span(menubar::Extra::Tray) {
                            self.open_tray_recall(session, r);
                        }
                    }
                }
            }
            Act::DockClick { front, wins, active } => {
                if active {
                    genie::remember_hidden(&wins);
                    let (icon, pour) = self.icon_for(front, Some(source));
                    match self.genie.as_mut() {
                        Some(g) => g.minimize(front, wins, icon, pour),
                        None => genie::minimize_all(&wins),
                    }
                } else {
                    let hidden = genie::take_hidden(&wins);
                    let minimized: Vec<HWND> = wins
                        .iter()
                        .copied()
                        .filter(|&h| unsafe { IsIconic(h) }.as_bool() || hidden.contains(&h))
                        .collect();
                    if minimized.is_empty() {
                        shell::activate(front);
                    } else {
                        let (icon, pour) = self.icon_for(front, Some(source));
                        match self.genie.as_mut() {
                            Some(g) => g.restore(front, minimized, icon, pour),
                            None => genie::restore_async(front, minimized),
                        }
                    }
                }
            }
            Act::Minimize { fg, wins } => {
                let (icon, pour) = self.icon_for(fg, Some(source));
                match self.genie.as_mut() {
                    Some(g) => g.minimize(fg, wins, icon, pour),
                    None => genie::minimize_all(&wins),
                }
            }
            Act::Restore { front, minimized } => {
                let (icon, pour) = self.icon_for(front, Some(source));
                match self.genie.as_mut() {
                    Some(g) => g.restore(front, minimized, icon, pour),
                    None => genie::restore_async(front, minimized),
                }
            }
        }
        true
    }

    fn update_fullscreen(&mut self) {
        let mut monitors = Vec::with_capacity(1 + self.secondary.len());
        monitors.push(self.dock.display.rect);
        for d in &self.secondary {
            monitors.push(d.display.rect);
        }
        let fs = fullscreen_monitors(&monitors);
        let primary_fs = fs.first().copied().unwrap_or(false);
        self.fullscreen = primary_fs;
        self.dock.set_fullscreen(primary_fs);
        for (i, d) in self.secondary.iter_mut().enumerate() {
            d.set_fullscreen(fs.get(i + 1).copied().unwrap_or(false));
        }
        let bar_hide = primary_fs && !self.dock.config().menu_bar_fullscreen;
        if let Some(b) = self.bar.as_mut() {
            if bar_hide != self.bar_away {
                self.bar_away = bar_hide;
                b.set_hidden(bar_hide);
            }
            b.set_over_app(primary_fs && !bar_hide);
            b.poll_covered();
        }
    }

    fn open_next_alert(&mut self) {
        if self.alert.is_some() {
            return;
        }
        let Some(req) = alert::pop_pending() else { return };
        self.close_flyout();
        flyout::finish_exit(None);
        unsafe {
            let _ = DwmFlush();
        }
        let motion = !self.dock.config().reduce_motion;
        self.alert = alert::Alert::open(req, motion);
    }

    fn start_snip(&mut self) {
        if self.snip.is_some() {
            return;
        }
        // Capture BEFORE dismissing any open Flyout / Alert so Control Center, Wi-Fi,
        // Notifications, Launchpad, and Apple/App menus can be screenshotted cleanly!
        let cap = snip::take_staged_capture().or_else(snip::capture_virtual_screen);
        let overlay = cap.and_then(snip::SnipOverlay::open_captured);
        if overlay.is_some() {
            if let Some(a) = self.alert.take() {
                a.close(false);
            }
            self.close_flyout_immediate();
            flyout::finish_exit(None);
            self.snip = overlay;
        }
    }

    fn close_flyout_immediate(&mut self) {
        if let Some(mut f) = self.fly.take() {
            f.close_immediate();
        }
        if let Some(b) = self.bar.as_mut() {
            b.set_open_extra(None);
        }
    }

    fn close_flyout(&mut self) {
        if let Some(mut f) = self.fly.take() {
            f.close();
        }
        if let Some(b) = self.bar.as_mut() {
            b.set_open_extra(None);
        }
    }

    fn open_tray_recall(&mut self, session: wechat::Session, right_px: i32) {
        self.close_flyout();
        let top_px = self.bar.as_ref().map_or(0, |b| b.bottom_px());
        let (_, _, dpi) = display::Display::primary().dimensions();
        let content: Box<dyn flyout::Content> = Box::new(fly_tray::TrayFly::new_recall(session));
        let f = flyout::Flyout::open(menubar::Extra::Tray, content, right_px, top_px, dpi);
        self.fly = Some(f);
        if let Some(b) = self.bar.as_mut() {
            b.set_open_extra(Some(menubar::Extra::Tray));
        }
    }

    fn toggle_flyout(&mut self, kind: menubar::Extra, right_px: i32) {
        if kind == menubar::Extra::Settings {
            self.open_settings();
            return;
        }
        let same = self.fly.as_ref().is_some_and(|f| f.kind == kind);
        self.close_flyout();
        if same {
            return;
        }
        let top_px = self.bar.as_ref().map_or(0, |b| b.bottom_px());
        let (_, dpi) = if kind.centred() {
            display::cursor_work_area()
        } else {
            let (_, _, d) = display::Display::primary().dimensions();
            (windows::Win32::Foundation::RECT::default(), d)
        };
        let motion = !self.dock.config().reduce_motion;
        let content: Box<dyn flyout::Content> = match kind {
            menubar::Extra::Tray => Box::new(fly_tray::TrayFly::new()),
            menubar::Extra::ControlCenter => Box::new(fly_cc::ControlCenter::new()),
            menubar::Extra::Launchpad => Box::new(apps::Apps::new(motion)),
            menubar::Extra::Spotlight => Box::new(spotlight::Spotlight::new(motion)),
            menubar::Extra::Notifications => Box::new(badges::Center::new()),
            menubar::Extra::Clipboard => Box::new(clipboard::ClipboardFlyout::new()),
            menubar::Extra::SysMon => Box::new(fly_sysmon::SysMonFlyout::new()),
            menubar::Extra::Settings => return,
        };
        let f = flyout::Flyout::open(kind, content, right_px, top_px, dpi);
        self.fly = Some(f);
        if let Some(b) = self.bar.as_mut() {
            b.set_open_extra(Some(kind));
        }
    }

    fn open_settings(&mut self) {
        self.open_settings_tab(0);
    }

    fn open_settings_tab(&mut self, tab: usize) {
        if let Some(w) = self.win.take() {
            let mut w = w;
            w.close_immediate();
        }
        let (_, dpi) = display::cursor_work_area();
        let content = Box::new(fly_settings::Settings::new_tab(self.dock.config().clone(), self.started, tab));
        self.win = Some(flyout::Flyout::open(menubar::Extra::Settings, content, 0, 0, dpi));
    }

    fn open_apps(&mut self) {
        self.toggle_flyout(menubar::Extra::Launchpad, 0);
    }

    fn open_spotlight(&mut self) {
        self.toggle_flyout(menubar::Extra::Spotlight, 0);
    }

    fn open_clipboard(&mut self) {
        self.toggle_flyout(menubar::Extra::Clipboard, 0);
    }

    fn open_sysmon(&mut self) {
        self.toggle_flyout(menubar::Extra::SysMon, 0);
    }

    fn open_control_center(&mut self) {
        let right = self
            .bar
            .as_ref()
            .and_then(|b| b.extra_span(menubar::Extra::ControlCenter))
            .map(|(_, r)| r)
            .unwrap_or_else(|| display::cursor_work_area().0.right - 16);
        self.toggle_flyout(menubar::Extra::ControlCenter, right);
    }

    fn sync_takeover(&self) {
        let c = self.dock.config();
        win_takeover::update_flags(win_takeover::TakeoverFlags {
            shell_hotkeys: c.win_shell_takeover,
            memory_guardian: c.win_memory_guardian,
            rust_clipboard: c.rust_clipboard,
            rust_osd: c.rust_osd,
        });
        clipboard::set_enabled(c.rust_clipboard);
    }

    fn on_settings(&mut self, ch: fly_settings::Change) -> bool {
        use fly_settings::{Change, Key};
        let old = self.dock.config().clone();
        let mut done = true;
        match ch {
            Change::Restart => return !restart(),
            Change::ReclaimMemory => {
                win_takeover::reclaim_async();
                return true;
            }
            Change::OpenSysMon => {
                self.open_sysmon();
                return true;
            }
            Change::RestoreMenus => {
                self.dock.update_config(|c| {
                    c.menu_bar_hide_menus = false;
                    c.hidden_menus.clear();
                });
                if let Some(b) = self.bar.as_mut() {
                    b.set_menu_visibility(false, Vec::new());
                }
                return true;
            }
            Change::ResetAnimations => {
                self.dock.update_config(fly_settings::reset_animations);
            }
            Change::ResetAll => {
                self.dock.update_config(|c| c.hidden_menus.clear());
                if let Some(b) = self.bar.as_mut() {
                    b.set_menu_visibility(false, Vec::new());
                }
                for (k, v) in fly_settings::defaults_differing(self.dock.config()) {
                    self.on_settings(Change::Set(k, v, true));
                }
                return true;
            }
            Change::Set(k, v, d) => {
                done = d;
                let mut changed = false;
                self.dock.update_config(|c| changed = fly_settings::apply(c, k, v));
                if !changed && !done {
                    return true;
                }
                let c = self.dock.config().clone();
                match k {
                    Key::SpotlightHotkey => {
                        if old.spotlight_hotkey != c.spotlight_hotkey
                            && !set_spotlight_hotkey(self.dock.hwnd, c.spotlight_hotkey)
                        {
                            self.dock.update_config(|cfg| cfg.spotlight_hotkey = old.spotlight_hotkey);
                        }
                    }
                    Key::AltBacktick => switcher::set_backtick(c.alt_backtick),
                    Key::MenuBarFullscreen => self.update_fullscreen(),
                    Key::Genie => {
                        if c.genie && self.genie.is_none() {
                            let mut g = genie::Genie::new();
                            g.start();
                            self.genie = Some(g);
                        } else if !c.genie {
                            if let Some(mut g) = self.genie.take() {
                                g.stop();
                            }
                        }
                    }
                    Key::InterfaceFont => {
                        gfx::set_interface_font(&c.interface_font);
                        if let Some(b) = self.bar.as_mut() {
                            b.redraw();
                        }
                    }
                    Key::Language => {
                        i18n::set(&c.language);
                        if let Some(w) = &self.win {
                            let title = shell::wide(i18n::t("Dock Settings"));
                            unsafe {
                                let _ = SetWindowTextW(w.hwnd, windows::core::PCWSTR(title.as_ptr()));
                            }
                        }
                        if let Some(b) = self.bar.as_mut() {
                            b.redraw();
                        }
                    }
                    Key::HideTaskbar => {
                        if c.hide_taskbar {
                            taskbar::hide();
                        } else {
                            taskbar::restore(false);
                        }
                    }
                    Key::MenuBarSolid => {
                        if let Some(b) = self.bar.as_mut() {
                            b.set_solid_option(c.menu_bar_solid);
                        }
                    }
                    Key::MenuBarHideMenus
                    | Key::ShowMenuFile
                    | Key::ShowMenuEdit
                    | Key::ShowMenuView
                    | Key::ShowMenuGo
                    | Key::ShowMenuTerminal
                    | Key::ShowMenuHistory
                    | Key::ShowMenuBookmarks
                    | Key::ShowMenuTabs
                    | Key::ShowMenuWindow
                    | Key::ShowMenuHelp => {
                        if let Some(b) = self.bar.as_mut() {
                            b.set_menu_visibility(c.menu_bar_hide_menus, c.hidden_menus.clone());
                        }
                    }
                    Key::ReduceMotion => {
                        if let Some(b) = self.bar.as_mut() {
                            b.set_reduce_motion(c.reduce_motion);
                        }
                    }
                    Key::BatteryPct | Key::TrayIcons => {
                        let (o, on) = match k {
                            Key::BatteryPct => (menubar::BarOpt::BatteryPercent, c.battery_percent),
                            _ => (menubar::BarOpt::TrayIcons, c.tray_icons),
                        };
                        if let Some(b) = self.bar.as_mut() {
                            b.set_option(o, on);
                        }
                    }
                    Key::WinShellTakeover | Key::WinMemoryGuardian | Key::RustClipboard | Key::RustOsd => {
                        self.sync_takeover();
                    }
                    _ => {}
                }
            }
        }
        self.dock.settings_changed(&old, done);
        if old.secondary_docks != self.dock.cfg.secondary_docks || old.dock_position != self.dock.cfg.dock_position {
            self.refresh_displays(false);
        }
        self.sync_config(self.dock.hwnd, done);
        self.apply_genie_timing();
        true
    }

    fn refresh_displays(&mut self, settled: bool) {
        let edge = config::DockEdge::parse(&self.dock.cfg.dock_position);
        let primary = display::dock_monitor(edge);
        if settled && primary == self.dock.display {
            self.dock.apply_display();
        } else {
            self.dock.place_on(primary);
        }
        let wanted = if edge.vertical() || !self.dock.cfg.secondary_docks {
            Vec::new()
        } else {
            display::secondary()
        };
        self.secondary.retain_mut(|dock| {
            if let Some(d) = wanted.iter().find(|d| d.id == dock.display.id) {
                if settled || *d != dock.display {
                    dock.display = *d;
                    dock.apply_display();
                }
                true
            } else {
                destroy_dock(dock);
                false
            }
        });
        for d in wanted {
            if self.secondary.iter().any(|dock| dock.display.id == d.id) {
                continue;
            }
            let hwnd = dock::create_window();
            dropfiles::register(hwnd);
            let mut dock = Dock::new(hwnd, self.dock.cfg.clone(), d);
            dock.start();
            self.secondary.push(dock);
        }
    }

    fn sync_config(&mut self, source: HWND, relayout: bool) {
        let cfg = if source == self.dock.hwnd {
            if !std::mem::take(&mut self.dock.config_dirty) {
                return;
            }
            if self.secondary.is_empty() && self.win.is_none() {
                return;
            }
            self.dock.cfg.clone()
        } else {
            let Some(d) = self.secondary.iter_mut().find(|d| d.hwnd == source) else { return };
            if !std::mem::take(&mut d.config_dirty) {
                return;
            }
            self.dock.mirror_config(&d.cfg, relayout);
            self.dock.cfg.clone()
        };
        if let Some(w) = self.win.as_mut() {
            w.sync_settings(&cfg);
        }
        for d in &mut self.secondary {
            if d.hwnd != source {
                d.mirror_config(&cfg, relayout);
            }
        }
    }

    fn apply_genie_timing(&mut self) {
        let c = self.dock.config();
        flyout::set_motion(!c.reduce_motion);
        crate::backdrop::PANEL_LIVE.store(c.live_glass, std::sync::atomic::Ordering::Relaxed);
        let secs = (c.genie_secs(false), c.genie_secs(true));
        if let Some(g) = self.genie.as_mut() {
            g.secs = secs;
        }
    }

    fn handle(&mut self, e: Ev) -> bool {
        match e {
            Ev::Dock(source, de) => {
                if matches!(de, DockEv::WallpaperCheck) {
                    if source == self.dock.hwnd && self.fly.is_none() && !self.genie.as_ref().is_some_and(|g| g.busy()) {
                        let sig = gfx::wallpaper_sig();
                        gfx::wallpaper_probe(|| {
                            self.dock.check_wallpaper(sig);
                            for d in &mut self.secondary {
                                d.check_wallpaper(sig);
                            }
                        });
                    }
                    return true;
                }
                let primary = source == self.dock.hwnd;
                if !primary && matches!(de, DockEv::DisplayChanged) {
                    self.dock.handle(DockEv::DisplayChanged);
                    return true;
                }
                if primary && matches!(de, DockEv::DisplaySettled) {
                    self.dock.handle(de);
                    gfx::forget_desktop();
                    sysctl::reset_brightness_probe();
                    picker::hide();
                    self.refresh_displays(true);
                    self.update_fullscreen();
                    return true;
                }
                if primary && matches!(de, DockEv::Backdrop(true)) {
                    for d in &mut self.secondary {
                        d.handle(DockEv::Backdrop(true));
                    }
                }
                if primary && matches!(de, DockEv::Refresh) {
                    if self.fly.is_none() && self.win.is_none() && flyout::release_closed_panels() {
                        launchpad::trim_icons();
                    }
                    if let Some(g) = self.genie.as_mut() {
                        g.poll_idle_release();
                    }
                    win_takeover::periodic_tick();
                    if let Some(pid) = taskbar::explorer_pid() {
                        if self.explorer_pid != Some(pid) {
                            self.explorer_pid = Some(pid);
                            if let Some(g) = &mut self.genie {
                                g.handle(genie::GenieEv::Display);
                            }
                            gfx::forget_desktop();
                            if let Some(b) = self.bar.as_mut() {
                                b.shell_restarted();
                            }
                            self.dock.shell_restarted();
                            for d in &mut self.secondary {
                                d.shell_restarted();
                            }
                        }
                        if let Some(b) = self.bar.as_mut() {
                            b.ensure_reservation();
                        }
                        self.dock.ensure_reservation();
                        for d in &mut self.secondary {
                            d.ensure_reservation();
                        }
                    }
                    self.update_fullscreen();
                }
                let action = if primary {
                    self.dock.handle(de)
                } else {
                    let Some(d) = self.secondary.iter_mut().find(|d| d.hwnd == source) else { return true };
                    d.handle(de)
                };
                self.sync_config(source, true);
                if let Some(a) = action {
                    return self.act(a, source);
                }
            }
            Ev::Foreground(h) => {
                let hwnd = HWND(h as *mut _);
                self.update_fullscreen();
                for d in &mut self.secondary {
                    d.on_foreground(hwnd);
                }
                if !unsafe { IsIconic(hwnd) }.as_bool() {
                    let _ = genie::take_hidden(&[hwnd]);
                }
                self.dock.on_foreground(hwnd);
                if let Some(b) = self.bar.as_mut() {
                    b.on_foreground(hwnd);
                }
                if let Some(g) = self.genie.as_mut() {
                    g.on_foreground_or_moved(hwnd);
                }
            }
            Ev::MoveSizeEnd(h) => {
                if let Some(g) = self.genie.as_mut() {
                    g.on_foreground_or_moved(HWND(h as *mut _));
                }
            }
            Ev::MinimizeStart(h) => {
                if self.genie.is_some() {
                    let (icon, pour) = self.icon_for(HWND(h as *mut _), None);
                    self.genie.as_mut().unwrap().on_minimize_start(HWND(h as *mut _), icon, pour);
                }
            }
            Ev::Bar(be) => {
                let Some(b) = self.bar.as_mut() else { return true };
                b.auto_hide_dock = self.dock.auto_hide();
                match b.handle(be) {
                    Some(menubar::BarAct::ToggleAutoHide) => {
                        let on = !self.dock.auto_hide();
                        self.dock.set_auto_hide(on);
                    }
                    Some(menubar::BarAct::Fullscreen) => self.update_fullscreen(),
                    Some(menubar::BarAct::Option(o, on)) => {
                        self.dock.update_config(|c| match o {
                            menubar::BarOpt::BatteryPercent => c.battery_percent = on,
                            menubar::BarOpt::TrayIcons => c.tray_icons = on,
                        });
                    }
                    Some(menubar::BarAct::MenuVisibility(hide_all, hidden)) => {
                        self.dock.update_config(|c| {
                            c.menu_bar_hide_menus = hide_all;
                            c.hidden_menus = hidden;
                        });
                        if let Some(w) = self.win.as_mut() {
                            w.sync_settings(self.dock.config());
                        }
                    }
                    Some(menubar::BarAct::OpenMenuSettings) => self.open_settings_tab(2),
                    Some(menubar::BarAct::Flyout(kind, r)) => self.toggle_flyout(kind, r),
                    Some(menubar::BarAct::OpenSettings) => self.open_settings(),
                    None => {}
                }
            }
            Ev::Fly(h, fe) if self.win.as_ref().is_some_and(|w| w.hwnd.0 as isize == h) => {
                if let Some(flyout::Cmd::Close) = self.win.as_mut().and_then(|w| w.handle(fe)) {
                    if let Some(mut w) = self.win.take() {
                        w.close();
                    }
                }
            }
            Ev::Fly(h, fe) => {
                if let Some(cmd) = self.fly.as_mut().filter(|f| f.hwnd.0 as isize == h).and_then(|f| f.handle(fe)) {
                    self.close_flyout();
                    match cmd {
                        flyout::Cmd::Launch(t) => shell::launch(&t),
                        flyout::Cmd::Pin(t) => self.dock.pin(&t),
                        flyout::Cmd::Manage(t, c) => {
                            if apps::manage(self.dock.hwnd, &t, c) {
                                self.dock.pin(&t);
                            }
                        }
                        flyout::Cmd::Copy(s) => {
                            let _ = shell::copy_text(&s);
                        }
                        flyout::Cmd::PasteClipboard(s, target) => {
                            clipboard::paste_into(s, target);
                        }
                        flyout::Cmd::Settings => self.open_settings(),
                        _ => {}
                    }
                }
            }
            Ev::Settings(ch) => return self.on_settings(ch),
            Ev::Spotlight => self.open_spotlight(),
            Ev::OpenApps => self.open_apps(),
            Ev::OpenControlCenter => self.open_control_center(),
            Ev::Clipboard => self.open_clipboard(),
            Ev::SysMon => self.open_sysmon(),
            Ev::VolumeOsd => osd::trigger_volume(),
            Ev::Quit => return false,
            Ev::AlertWake => self.open_next_alert(),
            Ev::Alert(ae) => {
                let outcome = self.alert.as_mut().map(|a| a.handle(ae));
                match outcome {
                    Some(alert::AlertOutcome::Cancel) => {
                        if let Some(a) = self.alert.take() {
                            a.close(false);
                        }
                        if alert::has_pending() {
                            self.open_next_alert();
                        }
                    }
                    Some(alert::AlertOutcome::Confirm) => {
                        if let Some(a) = self.alert.take() {
                            a.close(true);
                        }
                        if alert::has_pending() {
                            self.open_next_alert();
                        }
                    }
                    _ => {}
                }
            }
            Ev::StartSnip => self.start_snip(),
            Ev::Snip(se) => {
                if let Some((snip::SnipOutcome::Finished, crop)) = self.snip.as_mut().map(|s| s.handle(se)) {
                    if let Some(s) = self.snip.take() {
                        s.close(crop);
                    }
                }
            }
            Ev::BadgesChanged => {
                self.dock.reload_badges();
                for d in &mut self.secondary {
                    d.reload_badges();
                }
            }
            Ev::Notices => {
                let (wa, mon_dpi) = display::cursor_work_area();
                let right = wa.right - 10;
                if self.bar.is_some() {
                    self.toggle_flyout(menubar::Extra::Notifications, right);
                } else {
                    let same = self.fly.as_ref().is_some_and(|f| f.kind == menubar::Extra::Notifications);
                    self.close_flyout();
                    if !same {
                        self.fly = Some(flyout::Flyout::open(
                            menubar::Extra::Notifications,
                            Box::new(badges::Center::new()),
                            right,
                            wa.top + 8,
                            mon_dpi,
                        ));
                    }
                }
            }
            Ev::Genie(ge) => {
                if let Some(g) = self.genie.as_mut() {
                    g.handle(ge);
                }
            }
        }
        self.sync_config(self.dock.hwnd, true);
        true
    }
}

fn destroy_dock(d: &mut Dock) {
    d.shutdown();
    dropfiles::unregister(d.hwnd);
    unsafe {
        let _ = DestroyWindow(d.hwnd);
    }
}

fn restart() -> bool {
    let Ok(exe) = std::env::current_exe() else { return false };
    std::process::Command::new(exe).arg("--restart").spawn().is_ok()
}

#[derive(Clone, Copy, Debug)]
struct ZWindow {
    rect: RECT,
    borderless: bool,
    topmost: bool,
}

fn rect_intersection_area(a: RECT, b: RECT) -> i64 {
    let w = (a.right.min(b.right) - a.left.max(b.left)).max(0) as i64;
    let h = (a.bottom.min(b.bottom) - a.top.max(b.top)).max(0) as i64;
    w * h
}

/// Pure per-monitor Z-order fullscreen resolver: walks top-level windows from front to back
/// so a fullscreen app on monitor B hides monitor B's dock independently while monitor A stays
/// visible, and clicking MacDock or another monitor never clears monitor B's fullscreen state.
fn resolve_monitor_fullscreen(monitors: &[RECT], windows: &[ZWindow]) -> Vec<bool> {
    let mut resolved: Vec<Option<bool>> = vec![None; monitors.len()];
    let mut remaining = monitors.len();
    for w in windows {
        if remaining == 0 {
            break;
        }
        for (i, &m) in monitors.iter().enumerate() {
            if resolved[i].is_some() {
                continue;
            }
            let covers = w.rect.left <= m.left
                && w.rect.top <= m.top
                && w.rect.right >= m.right
                && w.rect.bottom >= m.bottom;
            if covers && w.borderless {
                resolved[i] = Some(true);
                remaining -= 1;
            } else if !w.topmost {
                let m_area = ((m.right - m.left).max(1) as i64) * ((m.bottom - m.top).max(1) as i64);
                let inter = rect_intersection_area(w.rect, m);
                if inter * 5 >= m_area {
                    resolved[i] = Some(false);
                    remaining -= 1;
                }
            }
        }
    }
    resolved.into_iter().map(|v| v.unwrap_or(false)).collect()
}

fn enum_z_windows() -> Vec<ZWindow> {
    use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
    struct State {
        self_pid: u32,
        out: Vec<ZWindow>,
    }
    const OVERLAYS: [&str; 6] = [
        "ScreenClippingHost.exe",
        "SnippingTool.exe",
        "ScreenSketch.exe",
        "ShareX.exe",
        "PowerToys.ScreenRuler.exe",
        "PowerToys.ColorPickerUI.exe",
    ];
    unsafe extern "system" fn each(h: HWND, lp: LPARAM) -> BOOL {
        let st = &mut *(lp.0 as *mut State);
        if !IsWindowVisible(h).as_bool() || IsIconic(h).as_bool() {
            return true.into();
        }
        let pid = shell::window_pid(h);
        if pid == 0 || pid == st.self_pid {
            return true.into();
        }
        let ex = GetWindowLongPtrW(h, GWL_EXSTYLE);
        if ex & (WS_EX_TOOLWINDOW.0 as isize | WS_EX_TRANSPARENT.0 as isize) != 0 {
            return true.into();
        }
        let mut cloaked = 0u32;
        let _ = DwmGetWindowAttribute(h, DWMWA_CLOAKED, &mut cloaked as *mut u32 as *mut _, 4);
        if cloaked != 0 {
            return true.into();
        }
        let mut cls = [0u16; 64];
        let n = GetClassNameW(h, &mut cls) as usize;
        let cls = String::from_utf16_lossy(&cls[..n]);
        if matches!(cls.as_str(), "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd") {
            return true.into();
        }
        if shell::exe_name(pid).is_some_and(|n| OVERLAYS.iter().any(|o| shell::eq_ic(o, &n))) {
            return true.into();
        }
        let mut rect = RECT::default();
        if GetWindowRect(h, &mut rect).is_err() || rect.right <= rect.left || rect.bottom <= rect.top {
            return true.into();
        }
        let style = GetWindowLongPtrW(h, GWL_STYLE);
        let borderless = (style & WS_CAPTION.0 as isize) != WS_CAPTION.0 as isize;
        let topmost = (ex & WS_EX_TOPMOST.0 as isize) != 0;
        st.out.push(ZWindow { rect, borderless, topmost });
        true.into()
    }
    let mut st = State { self_pid: std::process::id(), out: Vec::with_capacity(64) };
    unsafe {
        let _ = EnumWindows(Some(each), LPARAM(&mut st as *mut State as isize));
    }
    st.out
}

fn fullscreen_monitors(monitors: &[RECT]) -> Vec<bool> {
    if monitors.is_empty() {
        return Vec::new();
    }
    let windows = enum_z_windows();
    resolve_monitor_fullscreen(monitors, &windows)
}

static NOTICES_HOTKEY_OK: AtomicBool = AtomicBool::new(false);

fn set_spotlight_hotkey(hwnd: HWND, on: bool) -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::{RegisterHotKey, UnregisterHotKey, MOD_ALT, MOD_NOREPEAT, VK_SPACE};
    unsafe {
        if on {
            RegisterHotKey(hwnd, 1, MOD_ALT | MOD_NOREPEAT, VK_SPACE.0 as u32).is_ok()
        } else {
            UnregisterHotKey(hwnd, 1).is_ok()
        }
    }
}

pub(crate) fn handle_takeover_act(act: usize) {
    match act {
        win_takeover::ACT_APPS => push(Ev::OpenApps),
        win_takeover::ACT_SPOTLIGHT => push(Ev::Spotlight),
        win_takeover::ACT_CONTROL_CENTER => push(Ev::OpenControlCenter),
        win_takeover::ACT_NOTICES => push(Ev::Notices),
        win_takeover::ACT_CLIPBOARD => push(Ev::Clipboard),
        win_takeover::ACT_VOLUME_OSD => push(Ev::VolumeOsd),
        win_takeover::ACT_SNIP => push(Ev::StartSnip),
        _ => {}
    }
}

pub(crate) fn handle_hotkey(id: usize) {
    if id == 1 {
        push(Ev::Spotlight);
    } else if id == 3 && NOTICES_HOTKEY_OK.load(Ordering::Relaxed) {
        push(Ev::Notices);
    }
}

fn handle_thread_msg(msg: &MSG) {
    if msg.hwnd.0.is_null() {
        if msg.message == WM_HOTKEY {
            handle_hotkey(msg.wParam.0);
        } else if msg.message == win_takeover::WM_TAKEOVER_ACT {
            handle_takeover_act(msg.wParam.0);
        } else if msg.message == alert::WM_ALERT_WAKE {
            push(Ev::AlertWake);
        }
    }
}

fn init_headless_env() {
    let cfg = Config::load();
    i18n::set(&cfg.language);
    gfx::load_fonts();
    gfx::set_interface_font(&cfg.interface_font);
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }
}

fn verify_surfaces_cli(out_dir: &std::path::Path) -> i32 {
    init_headless_env();
    gpu_ui::reset_telemetry();
    if let Err(e) = std::fs::create_dir_all(out_dir) {
        eprintln!("failed to create {}: {e}", out_dir.display());
        return 1;
    }

    let mut errors: Vec<String> = Vec::new();
    let mut record_err = |label: &str, res: Result<(), String>| {
        if let Err(e) = res {
            errors.push(format!("{label}: {e}"));
        }
    };

    record_err("Dock", dock_gpu::render_offscreen_sample(out_dir).map(|_| ()));
    record_err("Genie", genie_gpu::render_offscreen_sample(out_dir).map(|_| ()));
    record_err("MenuBar", menubar::render_offscreen_sample(out_dir).map(|_| ()));
    record_err("Menu", menu::render_offscreen_sample(out_dir).map(|_| ()));
    record_err("Flyouts", samples::render_flyout_samples(out_dir).map(|_| ()));
    record_err("Osd", osd::render_offscreen_sample(out_dir).map(|_| ()));
    record_err("Alert", alert::render_offscreen_sample(out_dir).map(|_| ()));
    record_err("Snip", snip::render_offscreen_sample(out_dir).map(|_| ()));
    record_err("Picker", picker::render_offscreen_sample(out_dir).map(|_| ()));
    record_err("Switcher", switcher::render_offscreen_sample(out_dir).map(|_| ()));

    let required = [
        "Dock",
        "Genie",
        "MenuBar",
        "Menu",
        "ControlCenter",
        "Launchpad",
        "Spotlight",
        "Notifications",
        "Clipboard",
        "SysMon",
        "Tray",
        "Settings",
        "Osd",
        "Alert",
        "Snip",
        "Picker",
        "Switcher",
    ];
    let snap = gpu_ui::snapshot_telemetry();
    let mut missing_or_bad = Vec::new();
    for name in required {
        match snap.iter().find(|t| t.name == name) {
            Some(t) if t.backend == "d3d11_dcomp" && t.frames_presented > 0 => {}
            Some(t) => missing_or_bad.push(format!("{name}: backend={}, frames={}", t.backend, t.frames_presented)),
            None => missing_or_bad.push(format!("{name}: missing")),
        }
    }

    let json_items: Vec<serde_json::Value> = snap
        .iter()
        .map(|t| {
            serde_json::json!({
                "name": t.name,
                "backend": t.backend,
                "frames_presented": t.frames_presented,
                "last_cpu_us": t.last_cpu_us,
                "size_px": [t.size_px.0, t.size_px.1],
                "cached_textures": t.cached_textures,
            })
        })
        .collect();
    println!("{}", serde_json::to_string_pretty(&json_items).unwrap_or_else(|_| "[]".into()));

    if !errors.is_empty() || !missing_or_bad.is_empty() {
        for e in errors.iter().chain(missing_or_bad.iter()) {
            eprintln!("verify-surfaces error: {e}");
        }
        1
    } else {
        0
    }
}

fn summarize_bench(
    name: &str,
    mut times_ms: Vec<f64>,
    readback_mean_ms: f64,
    snap: &[gpu_ui::SurfaceTelemetry],
) -> serde_json::Value {
    times_ms.sort_by(|a, b| a.total_cmp(b));
    let n = times_ms.len().max(1);
    let mean = times_ms.iter().sum::<f64>() / n as f64;
    let p50 = times_ms[(n / 2).min(n - 1)];
    let p95 = times_ms[((n * 95) / 100).min(n - 1)];
    let max = times_ms[n - 1];
    let tele = snap.iter().find(|t| t.name == name);
    serde_json::json!({
        "surface": name,
        "frames": times_ms.len(),
        "mean_ms": (mean * 1000.0).round() / 1000.0,
        "p50_ms": (p50 * 1000.0).round() / 1000.0,
        "p95_ms": (p95 * 1000.0).round() / 1000.0,
        "max_ms": (max * 1000.0).round() / 1000.0,
        "readback_mean_ms": (readback_mean_ms * 1000.0).round() / 1000.0,
        "backend": tele.map_or("d3d11_dcomp", |t| t.backend),
        "gpu_textures": tele.map_or(0, |t| t.cached_textures),
    })
}

fn bench_gpu_surface_frames(
    name: &str,
    w: u32,
    h: u32,
    frames: usize,
    setup: impl FnOnce(&mut gpu_ui::GpuSurface, &mut gpu_ui::GpuDrawList),
    per_frame: impl Fn(usize, &mut gpu_ui::GpuSurface, &mut gpu_ui::GpuDrawList) -> gpu_ui::FrameOpts,
) -> Result<(Vec<f64>, f64), String> {
    let mut gpu = gpu_ui::GpuSurface::new_offscreen(name, w, h)
        .map_err(|e| format!("{name} bench init: {e}"))?;
    let mut dl = gpu_ui::GpuDrawList::new();
    setup(&mut gpu, &mut dl);
    const WARMUP: usize = 2;
    for _ in 0..WARMUP {
        let opts = per_frame(0, &mut gpu, &mut dl);
        let _ = gpu
            .render_offscreen_timed(&mut dl, opts, w, h)
            .map_err(|e| format!("{name} bench warmup: {e}"))?;
    }
    let mut times = Vec::with_capacity(frames);
    let mut rb_sum = 0.0f64;
    for i in 0..frames {
        let opts = per_frame(i, &mut gpu, &mut dl);
        let (_, submit_ms, readback_ms) = gpu
            .render_offscreen_timed(&mut dl, opts, w, h)
            .map_err(|e| format!("{name} bench frame {i}: {e}"))?;
        times.push(submit_ms);
        rb_sum += readback_ms;
    }
    Ok((times, rb_sum / frames.max(1) as f64))
}

fn bench_cli() -> i32 {
    init_headless_env();
    gpu_ui::reset_telemetry();
    const FRAMES: usize = 120;
    let mut results = Vec::new();
    let mut failed = false;

    let mut push_bench = |name: &str, res: Result<(Vec<f64>, f64), String>| match res {
        Ok((times, rb_mean)) => {
            let snap = gpu_ui::snapshot_telemetry();
            results.push(summarize_bench(name, times, rb_mean, &snap));
        }
        Err(e) => {
            failed = true;
            eprintln!("bench error ({name}): {e}");
        }
    };

    push_bench("Dock", dock_gpu::bench_offscreen_frames(FRAMES));
    push_bench("Genie", genie_gpu::bench_offscreen_frames(FRAMES));

    push_bench(
        "MenuBar",
        bench_gpu_surface_frames(
            "MenuBar",
            1920,
            45,
            FRAMES,
            |gpu, _| {
                if let Some(pm) = gfx::panel_text("Finder  File  Edit  View  Go  Window  Help", gfx::Font { face: gfx::ui_face(), px: 28, weight: 600 }, (255, 255, 255)) {
                    gpu.ensure_texture(0xB401, &pm, false);
                }
            },
            |i, _gpu, dl| {
                dl.clear();
                let lx = 80.0 + (i as f32 / FRAMES as f32) * 1400.0;
                dl.push_plate(gpu_ui::PlateSpec {
                    rect: [0.0, 0.0, 1920.0, 45.0],
                    dpi: 1.5,
                    style: gpu_ui::PlateStyle::SolidBar,
                    tint_rgba: [0.10, 0.11, 0.13, 0.72],
                    solid_mix: 0.65,
                    lens_pos: [lx, 22.5],
                    lens_radius: 120.0,
                    lens_alpha: 0.22,
                    ..Default::default()
                });
                dl.push_glass_light([lx - 42.0, 4.0, 84.0, 36.0], 10.0, [lx, 22.5], 80.0, [1.0; 4], [1.0; 4], 1.2);
                dl.push_textured_quad(0xB401, 64.0, 10.0, 320.0, 24.0, [1.0; 4], 0.0);
                gpu_ui::FrameOpts::default()
            },
        ),
    );

    push_bench(
        "ControlCenter",
        bench_gpu_surface_frames(
            "ControlCenter",
            480,
            620,
            FRAMES,
            |gpu, _| {
                if let Some(mut bd) = tiny_skia::Pixmap::new(480, 620) {
                    bd.fill(tiny_skia::Color::from_rgba8(56, 70, 96, 255));
                    let _ = gpu.upload_backdrop(1, &bd);
                    let _ = gpu.blur_backdrop(14.0, true);
                }
                if let Some(pm) = gfx::panel_text("Wi-Fi · Connected", gfx::Font { face: gfx::ui_face(), px: 28, weight: 600 }, (255, 255, 255)) {
                    gpu.ensure_texture(0xCC01, &pm, false);
                }
            },
            |i, _gpu, dl| {
                let t = (i as f32 / FRAMES as f32).clamp(0.0, 1.0);
                dl.clear();
                dl.push_plate(gpu_ui::PlateSpec {
                    rect: [20.0, 20.0, 440.0, 580.0],
                    radius: 26.0,
                    dpi: 1.5,
                    style: gpu_ui::PlateStyle::ClearDark,
                    shadow_alpha: 0.45,
                    shadow_radius: 14.0,
                    shadow_drop: 6.0,
                    ..Default::default()
                });
                for row in 0..8 {
                    let y = 84.0 + row as f32 * 56.0;
                    dl.push_rrect_outlined(36.0, y, 408.0, 48.0, 14.0, [1.0, 1.0, 1.0, if row == 0 { 0.16 } else { 0.08 }], 1.0, [1.0, 1.0, 1.0, 0.15]);
                    dl.push_circle(60.0, y + 24.0, 14.0, if row == 0 { [0.04, 0.52, 1.0, 1.0] } else { [1.0, 1.0, 1.0, 0.18] });
                    dl.push_textured_quad(0xCC01, 86.0, y + 12.0, 160.0, 24.0, [1.0; 4], 0.0);
                }
                gpu_ui::FrameOpts {
                    anchor: [240.0, 20.0],
                    scale: 0.94 + 0.06 * crate::gfx::reveal(t),
                    opacity: crate::gfx::reveal(t),
                    ..Default::default()
                }
            },
        ),
    );

    push_bench(
        "Launchpad",
        bench_gpu_surface_frames(
            "Launchpad",
            1120,
            720,
            FRAMES,
            |gpu, _| {
                if let Some(mut bd) = tiny_skia::Pixmap::new(1120, 720) {
                    bd.fill(tiny_skia::Color::from_rgba8(42, 52, 74, 255));
                    let _ = gpu.upload_backdrop(1, &bd);
                    let _ = gpu.blur_backdrop(24.0, true);
                }
                for idx in 0..24u64 {
                    if let Some(mut ic) = tiny_skia::Pixmap::new(96, 96) {
                        ic.fill(tiny_skia::Color::from_rgba8(((idx * 37) % 200 + 40) as u8, ((idx * 71) % 200 + 40) as u8, 220, 255));
                        gpu.ensure_texture(0xAA00 + idx, &ic, true);
                    }
                }
            },
            |i, _gpu, dl| {
                let scroll = (i as f32) * 1.5;
                dl.clear();
                dl.push_plate(gpu_ui::PlateSpec {
                    rect: [20.0, 20.0, 1080.0, 680.0],
                    radius: 26.0,
                    dpi: 1.5,
                    style: gpu_ui::PlateStyle::FrostedPanel,
                    shadow_alpha: 0.45,
                    shadow_radius: 18.0,
                    shadow_drop: 8.0,
                    ..Default::default()
                });
                dl.push_rrect_outlined(360.0, 44.0, 400.0, 42.0, 21.0, [1.0, 1.0, 1.0, 0.12], 1.0, [1.0, 1.0, 1.0, 0.28]);
                dl.push_clip_fade([40.0, 110.0, 1040.0, 560.0], [16.0, 24.0, 0.0, 0.0]);
                for idx in 0..24u64 {
                    let col = (idx % 6) as f32;
                    let row = (idx / 6) as f32;
                    let x = 90.0 + col * 165.0;
                    let y = 130.0 + row * 145.0 - scroll;
                    dl.push_textured_quad(0xAA00 + idx, x, y, 88.0, 88.0, [1.0; 4], 0.0);
                }
                dl.pop_clip_fade();
                gpu_ui::FrameOpts::default()
            },
        ),
    );

    push_bench("Osd", osd::bench_offscreen_frames(FRAMES));
    push_bench("Alert", alert::bench_offscreen_frames(FRAMES));
    push_bench("Snip", snip::bench_offscreen_frames(FRAMES));

    println!("{}", serde_json::to_string_pretty(&results).unwrap_or_else(|_| "[]".into()));
    if failed { 1 } else { 0 }
}

fn main() {
    if let Some(pos) = std::env::args().position(|a| a == "--verify-surfaces") {
        let out_dir = std::env::args()
            .nth(pos + 1)
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::env::temp_dir().join("macdock_verify_surfaces"));
        std::process::exit(verify_surfaces_cli(&out_dir));
    }
    if std::env::args().any(|a| a == "--bench") {
        std::process::exit(bench_cli());
    }
    if std::env::args().any(|a| a == "--restore") {
        taskbar::restore(true);
        genie::restore_system_animation();
        win_takeover::restore_policies();
        return;
    }
    std::panic::set_hook(Box::new(|info| {
        let _ = std::fs::create_dir_all(config::dir());
        let bt = std::backtrace::Backtrace::force_capture();
        let _ = std::fs::write(format!("{}\\panic.log", config::dir()), format!("{info}\n{bt}"));
        tray::restore_on_panic();
        taskbar::restore(true);
        genie::restore_system_animation();
        win_takeover::restore_policies();
    }));

    let tries = if std::env::args().any(|a| a == "--restart") { 200 } else { 1 };
    let mut _single = None;
    for i in 0..tries {
        if let Ok(m) = unsafe { CreateMutexW(None, false, w!("MacDock.Singleton")) } {
            use windows::Win32::Foundation::{WAIT_ABANDONED, WAIT_OBJECT_0};
            let w = unsafe { windows::Win32::System::Threading::WaitForSingleObject(m, 0) };
            if w == WAIT_OBJECT_0 || w == WAIT_ABANDONED {
                _single = Some(Ok::<_, windows::core::Error>(m));
                break;
            }
            unsafe {
                let _ = windows::Win32::Foundation::CloseHandle(m);
            }
        }
        if i + 1 < tries {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }
    if _single.is_none() {
        return;
    }

    menubar::heal_login();
    alert::init_main_thread();
    let cfg = Config::load();
    i18n::set(&cfg.language);
    gfx::load_fonts();
    gfx::set_interface_font(&cfg.interface_font);
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let _ = windows::Win32::System::Ole::OleInitialize(None);
    }
    if cfg.hide_taskbar {
        taskbar::hide();
    }
    let hwnd = dock::create_window();
    alert::init_main_hwnd(hwnd);
    win_takeover::set_main_hwnd(hwnd);
    dropfiles::register(hwnd);
    let genie = cfg.genie.then(genie::Genie::new);
    let bar = cfg.menu_bar.then(|| {
        let mut b = menubar::MenuBar::new(menubar::create_window(), cfg.tray_icons, cfg.battery_percent);
        b.set_solid_option(cfg.menu_bar_solid);
        b.set_reduce_motion(cfg.reduce_motion);
        b.set_menu_visibility(cfg.menu_bar_hide_menus, cfg.hidden_menus.clone());
        b
    });
    let want_switcher = cfg.app_switcher;
    let started = [cfg.menu_bar, want_switcher];
    let mut app = App {
        dock: Dock::new(hwnd, cfg, display::Display::primary()),
        secondary: Vec::new(),
        genie,
        bar,
        fly: None,
        win: None,
        alert: None,
        snip: None,
        fullscreen: false,
        bar_away: false,
        explorer_pid: taskbar::explorer_pid(),
        started,
    };
    app.apply_genie_timing();
    if let Some(b) = app.bar.as_mut() {
        b.start();
    }
    app.dock.start();
    app.refresh_displays(false);
    if want_switcher {
        switcher::set_backtick(app.dock.config().alt_backtick);
        switcher::start();
    }
    {
        let c = app.dock.config();
        clipboard::start(c.rust_clipboard);
        win_takeover::start(win_takeover::TakeoverFlags {
            shell_hotkeys: c.win_shell_takeover,
            memory_guardian: c.win_memory_guardian,
            rust_clipboard: c.rust_clipboard,
            rust_osd: c.rust_osd,
        });
    }
    if std::env::args().any(|a| a == "--settings") {
        app.open_settings();
    }
    if let Some(g) = app.genie.as_mut() {
        g.start();
    }

    let hooks: Vec<HWINEVENTHOOK> = [EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_MOVESIZEEND, EVENT_SYSTEM_MINIMIZESTART]
        .iter()
        .map(|&e| unsafe { SetWinEventHook(e, e, None, Some(on_win_event), 0, 0, WINEVENT_SKIPOWNPROCESS) })
        .collect();

    unsafe {
        if app.dock.cfg.spotlight_hotkey && !set_spotlight_hotkey(hwnd, true) {
            app.dock.cfg.spotlight_hotkey = false;
        }
        use windows::Win32::UI::Input::KeyboardAndMouse::{RegisterHotKey, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT};
        let notices_key = RegisterHotKey(hwnd, 3, MOD_CONTROL | MOD_ALT | MOD_NOREPEAT, b'N' as u32).is_ok();
        NOTICES_HOTKEY_OK.store(notices_key, Ordering::Relaxed);
        let mut msg = MSG::default();

        'run: loop {
            if !app.awake() && EVENTS.with(|q| q.borrow().is_empty()) {
                if !GetMessageW(&mut msg, HWND::default(), 0, 0).as_bool() {
                    break;
                }
                handle_thread_msg(&msg);
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            while PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_REMOVE).as_bool() {
                if msg.message == WM_QUIT {
                    break 'run;
                }
                handle_thread_msg(&msg);
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            loop {
                let events: Vec<Ev> = EVENTS.with(|q| q.borrow_mut().drain(..).collect());
                if events.is_empty() {
                    break;
                }
                for e in events {
                    if !app.handle(e) {
                        break 'run;
                    }
                }
            }
            if app.awake() {
                if app.dock.awake {
                    app.dock.frame();
                }
                for d in &mut app.secondary {
                    if d.awake {
                        d.frame();
                    }
                }
                if let Some(b) = app.bar.as_mut() {
                    if b.animating() {
                        b.anim_tick();
                    }
                }
                for f in [app.fly.as_mut(), app.win.as_mut()].into_iter().flatten() {
                    if f.animating() {
                        f.anim_tick();
                    }
                }
                if let Some(a) = app.alert.as_mut() {
                    if a.animating() {
                        a.anim_tick();
                    }
                }
                if osd::animating() {
                    osd::anim_tick();
                }
                if let Some(g) = app.genie.as_mut() {
                    g.frame();
                }
                let _ = DwmFlush();
            }
        }

        for h in hooks {
            let _ = UnhookWinEvent(h);
        }
        win_takeover::shutdown();
        clipboard::shutdown();
        osd::shutdown();
        if let Some(s) = app.snip.take() {
            s.close(None);
        }
        if let Some(a) = app.alert.take() {
            a.close(false);
        }
        if let Some(g) = app.genie.as_mut() {
            g.stop();
        }
        if let Some(b) = app.bar.as_mut() {
            b.shutdown();
        }
        for d in &mut app.secondary {
            destroy_dock(d);
        }
        app.dock.shutdown();
        dropfiles::unregister(hwnd);
        taskbar::restore(false);
        let _ = DestroyWindow(hwnd);
    }
    if let Some(Ok(m)) = _single {
        unsafe {
            let _ = windows::Win32::System::Threading::ReleaseMutex(m);
            let _ = windows::Win32::Foundation::CloseHandle(m);
        }
    }
    // Cooperative graceful exit: arm a 600ms watchdog fallback so normal Rust/COM/CRT teardown
    // completes cleanly, while guaranteeing a wedged OS COM/WinRT background thread never hangs exit.
    let _ = std::thread::Builder::new().name("exit-watchdog".into()).spawn(|| {
        std::thread::sleep(std::time::Duration::from_millis(600));
        unsafe {
            use windows::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};
            let _ = TerminateProcess(GetCurrentProcess(), 0);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(l: i32, t: i32, r: i32, b: i32) -> RECT {
        RECT { left: l, top: t, right: r, bottom: b }
    }

    #[test]
    fn coalesce_after_modal_drops_redundant_ticks_but_preserves_actions() {
        EVENTS.with(|q| q.borrow_mut().clear());
        let h = HWND::default();
        push(Ev::Dock(h, DockEv::Wake));
        push(Ev::Dock(h, DockEv::Wake));
        push(Ev::Dock(h, DockEv::Refresh));
        push(Ev::Dock(h, DockEv::Refresh));
        push(Ev::Fly(1, flyout::FlyEv::Tick));
        push(Ev::Spotlight);
        push(Ev::Quit);
        coalesce_after_modal();
        let count = EVENTS.with(|q| q.borrow().len());
        // Keeps 1 Wake + 1 Refresh + Spotlight + Quit = 4 (drops duplicate Wake/Refresh + FlyEv::Tick)
        assert_eq!(count, 4);
        EVENTS.with(|q| q.borrow_mut().clear());
    }

    #[test]
    fn per_monitor_z_order_fullscreen_handles_independent_monitors_and_pip() {
        let m1 = rect(0, 0, 1920, 1080);
        let m2 = rect(1920, 0, 3840, 1080);
        // Active normal window on m1, tiny topmost PiP on m2, borderless fullscreen video on m2
        let wins = vec![
            ZWindow { rect: rect(100, 100, 1400, 900), borderless: false, topmost: false },
            ZWindow { rect: rect(3400, 760, 3800, 1040), borderless: false, topmost: true },
            ZWindow { rect: m2, borderless: true, topmost: false },
        ];
        assert_eq!(resolve_monitor_fullscreen(&[m1, m2], &wins), vec![false, true]);

        // Putting a normal app window above the fullscreen video on m2 un-hides m2's dock
        let occluded = vec![
            ZWindow { rect: rect(2000, 80, 3400, 960), borderless: false, topmost: false },
            ZWindow { rect: m2, borderless: true, topmost: false },
        ];
        assert_eq!(resolve_monitor_fullscreen(&[m1, m2], &occluded), vec![false, false]);
    }
}
