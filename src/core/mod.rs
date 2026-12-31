//! Core MacDock domain model, pure Variant-A layout geometry, and Win32 system bridge.

pub mod win_bridge;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use gpui::RenderImage;
use windows::Win32::Foundation::{HWND, POINT, RECT, SYSTEMTIME};
use windows::Win32::System::SystemInformation::GetLocalTime;

use crate::config::{Config, DockSettings};
use crate::display::Display;
use crate::glass_pass::BackdropImage;
use crate::{draw, ime, notify_cal, shell, sysctl};

// ============================================================================
// Variant A Geometry Constants (DIPs)
// ============================================================================
pub const BOTTOM_GAP_DIP: f32 = 10.0;
pub const RIGHT_GAP_DIP: f32 = 12.0;
#[cfg(test)]
pub const ICON_SIZE_DIP: f32 = 36.0;
pub const MIN_ICON_SIZE_DIP: f32 = 24.0;
pub const DOCK_PAD_X_DIP: f32 = 10.0;
pub const DOCK_GAP_DIP: f32 = 4.0;
pub const DOCK_TRAY_SAFE_GAP_DIP: f32 = 16.0;
pub const HOVER_MAX_LIFT_DIP: f32 = 3.0;
pub const FLYOUT_GAP_DIP: f32 = 8.0;
pub const TRAY_WIDTH_DIP: f32 = 204.0;

pub const SHADOW_PAD_DIP: f32 = 34.0;
pub const TOOLTIP_SHADOW_PAD_DIP: f32 = 18.0;
pub const TOOLTIP_SHADOW_SCALE: f32 = 0.42;
pub const TOOLTIP_SHADOW_ALPHA: f32 = 0.52;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum OpenFlyout {
    None,
    TrayOverflow,
    QuickControl,
    StartMenu,
    NotifyCalendar,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum QuickPage {
    Main,
    Wifi,
    Bluetooth,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PowerConfirm {
    None,
    Restart,
    Shutdown,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SettingsTab {
    Glass,
    Dock,
    System,
    Diagnostics,
}

#[derive(Clone, Debug)]
pub enum ContextMenuKind {
    DockItem {
        item_idx: Option<usize>,
    },
    Tray,
}

#[derive(Clone, Debug)]
pub struct WindowEntry {
    pub hwnd: HWND,
    pub title: String,
    pub active: bool,
}

#[derive(Clone)]
pub struct DockItem {
    pub key: String,
    pub target: String,
    pub name: String,
    pub pinned: bool,
    pub windows: Vec<WindowEntry>,
    pub icon_img: Option<Arc<RenderImage>>,
}

impl DockItem {
    pub fn is_running(&self) -> bool {
        !self.windows.is_empty()
    }

    pub fn is_active(&self) -> bool {
        self.windows.iter().any(|w| w.active)
    }

    pub fn primary_hwnd(&self) -> Option<HWND> {
        self.windows
            .iter()
            .find(|w| w.active)
            .or_else(|| self.windows.first())
            .map(|w| w.hwnd)
    }
}

/// Pure geometry result for Variant A's Dock (with automatic dynamic shrink) and Right-Corner Status Capsule.
#[derive(Clone, Copy, Debug)]
pub struct BarGeometry {
    pub dock_rect: RECT,
    pub tray_rect: RECT,
    pub plate_radius_px: f32,
    pub reserve_px: i32,
    pub icon_dip: f32,
    pub slot_dip: f32,
    pub gap_dip: f32,
    pub pad_x_dip: f32,
    pub plate_h_dip: f32,
}

/// Compute screen-space window geometry for the dedicated hover tooltip Glass window.
/// Clamps to monitor edges and reserves symmetric `TOOLTIP_SHADOW_PAD_DIP` padding on all 4 sides.
pub fn compute_tooltip_window_rect(
    mon: RECT,
    dock_top: i32,
    tip_cx_screen: f32,
    pill_w: f32,
    pill_h: f32,
    dpi: f32,
) -> (i32, i32, u32, u32, f32) {
    let tip_pad = (TOOLTIP_SHADOW_PAD_DIP * dpi).round();
    let edge = (8.0 * dpi).round();
    let min_x = mon.left as f32 + edge;
    let max_x = (mon.right as f32 - edge - pill_w).max(min_x);
    let pill_x = (tip_cx_screen - pill_w * 0.5).round().clamp(min_x, max_x);
    let pill_y = (dock_top as f32 - pill_h - 10.0 * dpi)
        .round()
        .max(mon.top as f32 + (4.0 * dpi).round());
    let win_x = (pill_x - tip_pad).round() as i32;
    let win_y = (pill_y - tip_pad).round() as i32;
    let win_w = (pill_w + tip_pad * 2.0).round().max(1.0) as u32;
    let win_h = (pill_h + tip_pad * 2.0).round().max(1.0) as u32;
    (win_x, win_y, win_w, win_h, tip_pad)
}

pub fn compute_bar_geometry_with_settings(
    mon: RECT,
    dpi: f32,
    dock_item_count: usize,
    tray_width_dip: f32,
    dock_cfg: DockSettings,
) -> BarGeometry {
    let plate_h_dip = dock_cfg.plate_height_dip;
    let plate_h = (plate_h_dip * dpi).round() as i32;
    let bottom_gap = (BOTTOM_GAP_DIP * dpi).round() as i32;
    let right_gap = (RIGHT_GAP_DIP * dpi).round() as i32;
    let reserve_px = (dock_cfg.reserve_dip() * dpi).round() as i32;
    let y = mon.bottom - bottom_gap - plate_h;

    let tray_w = (tray_width_dip * dpi).round() as i32;
    let tray_right = mon.right - right_gap;
    let tray_left = tray_right - tray_w;
    let tray_rect = RECT {
        left: tray_left,
        top: y,
        right: tray_right,
        bottom: y + plate_h,
    };

    let mon_w_dip = (mon.right - mon.left) as f32 / dpi;
    let total_slots = (1 + dock_item_count).max(1);
    let base_icon = dock_cfg.icon_size_dip;
    let base_slot = dock_cfg.slot_dip();
    let natural_slots_w =
        total_slots as f32 * base_slot + (total_slots.saturating_sub(1)) as f32 * DOCK_GAP_DIP;
    let natural_w_dip = DOCK_PAD_X_DIP * 2.0 + natural_slots_w;

    let right_occupied_dip = RIGHT_GAP_DIP + tray_width_dip + DOCK_TRAY_SAFE_GAP_DIP;
    let max_centered_w_dip = ((mon_w_dip * 0.5 - right_occupied_dip) * 2.0).max(180.0);
    let max_total_w_dip = (mon_w_dip - RIGHT_GAP_DIP - right_occupied_dip).max(180.0);

    let min_shrink = (MIN_ICON_SIZE_DIP / base_icon).min(1.0);
    let shrink = if natural_w_dip <= max_centered_w_dip {
        1.0
    } else if natural_w_dip * min_shrink <= max_centered_w_dip {
        (max_centered_w_dip / natural_w_dip).clamp(min_shrink, 1.0)
    } else if natural_w_dip * min_shrink <= max_total_w_dip {
        min_shrink
    } else {
        (max_total_w_dip / natural_w_dip).clamp(0.45, min_shrink)
    };

    let icon_dip = base_icon * shrink;
    let slot_dip = base_slot * shrink;
    let gap_dip = DOCK_GAP_DIP * shrink;
    let pad_x_dip = DOCK_PAD_X_DIP * shrink.max(0.75);
    let dock_w_dip =
        pad_x_dip * 2.0 + total_slots as f32 * slot_dip + (total_slots.saturating_sub(1)) as f32 * gap_dip;
    let dock_w = (dock_w_dip * dpi).round() as i32;

    let mon_w = mon.right - mon.left;
    let safe_gap_px = (DOCK_TRAY_SAFE_GAP_DIP * dpi).round() as i32;
    let mut dock_left = mon.left + (mon_w - dock_w) / 2;
    let max_dock_right = tray_left - safe_gap_px;
    if dock_left + dock_w > max_dock_right {
        dock_left = (max_dock_right - dock_w).max(mon.left + right_gap);
    }
    let dock_rect = RECT {
        left: dock_left,
        top: y,
        right: dock_left + dock_w,
        bottom: y + plate_h,
    };

    BarGeometry {
        dock_rect,
        tray_rect,
        plate_radius_px: dock_cfg.plate_radius_dip * dpi,
        reserve_px,
        icon_dip,
        slot_dip,
        gap_dip,
        pad_x_dip,
        plate_h_dip,
    }
}

#[cfg(test)]
pub fn compute_bar_geometry(mon: RECT, dpi: f32, dock_item_count: usize, tray_width_dip: f32) -> BarGeometry {
    compute_bar_geometry_with_settings(mon, dpi, dock_item_count, tray_width_dip, DockSettings::default())
}

pub fn overflow_grid_metrics(count: usize) -> (f32, f32, usize, usize) {
    if count == 0 {
        return (104.0, 44.0, 1, 1);
    }
    let cols = count.min(4);
    let rows = count.div_ceil(cols).clamp(1, 5);
    let cell = 34.0;
    let gap = 4.0;
    let pad = 8.0;
    let w = pad * 2.0 + cols as f32 * cell + (cols.saturating_sub(1)) as f32 * gap;
    let h = pad * 2.0 + rows as f32 * cell + (rows.saturating_sub(1)) as f32 * gap;
    (w, h, cols, rows)
}

pub fn reorder_vec<T>(v: &mut Vec<T>, from: usize, to: usize) {
    if from < v.len() && to < v.len() && from != to {
        let item = v.remove(from);
        v.insert(to, item);
    }
}

pub fn pick_cycle_window(windows: &[WindowEntry]) -> Option<HWND> {
    if windows.is_empty() {
        return None;
    }
    if let Some(active_idx) = windows.iter().position(|w| w.active) {
        let next = (active_idx + 1) % windows.len();
        Some(windows[next].hwnd)
    } else {
        Some(windows[0].hwnd)
    }
}

pub fn slider_frac_from_x(local_x: f32, track_w: f32, thumb_r: f32) -> f32 {
    let usable = (track_w - thumb_r * 2.0).max(1.0);
    ((local_x - thumb_r) / usable).clamp(0.0, 1.0)
}

pub fn notice_launch_target(aumid: &str) -> String {
    if std::path::Path::new(aumid).exists() {
        aumid.to_string()
    } else {
        format!(r"shell:AppsFolder\{aumid}")
    }
}

pub fn format_local_clock() -> (String, String) {
    let st: SYSTEMTIME = unsafe { GetLocalTime() };
    (
        format!("{:02}:{:02}", st.wHour, st.wMinute),
        format!("{}/{}/{}", st.wYear, st.wMonth, st.wDay),
    )
}

pub fn pt_in_rect(pt: POINT, r: RECT) -> bool {
    pt.x >= r.left && pt.x <= r.right && pt.y >= r.top && pt.y <= r.bottom
}

pub const START_MENU_ROWS: &[(&str, &str, u8)] = &[
    ("\u{E756}", "终端", 0),
    ("\u{EA18}", "终端 (管理员)", 1),
    ("\u{E9D9}", "任务管理器", 2),
    ("\u{E713}", "系统设置", 3),
    ("\u{E8B7}", "资源管理器", 4),
    ("\u{E7F4}", "设备管理器", 5),
    ("\u{EDA2}", "磁盘管理", 6),
    ("\u{E768}", "运行 (Win+R)", 7),
];

/// Snapshot of live process diagnostics displayed in the Settings Studio Diagnostics tab.
#[derive(Clone, Debug, Default)]
pub struct ProcessDiagnostics {
    pub private_ws_mb: f32,
    pub working_set_mb: f32,
    pub handles: u32,
    pub portable_mode: bool,
    pub config_path: String,
    pub display_desc: String,
}

pub fn sample_process_diagnostics(disp: Display) -> ProcessDiagnostics {
    use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX};
    use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};

    let (mut priv_mb, mut ws_mb, mut handles) = (0.0, 0.0, 0u32);
    unsafe {
        let proc = GetCurrentProcess();
        let mut pmc = PROCESS_MEMORY_COUNTERS_EX::default();
        let sz = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
        if GetProcessMemoryInfo(proc, (&mut pmc as *mut PROCESS_MEMORY_COUNTERS_EX).cast(), sz).is_ok() {
            priv_mb = pmc.PrivateUsage as f32 / (1024.0 * 1024.0);
            ws_mb = pmc.WorkingSetSize as f32 / (1024.0 * 1024.0);
        }
        let _ = GetProcessHandleCount(proc, &mut handles);
    }

    ProcessDiagnostics {
        private_ws_mb: priv_mb,
        working_set_mb: ws_mb,
        handles,
        portable_mode: crate::config::is_portable_mode(),
        config_path: crate::config::Config::path()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "(未定位)".to_string()),
        display_desc: format!(
            "{}×{} @ {:.0}% DPI",
            disp.width_px(),
            disp.height_px(),
            disp.scale * 100.0
        ),
    }
}

/// Central mutable domain state owned by the GPUI workspace coordinator.
pub struct CoreState {
    pub own_pid: u32,
    pub display: Display,
    pub cfg: Config,
    pub tracker: shell::ShellTracker,
    pub icon_cache: HashMap<(String, u32), Option<Arc<RenderImage>>>,
    pub start_logo_img: Arc<RenderImage>,
    pub start_logo_px: u32,
    pub items: Vec<DockItem>,
    pub geom: BarGeometry,

    pub backdrop: Option<BackdropImage>,
    pub flyout_backdrop: Option<BackdropImage>,
    pub settings_backdrop: Option<BackdropImage>,
    pub wallpaper_sig: u64,

    pub open_flyout: OpenFlyout,
    pub quick_page: QuickPage,
    pub quick_wifi_slot: Arc<Mutex<(bool, Vec<sysctl::WifiNetwork>)>>,
    pub quick_bt_slot: Arc<Mutex<(bool, Vec<sysctl::BtDevice>)>>,
    pub last_wifi_scan_at: Option<Instant>,
    pub last_bt_scan_at: Option<Instant>,
    pub quick_status_msg: Option<(String, Instant)>,
    pub bright_user_until: Instant,
    pub vol_user_until: Instant,

    pub power_confirm: PowerConfirm,
    pub power_confirm_at: Instant,

    pub notices: Vec<notify_cal::NoticeItem>,
    pub dnd_enabled: bool,
    pub cal_expanded: bool,
    pub cal_view_year: i32,
    pub cal_view_month: u32,
    pub focus_timer: notify_cal::FocusTimer,

    pub ime_state: ime::ImeState,
    pub last_ext_fg: isize,
    pub sys_slot: Arc<Mutex<sysctl::SysState>>,
    pub sys_state: sysctl::SysState,
    pub clock_time: String,
    pub clock_date: String,

    pub fullscreen_hidden: bool,
    pub last_sys_refresh: Instant,
    pub settings_tab: SettingsTab,
}

impl CoreState {
    pub fn new(smoke_only: bool) -> Self {
        let own_pid = unsafe { windows::Win32::System::Threading::GetCurrentProcessId() };
        let display = Display::primary();
        let dpi = display.scale;
        let mut cfg = Config::load(shell::discover_pinned_apps);
        if shell::heal_broken_pinned_targets(&mut cfg.pinned) {
            cfg.save();
        }

        let band_h = ((760.0 * dpi).round() as u32).min(display.height_px() as u32);
        let strip = crate::wallpaper::capture_bottom_band(display.rect, band_h);
        let backdrop = Some(BackdropImage::from_strip(&strip));
        let wallpaper_sig = crate::wallpaper::wallpaper_fingerprint();

        let sys_init = sysctl::read_fast_snapshot(&sysctl::SysState::default());
        let sys_slot = Arc::new(Mutex::new(sys_init.clone()));
        if !smoke_only {
            sysctl::spawn_full_refresh(sys_slot.clone());
        }

        let (clock_time, clock_date) = format_local_clock();
        let ime_state = ime::read_state(own_pid, 0);
        let start_logo_px = ((cfg.dock.icon_size_dip * dpi * 1.14).round() as u32).clamp(32, 96);
        let start_logo_pm = draw::start_logo(start_logo_px);
        let start_logo_img = crate::ui::theme::pixmap_to_render_image(&start_logo_pm);
        let local_st: SYSTEMTIME = unsafe { GetLocalTime() };
        let geom = compute_bar_geometry_with_settings(display.rect, dpi, 1, TRAY_WIDTH_DIP, cfg.dock);
        let now = Instant::now();

        let mut st = Self {
            own_pid,
            display,
            cfg,
            tracker: shell::ShellTracker::default(),
            icon_cache: HashMap::new(),
            start_logo_img,
            start_logo_px,
            items: Vec::new(),
            geom,
            backdrop,
            flyout_backdrop: None,
            settings_backdrop: None,
            wallpaper_sig,
            open_flyout: OpenFlyout::None,
            quick_page: QuickPage::Main,
            quick_wifi_slot: Arc::new(Mutex::new((false, Vec::new()))),
            quick_bt_slot: Arc::new(Mutex::new((false, Vec::new()))),
            last_wifi_scan_at: None,
            last_bt_scan_at: None,
            quick_status_msg: None,
            bright_user_until: now,
            vol_user_until: now,
            power_confirm: PowerConfirm::None,
            power_confirm_at: now,
            notices: Vec::new(),
            dnd_enabled: notify_cal::read_dnd(),
            cal_expanded: true,
            cal_view_year: local_st.wYear as i32,
            cal_view_month: local_st.wMonth as u32,
            focus_timer: notify_cal::FocusTimer::default(),
            ime_state,
            last_ext_fg: ime_state.target_hwnd,
            sys_slot,
            sys_state: sys_init,
            clock_time,
            clock_date,
            fullscreen_hidden: false,
            last_sys_refresh: now,
            settings_tab: SettingsTab::Glass,
        };
        st.refresh_dock_items();
        st
    }

    pub fn is_dark_glass(&self) -> bool {
        let auto_dark = self.backdrop.as_ref().is_some_and(|b| b.is_dark);
        self.cfg.glass.resolve_dark(auto_dark)
    }

    pub fn flyout_is_dark(&self) -> bool {
        let auto_dark = self
            .flyout_backdrop
            .as_ref()
            .or(self.backdrop.as_ref())
            .is_some_and(|b| b.is_dark);
        self.cfg.glass.resolve_dark(auto_dark)
    }

    pub fn active_flyout_backdrop(&self) -> Option<BackdropImage> {
        self.flyout_backdrop.clone().or_else(|| self.backdrop.clone())
    }

    pub fn capture_flyout_live_backdrop(&mut self, rect: RECT) {
        let blur_r = (14.0 * self.display.scale).round() as usize;
        if let Some(strip) = crate::wallpaper::capture_live_rect(rect, blur_r) {
            self.flyout_backdrop = Some(BackdropImage::from_strip(&strip));
        } else {
            self.flyout_backdrop = None;
        }
    }

    pub fn settings_is_dark(&self) -> bool {
        let auto_dark = self
            .settings_backdrop
            .as_ref()
            .or(self.backdrop.as_ref())
            .is_some_and(|b| b.is_dark);
        self.cfg.glass.resolve_dark(auto_dark)
    }

    pub fn active_settings_backdrop(&self) -> Option<BackdropImage> {
        self.settings_backdrop.clone().or_else(|| self.backdrop.clone())
    }

    pub fn capture_settings_live_backdrop(&mut self, rect: RECT) {
        let blur_r = (14.0 * self.display.scale).round() as usize;
        if let Some(strip) = crate::wallpaper::capture_live_rect(rect, blur_r) {
            self.settings_backdrop = Some(BackdropImage::from_strip(&strip));
        } else {
            self.settings_backdrop = None;
        }
    }

    pub fn recompute_geometry(&mut self) {
        self.geom = compute_bar_geometry_with_settings(
            self.display.rect,
            self.display.scale,
            self.items.len(),
            TRAY_WIDTH_DIP,
            self.cfg.dock,
        );
        let target_start_px = ((self.geom.icon_dip * self.display.scale * self.cfg.dock.hover_scale).round() as u32)
            .clamp(32, 128);
        if target_start_px != self.start_logo_px {
            let pm = draw::start_logo(target_start_px);
            self.start_logo_img = crate::ui::theme::pixmap_to_render_image(&pm);
            self.start_logo_px = target_start_px;
        }
    }

    pub fn cached_icon(&mut self, target: &str, px: u32) -> Option<Arc<RenderImage>> {
        let key = (target.to_string(), px);
        if let Some(img) = self.icon_cache.get(&key) {
            return img.clone();
        }
        if self.icon_cache.len() > 256 {
            self.icon_cache.clear();
        }
        let pm = shell::extract_icon(target, px).unwrap_or_else(|| draw::fallback_app_icon(px));
        let img = Some(crate::ui::theme::pixmap_to_render_image(&pm));
        self.icon_cache.insert(key, img.clone());
        img
    }

    pub fn cached_real_icon(&mut self, target: &str, px: u32) -> Option<Arc<RenderImage>> {
        let key = (format!("real:{target}"), px);
        if let Some(img) = self.icon_cache.get(&key) {
            return img.clone();
        }
        let img = shell::extract_icon(target, px).map(|pm| crate::ui::theme::pixmap_to_render_image(&pm));
        self.icon_cache.insert(key, img.clone());
        img
    }

    pub fn resync_pinned_from_windows(&mut self) {
        self.cfg.pinned = shell::discover_pinned_apps();
        self.cfg.save();
        self.icon_cache.clear();
        self.refresh_dock_items();
    }

    pub fn persist_pinned_order(&mut self) {
        self.cfg.pinned = self
            .items
            .iter()
            .filter(|i| i.pinned)
            .map(|i| i.target.clone())
            .collect();
        self.cfg.save();
    }

    pub fn refresh_dock_items(&mut self) -> bool {
        let windows = self.tracker.app_windows(self.own_pid);
        let icon_px = ((self.geom.icon_dip * self.display.scale * self.cfg.dock.hover_scale).round() as u32)
            .clamp(32, 128);

        let mut next = Vec::<DockItem>::new();
        let mut seen_keys = std::collections::HashSet::<String>::new();
        let mut matched_win = vec![false; windows.len()];

        for target in self.cfg.pinned.clone() {
            let ident = shell::resolve_target_identity(&target);
            if !seen_keys.insert(ident.key.clone()) {
                continue;
            }
            let mut app_wins = Vec::new();
            for (i, w) in windows.iter().enumerate() {
                if matched_win[i] {
                    continue;
                }
                if ident.matches_window(w) {
                    matched_win[i] = true;
                    app_wins.push(WindowEntry {
                        hwnd: w.hwnd,
                        title: w.title.clone(),
                        active: w.active,
                    });
                }
            }
            let name = shell::display_name(&target)
                .map(|s| s.trim_end_matches(".exe").trim_end_matches(".lnk").to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| {
                    std::path::Path::new(&target)
                        .file_stem()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "应用".to_string())
                });
            let icon_img = self.cached_icon(&target, icon_px);
            next.push(DockItem {
                key: ident.key,
                target,
                name,
                pinned: true,
                windows: app_wins,
                icon_img,
            });
        }

        let mut running_map: HashMap<String, usize> = HashMap::new();
        for (i, w) in windows.iter().enumerate() {
            if matched_win[i] {
                continue;
            }
            let (key, target) = if let Some(ref e) = w.exe {
                let fname = e.rsplit(['\\', '/']).next().unwrap_or(e).to_ascii_lowercase();
                (format!("exe_name:{fname}"), e.clone())
            } else if let Some(ref a) = w.aumid {
                (format!("aumid:{}", a.to_ascii_lowercase()), format!(r"shell:AppsFolder\{a}"))
            } else {
                continue;
            };
            let entry = WindowEntry {
                hwnd: w.hwnd,
                title: w.title.clone(),
                active: w.active,
            };
            if let Some(&idx) = running_map.get(&key) {
                next[idx].windows.push(entry);
                continue;
            }
            let name = shell::friendly_name(w.exe.as_deref(), w.aumid.as_deref(), &w.title);
            let icon_img = self.cached_icon(&target, icon_px);
            running_map.insert(key.clone(), next.len());
            next.push(DockItem {
                key,
                target,
                name,
                pinned: false,
                windows: vec![entry],
                icon_img,
            });
            if next.len() >= 36 {
                break;
            }
        }

        let changed = next.len() != self.items.len()
            || next.iter().zip(self.items.iter()).any(|(a, b)| {
                a.key != b.key
                    || a.pinned != b.pinned
                    || a.windows.len() != b.windows.len()
                    || a.is_active() != b.is_active()
            });
        self.items = next;
        self.recompute_geometry();
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_overflow_flyout_dimensions_stay_trim() {
        let (w0, h0, c0, r0) = overflow_grid_metrics(0);
        assert!(w0 <= 112.0 && h0 <= 48.0 && c0 == 1 && r0 == 1);

        let (w6, h6, c6, r6) = overflow_grid_metrics(6);
        assert_eq!((c6, r6), (4, 2));
        assert!((w6 - 164.0).abs() < 0.5);
        assert!((h6 - 88.0).abs() < 0.5);
    }

    #[test]
    fn variant_a_geometry_keeps_clock_capsule_anchored_bottom_right() {
        let mon = RECT {
            left: 0,
            top: 0,
            right: 2560,
            bottom: 1600,
        };
        let g = compute_bar_geometry(mon, 1.5, 9, TRAY_WIDTH_DIP);
        assert_eq!(g.tray_rect.right, 2560 - (RIGHT_GAP_DIP * 1.5).round() as i32);
        assert_eq!(g.tray_rect.bottom, 1600 - (BOTTOM_GAP_DIP * 1.5).round() as i32);
        assert!(g.dock_rect.right + (DOCK_TRAY_SAFE_GAP_DIP * 1.5).round() as i32 <= g.tray_rect.left);
    }

    #[test]
    fn many_apps_trigger_smooth_shrink_without_colliding_with_right_capsule() {
        let mon = RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let g = compute_bar_geometry(mon, 1.25, 24, TRAY_WIDTH_DIP);
        assert!(g.icon_dip < ICON_SIZE_DIP);
        assert!(g.dock_rect.right + (DOCK_TRAY_SAFE_GAP_DIP * 1.25).round() as i32 <= g.tray_rect.left);
    }

    #[test]
    fn drag_reorder_moves_items_cleanly() {
        let mut v = vec!["a", "b", "c", "d"];
        reorder_vec(&mut v, 0, 2);
        assert_eq!(v, vec!["b", "c", "a", "d"]);
        reorder_vec(&mut v, 3, 1);
        assert_eq!(v, vec!["b", "d", "c", "a"]);
    }

    #[test]
    fn tooltip_surface_reserves_full_shadow_padding_on_all_four_edges() {
        let mon = RECT {
            left: 0,
            top: 0,
            right: 2560,
            bottom: 1600,
        };
        let dpi = 1.5;
        let dock_top = 1500;
        let pill_w = 180.0;
        let pill_h = 40.0;
        let (wx, wy, ww, wh, pad) = compute_tooltip_window_rect(mon, dock_top, 1280.0, pill_w, pill_h, dpi);
        assert!((pad - (TOOLTIP_SHADOW_PAD_DIP * dpi).round()).abs() < 0.5);
        assert_eq!(ww, (pill_w + pad * 2.0).round() as u32);
        assert_eq!(wh, (pill_h + pad * 2.0).round() as u32);
        assert!(wy + (pad as i32) + (pill_h as i32) < dock_top);
        assert!(wx < 1280);
    }

    #[test]
    fn slider_frac_aligns_thumb_travel_edges() {
        assert_eq!(slider_frac_from_x(9.0, 200.0, 9.0), 0.0);
        assert_eq!(slider_frac_from_x(191.0, 200.0, 9.0), 1.0);
        assert!((slider_frac_from_x(100.0, 200.0, 9.0) - 0.5).abs() < 0.01);
    }

    #[test]
    fn multi_window_cycle_advances_round_robin() {
        let wins = vec![
            WindowEntry { hwnd: HWND(1 as *mut _), title: "A".into(), active: false },
            WindowEntry { hwnd: HWND(2 as *mut _), title: "B".into(), active: true },
            WindowEntry { hwnd: HWND(3 as *mut _), title: "C".into(), active: false },
        ];
        assert_eq!(pick_cycle_window(&wins), Some(HWND(3 as *mut _)));
    }
}
