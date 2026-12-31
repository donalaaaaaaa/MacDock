//! GPUI multi-window workspace coordinator for MacDock.
//!
//! Architecture:
//! - 2 persistent transparent GPUI windows: Dock (`dock_view`) + Right-Corner Status Capsule (`tray_view`).
//! - On-demand destroy-on-close GPUI windows (SwapChain & GPU memory released immediately on close):
//!   Tooltip, WinList, TrayOverflow, QuickControl, StartMenu, NotifyCalendar, ContextMenu, SettingsStudio.
//! - Every window binds a `GlassPassHandle` Pass-0 hook into GPUI's `D3D11Renderer` so `glass.hlsl`
//!   renders frame-atomically onto the exact same HWND & DirectComposition SwapChain before GPUI draws UI.

pub mod context_menu_view;
pub mod dock_view;
pub mod notify_cal_view;
pub mod overflow_view;
pub mod primitives;
pub mod quick_view;
pub mod settings_view;
pub mod start_menu_view;
pub mod theme;
pub mod tooltip_view;
pub mod tray_view;
pub mod winlist_view;

use std::time::{Duration, Instant};

use gpui::{
    point, px, size, AnyWindowHandle, App, AppContext, Bounds, Context, Window, WindowBackgroundAppearance,
    WindowBounds, WindowKind, WindowOptions,
};
use gpui_platform_windows::{
    set_next_popup_overlay, set_pre_scene_hook, set_window_overlay_behavior, OverlayBehavior,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use windows::Devices::Radios::RadioKind;
use windows::Win32::Foundation::{HWND, POINT, RECT, SYSTEMTIME};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON, VK_RBUTTON};
use windows::Win32::UI::WindowsAndMessaging::{
    DestroyWindow, GetCursorPos, PostQuitMessage, SetForegroundWindow, SetWindowPos, ShowWindowAsync, HWND_TOPMOST,
    SWP_NOACTIVATE, SWP_SHOWWINDOW, SW_HIDE, SW_SHOWNOACTIVATE,
};

use crate::core::win_bridge::{BridgeEvent, WinBridge, CB_APPBAR};
use crate::core::{
    compute_tooltip_window_rect, format_local_clock, overflow_grid_metrics, pt_in_rect, ContextMenuKind, CoreState,
    OpenFlyout, PowerConfirm, QuickPage, FLYOUT_GAP_DIP, SHADOW_PAD_DIP, TOOLTIP_SHADOW_ALPHA, TOOLTIP_SHADOW_SCALE,
};
use crate::glass_pass::{BackdropImage, GlassFrameSpec, GlassPassHandle, PlateParams};
use crate::{display, hotkeys, ime, notify_cal, shell, sysctl, taskbar, tray, wallpaper};
use context_menu_view::{build_context_actions, context_menu_size_dip, ContextMenuView};
use dock_view::DockView;
use notify_cal_view::{notify_card_heights_dip, NotifyCalView, NOTIFY_CARD_GAP_DIP, NOTIFY_W_DIP};
use overflow_view::OverflowView;
use quick_view::{QuickView, QUICK_MAIN_H_DIP, QUICK_SUB_H_DIP, QUICK_W_DIP};
use settings_view::{SettingsView, SETTINGS_H_DIP, SETTINGS_W_DIP};
use start_menu_view::{StartMenuView, START_MENU_H_DIP, START_MENU_W_DIP};
use tooltip_view::TooltipView;
use tray_view::TrayView;
use winlist_view::WinListView;

struct ManagedWin {
    handle: AnyWindowHandle,
    hwnd: HWND,
    glass: GlassPassHandle,
    rect_px: RECT,
    plate_rect_px: RECT,
    visible: bool,
}

impl ManagedWin {
    /// Safely hide and destroy a GPUI window even when invoked re-entrantly from inside
    /// that same window's own `on_mouse_down` handler (where GPUI holds an active window lease).
    /// Hook and overlay registry cleanup is handled automatically on `WM_DESTROY`.
    fn destroy(self, cx: &mut App) {
        let hwnd = self.hwnd;
        let handle = self.handle;
        if !hwnd.0.is_null() {
            unsafe {
                let _ = ShowWindowAsync(hwnd, SW_HIDE);
            }
        }
        if handle
            .update(cx, |_, window, _| {
                window.remove_window();
            })
            .is_err()
        {
            cx.spawn(async move |cx| {
                cx.update(|cx| {
                    if handle
                        .update(cx, |_, window, _| {
                            window.remove_window();
                        })
                        .is_err()
                        && !hwnd.0.is_null()
                    {
                        set_pre_scene_hook(hwnd, None);
                        set_window_overlay_behavior(hwnd, None);
                        unsafe {
                            let _ = DestroyWindow(hwnd);
                        }
                    }
                });
            })
            .detach();
        }
    }

    fn set_visible(&mut self, show: bool) {
        if self.visible != show {
            if !self.hwnd.0.is_null() {
                unsafe {
                    let _ = ShowWindowAsync(self.hwnd, if show { SW_SHOWNOACTIVATE } else { SW_HIDE });
                }
            }
            self.visible = show;
        }
    }

    fn refresh(&self, cx: &mut App) {
        let handle = self.handle;
        if handle
            .update(cx, |_, window, _| {
                window.refresh();
            })
            .is_err()
        {
            cx.spawn(async move |cx| {
                cx.update(|cx| {
                    let _ = handle.update(cx, |_, window, _| {
                        window.refresh();
                    });
                });
            })
            .detach();
        }
    }
}

pub struct WorkspaceState {
    pub core: CoreState,
    bridge: Option<WinBridge>,

    dock_win: Option<ManagedWin>,
    tray_win: Option<ManagedWin>,
    flyout_win: Option<ManagedWin>,
    tooltip_win: Option<ManagedWin>,
    winlist_win: Option<ManagedWin>,
    context_win: Option<ManagedWin>,
    settings_win: Option<ManagedWin>,

    pub tooltip_text: Option<String>,
    pub winlist_item_idx: Option<usize>,
    pub context_menu_kind: Option<ContextMenuKind>,

    dock_lens_dip: Option<(f32, f32)>,
    tray_lens_dip: Option<(f32, f32)>,
    flyout_open_gen: u64,
    tooltip_open_gen: u64,
    winlist_open_gen: u64,
    context_open_gen: u64,
    settings_open_gen: u64,
    prev_global_mouse_down: bool,
    watcher_running: bool,
    shutting_down: bool,
}

pub fn window_hwnd(window: &Window) -> Option<HWND> {
    let raw = HasWindowHandle::window_handle(window).ok()?.as_raw();
    match raw {
        RawWindowHandle::Win32(h) => Some(HWND(h.hwnd.get() as *mut _)),
        _ => None,
    }
}

fn place_window_px(hwnd: HWND, r: RECT, show: bool, activate: bool) {
    if hwnd.0.is_null() {
        return;
    }
    let w = (r.right - r.left).max(1);
    let h = (r.bottom - r.top).max(1);
    let mut flags = SWP_NOACTIVATE;
    if activate {
        flags = Default::default();
    }
    if show {
        flags |= SWP_SHOWWINDOW;
    }
    unsafe {
        let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), r.left, r.top, w, h, flags);
        if activate {
            let _ = SetForegroundWindow(hwnd);
        }
    }
}

/// Dispatch `SetWindowPos` on the next UI-loop turn OUTSIDE any GPUI `AppCell` borrow so
/// synchronous `WM_SIZE` / `WM_MOVE` callbacks always succeed in `window.bounds_changed(cx)`,
/// then force a fresh paint at the new dimensions.
fn place_window_px_deferred(
    handle: AnyWindowHandle,
    hwnd: HWND,
    r: RECT,
    show: bool,
    activate: bool,
    cx: &mut App,
) {
    if hwnd.0.is_null() {
        return;
    }
    cx.spawn(async move |cx| {
        place_window_px(hwnd, r, show, activate);
        cx.update(|cx| {
            let _ = handle.update(cx, |_, window, _| {
                window.refresh();
            });
        });
    })
    .detach();
}

fn bounds_from_px(r: RECT, dpi: f32) -> Bounds<gpui::Pixels> {
    let s = dpi.max(1.0);
    Bounds::new(
        point(px(r.left as f32 / s), px(r.top as f32 / s)),
        size(
            px((r.right - r.left).max(1) as f32 / s),
            px((r.bottom - r.top).max(1) as f32 / s),
        ),
    )
}

fn padded_rect(plate: RECT, pad_px: i32) -> RECT {
    RECT {
        left: plate.left - pad_px,
        top: plate.top - pad_px,
        right: plate.right + pad_px,
        bottom: plate.bottom + pad_px,
    }
}

fn hit_rect_for_plate(win_rect: RECT, plate: RECT) -> [i32; 4] {
    [
        plate.left - win_rect.left,
        plate.top - win_rect.top,
        plate.right - win_rect.left,
        plate.bottom - win_rect.top,
    ]
}

impl WorkspaceState {
    pub fn bootstrap(cx: &mut App) {
        let core = CoreState::new(false);
        let (bridge, bridge_rx) = match WinBridge::create(true) {
            Ok((b, rx)) => (Some(b), Some(rx)),
            Err(e) => {
                eprintln!("WinBridge init error: {e}");
                (None, None)
            }
        };

        let ctrl_hwnd = bridge.as_ref().map(|b| b.hwnd).unwrap_or_default();
        if !ctrl_hwnd.0.is_null() {
            taskbar::hide();
            let _ = taskbar::reserve_bottom(ctrl_hwnd, core.display.rect, core.geom.reserve_px, CB_APPBAR);
            hotkeys::start(ctrl_hwnd);
        }

        let ws_entity = cx.new(|_| Self {
            core,
            bridge,
            dock_win: None,
            tray_win: None,
            flyout_win: None,
            tooltip_win: None,
            winlist_win: None,
            context_win: None,
            settings_win: None,
            tooltip_text: None,
            winlist_item_idx: None,
            context_menu_kind: None,
            dock_lens_dip: None,
            tray_lens_dip: None,
            flyout_open_gen: 0,
            tooltip_open_gen: 0,
            winlist_open_gen: 0,
            context_open_gen: 0,
            settings_open_gen: 0,
            prev_global_mouse_down: false,
            watcher_running: false,
            shutting_down: false,
        });

        // Sequentially open the two persistent windows (Dock -> Right Status Capsule)
        let ws_boot = ws_entity.clone();
        cx.spawn(async move |cx| {
            let (dock_spec, dock_win_r, dock_plate_r, dock_ov, dpi) = cx.update(|cx| {
                let ws = ws_boot.read(cx);
                ws.compute_dock_window_spec()
            });

            let dock_glass = GlassPassHandle::new(dock_spec);
            let dock_glass_hook = dock_glass.clone();
            let dock_ov_inner = dock_ov.clone();
            let ws_for_dock = ws_boot.clone();
            let dock_hwnd_slot = std::rc::Rc::new(std::cell::Cell::new(HWND::default()));
            let dock_hwnd_cap = dock_hwnd_slot.clone();

            let dock_task = cx.update(|cx| {
                set_next_popup_overlay(Some(dock_ov));
                cx.open_window(
                    WindowOptions {
                        window_bounds: Some(WindowBounds::Windowed(bounds_from_px(dock_win_r, dpi))),
                        titlebar: None,
                        focus: false,
                        show: true,
                        kind: WindowKind::PopUp,
                        is_movable: false,
                        is_resizable: false,
                        is_minimizable: false,
                        window_background: WindowBackgroundAppearance::Transparent,
                        ..Default::default()
                    },
                    move |window, cx| {
                        if let Some(hwnd) = window_hwnd(window) {
                            dock_hwnd_cap.set(hwnd);
                            set_pre_scene_hook(hwnd, Some(dock_glass_hook.make_hook()));
                            set_window_overlay_behavior(hwnd, Some(dock_ov_inner));
                        }
                        cx.new(|cx| DockView::new(ws_for_dock, cx))
                    },
                )
            });

            if let Ok(handle) = dock_task.await {
                let hwnd = dock_hwnd_slot.get();
                ws_boot.update(cx, |ws, _| {
                    ws.dock_win = Some(ManagedWin {
                        handle: handle.into(),
                        hwnd,
                        glass: dock_glass,
                        rect_px: dock_win_r,
                        plate_rect_px: dock_plate_r,
                        visible: true,
                    });
                });
            }

            // Now open the Right-Corner Status Capsule cleanly after Dock finishes
            let (tray_spec, tray_win_r, tray_plate_r, tray_ov, dpi) = cx.update(|cx| {
                let ws = ws_boot.read(cx);
                ws.compute_tray_window_spec()
            });

            let tray_glass = GlassPassHandle::new(tray_spec);
            let tray_glass_hook = tray_glass.clone();
            let tray_ov_inner = tray_ov.clone();
            let ws_for_tray = ws_boot.clone();
            let tray_hwnd_slot = std::rc::Rc::new(std::cell::Cell::new(HWND::default()));
            let tray_hwnd_cap = tray_hwnd_slot.clone();

            let tray_task = cx.update(|cx| {
                set_next_popup_overlay(Some(tray_ov));
                cx.open_window(
                    WindowOptions {
                        window_bounds: Some(WindowBounds::Windowed(bounds_from_px(tray_win_r, dpi))),
                        titlebar: None,
                        focus: false,
                        show: true,
                        kind: WindowKind::PopUp,
                        is_movable: false,
                        is_resizable: false,
                        is_minimizable: false,
                        window_background: WindowBackgroundAppearance::Transparent,
                        ..Default::default()
                    },
                    move |window, cx| {
                        if let Some(hwnd) = window_hwnd(window) {
                            tray_hwnd_cap.set(hwnd);
                            set_pre_scene_hook(hwnd, Some(tray_glass_hook.make_hook()));
                            set_window_overlay_behavior(hwnd, Some(tray_ov_inner));
                        }
                        cx.new(|cx| TrayView::new(ws_for_tray, cx))
                    },
                )
            });

            if let Ok(handle) = tray_task.await {
                let hwnd = tray_hwnd_slot.get();
                ws_boot.update(cx, |ws, _| {
                    ws.tray_win = Some(ManagedWin {
                        handle: handle.into(),
                        hwnd,
                        glass: tray_glass,
                        rect_px: tray_win_r,
                        plate_rect_px: tray_plate_r,
                        visible: true,
                    });
                });
            }
        })
        .detach();

        // Spawn WinBridge event receiver loop
        if let Some(rx) = bridge_rx {
            let ws_ev = ws_entity.clone();
            cx.spawn(async move |cx| {
                while let Ok(ev) = rx.recv().await {
                    let keep_going = ws_ev.update(cx, |ws, cx| ws.handle_bridge_event(ev, cx));
                    if !keep_going {
                        break;
                    }
                }
            })
            .detach();
        }

        // Spawn lightweight 420ms system/dock/clock/IME/fullscreen polling loop
        let ws_poll = ws_entity.clone();
        cx.spawn(async move |cx| {
            loop {
                cx.background_executor().timer(Duration::from_millis(420)).await;
                let alive = ws_poll.update(cx, |ws, cx| {
                    if ws.shutting_down {
                        return false;
                    }
                    ws.poll_tick(cx);
                    true
                });
                if !alive {
                    break;
                }
            }
        })
        .detach();
    }

    fn ctrl_hwnd(&self) -> HWND {
        self.bridge.as_ref().map(|b| b.hwnd).unwrap_or_default()
    }

    fn compute_dock_window_spec(&self) -> (GlassFrameSpec, RECT, RECT, OverlayBehavior, f32) {
        let dpi = self.core.display.scale;
        let pad = (SHADOW_PAD_DIP * dpi).round() as i32;
        let plate_r = self.core.geom.dock_rect;
        let win_r = padded_rect(plate_r, pad);
        let dark = self.core.is_dark_glass();
        let (lens_pos, lens_power) = match self.dock_lens_dip {
            Some((lx, ly)) => ([lx * dpi, ly * dpi], 1.0),
            None => ([0.0, 0.0], 0.0),
        };
        let plate = PlateParams::styled(
            [pad as f32, pad as f32],
            [(plate_r.right - plate_r.left) as f32, (plate_r.bottom - plate_r.top) as f32],
            self.core.geom.plate_radius_px,
            dpi,
            dark,
            false,
            self.core.cfg.glass,
            lens_pos,
            lens_power,
        );
        let spec = GlassFrameSpec {
            win_origin: (win_r.left, win_r.top),
            plates: vec![plate],
            backdrop: self.core.backdrop.clone(),
        };
        let ov = OverlayBehavior {
            no_activate: true,
            click_through: false,
            hit_rects: vec![hit_rect_for_plate(win_r, plate_r)],
        };
        (spec, win_r, plate_r, ov, dpi)
    }

    fn compute_tray_window_spec(&self) -> (GlassFrameSpec, RECT, RECT, OverlayBehavior, f32) {
        let dpi = self.core.display.scale;
        let pad = (SHADOW_PAD_DIP * dpi).round() as i32;
        let plate_r = self.core.geom.tray_rect;
        let win_r = padded_rect(plate_r, pad);
        let dark = self.core.is_dark_glass();
        let (lens_pos, lens_power) = match self.tray_lens_dip {
            Some((lx, ly)) => ([lx * dpi, ly * dpi], 1.0),
            None => ([0.0, 0.0], 0.0),
        };
        let plate = PlateParams::styled(
            [pad as f32, pad as f32],
            [(plate_r.right - plate_r.left) as f32, (plate_r.bottom - plate_r.top) as f32],
            self.core.geom.plate_radius_px,
            dpi,
            dark,
            false,
            self.core.cfg.glass,
            lens_pos,
            lens_power,
        );
        let spec = GlassFrameSpec {
            win_origin: (win_r.left, win_r.top),
            plates: vec![plate],
            backdrop: self.core.backdrop.clone(),
        };
        let ov = OverlayBehavior {
            no_activate: true,
            click_through: false,
            hit_rects: vec![hit_rect_for_plate(win_r, plate_r)],
        };
        (spec, win_r, plate_r, ov, dpi)
    }

    pub fn set_dock_lens(&mut self, pt_dip: Option<(f32, f32)>) {
        if self.dock_lens_dip != pt_dip {
            self.dock_lens_dip = pt_dip;
            let (spec, _, _, _, _) = self.compute_dock_window_spec();
            if let Some(ref w) = self.dock_win {
                w.glass.update(spec);
            }
        }
    }

    pub fn set_tray_lens(&mut self, pt_dip: Option<(f32, f32)>) {
        if self.tray_lens_dip != pt_dip {
            self.tray_lens_dip = pt_dip;
            let (spec, _, _, _, _) = self.compute_tray_window_spec();
            if let Some(ref w) = self.tray_win {
                w.glass.update(spec);
            }
        }
    }

    pub fn sync_persistent_windows(&mut self, cx: &mut Context<Self>) {
        let show = !self.core.fullscreen_hidden;
        let (d_spec, d_win_r, d_plate_r, d_ov, _) = self.compute_dock_window_spec();
        if let Some(ref mut dw) = self.dock_win {
            dw.glass.update(d_spec);
            if dw.rect_px != d_win_r || dw.plate_rect_px != d_plate_r {
                dw.rect_px = d_win_r;
                dw.plate_rect_px = d_plate_r;
                set_window_overlay_behavior(dw.hwnd, Some(d_ov));
                place_window_px_deferred(dw.handle, dw.hwnd, d_win_r, show, false, cx);
            }
            dw.set_visible(show);
            dw.refresh(cx);
        }

        let (t_spec, t_win_r, t_plate_r, t_ov, _) = self.compute_tray_window_spec();
        if let Some(ref mut tw) = self.tray_win {
            tw.glass.update(t_spec);
            if tw.rect_px != t_win_r || tw.plate_rect_px != t_plate_r {
                tw.rect_px = t_win_r;
                tw.plate_rect_px = t_plate_r;
                set_window_overlay_behavior(tw.hwnd, Some(t_ov));
                place_window_px_deferred(tw.handle, tw.hwnd, t_win_r, show, false, cx);
            }
            tw.set_visible(show);
            tw.refresh(cx);
        }
    }

    fn handle_bridge_event(&mut self, ev: BridgeEvent, cx: &mut Context<Self>) -> bool {
        match ev {
            BridgeEvent::TaskbarCreated => {
                taskbar::hide();
                taskbar::reset_appbar_registration();
                if !self.core.fullscreen_hidden {
                    let _ = taskbar::reserve_bottom(
                        self.ctrl_hwnd(),
                        self.core.display.rect,
                        self.core.geom.reserve_px,
                        CB_APPBAR,
                    );
                }
            }
            BridgeEvent::AppBarPosChanged => {
                if !self.core.fullscreen_hidden {
                    let _ = taskbar::reserve_bottom(
                        self.ctrl_hwnd(),
                        self.core.display.rect,
                        self.core.geom.reserve_px,
                        CB_APPBAR,
                    );
                }
            }
            BridgeEvent::AppBarFullscreen(_) => {
                self.poll_tick(cx);
            }
            BridgeEvent::HotkeyWinX => self.toggle_flyout(OpenFlyout::StartMenu, cx),
            BridgeEvent::HotkeyWinA => self.toggle_flyout(OpenFlyout::QuickControl, cx),
            BridgeEvent::HotkeyWinN => self.toggle_flyout(OpenFlyout::NotifyCalendar, cx),
            BridgeEvent::TrayDataUpdated => {
                if self.core.open_flyout == OpenFlyout::TrayOverflow {
                    self.relayout_active_flyout(cx);
                }
            }
            BridgeEvent::DisplayChanged => {
                self.core.display = display::Display::primary();
                let band_h = ((760.0 * self.core.display.scale).round() as u32)
                    .min(self.core.display.height_px() as u32);
                let strip = wallpaper::capture_bottom_band(self.core.display.rect, band_h);
                self.core.backdrop = Some(BackdropImage::from_strip(&strip));
                self.core.recompute_geometry();
                if !self.core.fullscreen_hidden {
                    let _ = taskbar::reserve_bottom(
                        self.ctrl_hwnd(),
                        self.core.display.rect,
                        self.core.geom.reserve_px,
                        CB_APPBAR,
                    );
                }
                self.sync_persistent_windows(cx);
                cx.notify();
            }
            BridgeEvent::EmergencyExit | BridgeEvent::ShutdownRequested => {
                self.shutdown_and_quit(cx);
                return false;
            }
        }
        true
    }

    fn poll_tick(&mut self, cx: &mut Context<Self>) {
        taskbar::keep_hidden();
        if !self.core.fullscreen_hidden {
            taskbar::ensure_bottom_reserved(
                self.ctrl_hwnd(),
                self.core.display.rect,
                self.core.geom.reserve_px,
                CB_APPBAR,
            );
        }

        let mut dirty = false;

        if self.core.power_confirm != PowerConfirm::None
            && self.core.power_confirm_at.elapsed() >= Duration::from_secs(3)
        {
            self.core.power_confirm = PowerConfirm::None;
            dirty = true;
        }

        let fs = self.core.cfg.dock.auto_hide_fullscreen
            && taskbar::is_foreground_fullscreen(self.core.display.rect, self.core.own_pid);
        if fs != self.core.fullscreen_hidden {
            self.core.fullscreen_hidden = fs;
            hotkeys::set_enabled(!fs);
            if fs {
                self.close_flyout(cx);
                self.close_winlist(cx);
                self.hide_tooltip(cx);
                self.close_context_menu(cx);
                taskbar::unreserve_bottom();
            } else {
                let _ = taskbar::reserve_bottom(
                    self.ctrl_hwnd(),
                    self.core.display.rect,
                    self.core.geom.reserve_px,
                    CB_APPBAR,
                );
            }
            self.sync_persistent_windows(cx);
            dirty = true;
        }

        if self.core.focus_timer.tick() && self.core.open_flyout == OpenFlyout::NotifyCalendar {
            dirty = true;
        }

        let (tm, dt) = format_local_clock();
        if tm != self.core.clock_time || dt != self.core.clock_date {
            self.core.clock_time = tm;
            self.core.clock_date = dt;
            dirty = true;
        }

        let ime_now = ime::read_state(self.core.own_pid, self.core.last_ext_fg);
        if ime_now.target_hwnd != 0 {
            self.core.last_ext_fg = ime_now.target_hwnd;
        }
        if ime_now.is_chinese != self.core.ime_state.is_chinese || ime_now.lang_id != self.core.ime_state.lang_id {
            self.core.ime_state = ime_now;
            dirty = true;
        }

        let now = Instant::now();
        let prev = self
            .core
            .sys_slot
            .lock()
            .map(|g| g.clone())
            .unwrap_or_else(|_| self.core.sys_state.clone());
        let mut fast = sysctl::read_fast_snapshot(&prev);
        if now < self.core.bright_user_until {
            fast.brightness = self.core.sys_state.brightness;
        }
        if now < self.core.vol_user_until {
            fast.volume = self.core.sys_state.volume;
            fast.muted = self.core.sys_state.muted;
        }
        let sys_changed = (fast.volume - self.core.sys_state.volume).abs() > 0.01
            || fast.muted != self.core.sys_state.muted
            || fast.battery_pct != self.core.sys_state.battery_pct
            || fast.charging != self.core.sys_state.charging
            || fast.wifi_connected != self.core.sys_state.wifi_connected
            || fast.wifi_on != self.core.sys_state.wifi_on
            || fast.bt_on != self.core.sys_state.bt_on
            || fast.power_saver != self.core.sys_state.power_saver
            || fast.dark_mode != self.core.sys_state.dark_mode
            || fast.brightness != self.core.sys_state.brightness;
        if sys_changed {
            self.core.sys_state = fast.clone();
            if let Ok(mut g) = self.core.sys_slot.lock() {
                *g = fast;
            }
            dirty = true;
        }

        if self.core.last_sys_refresh.elapsed() >= Duration::from_secs(12) {
            self.core.last_sys_refresh = Instant::now();
            sysctl::spawn_full_refresh(self.core.sys_slot.clone());
        }

        let sig = wallpaper::wallpaper_fingerprint();
        if sig != self.core.wallpaper_sig {
            self.core.wallpaper_sig = sig;
            let band_h = ((760.0 * self.core.display.scale).round() as u32)
                .min(self.core.display.height_px() as u32);
            let strip = wallpaper::capture_bottom_band(self.core.display.rect, band_h);
            self.core.backdrop = Some(BackdropImage::from_strip(&strip));
            self.sync_persistent_windows(cx);
            dirty = true;
        }

        if self.core.refresh_dock_items() {
            self.sync_persistent_windows(cx);
            dirty = true;
        }

        // Guard against stuck tooltip/winlist when pointer exits window rapidly
        self.check_hover_leave_guard(cx);

        if dirty {
            cx.notify();
        }
    }

    fn check_hover_leave_guard(&mut self, cx: &mut Context<Self>) {
        if self.tooltip_win.is_none() && self.winlist_win.is_none() {
            return;
        }
        let mut pt = POINT::default();
        if unsafe { GetCursorPos(&mut pt) }.is_err() {
            return;
        }
        let in_dock = self
            .dock_win
            .as_ref()
            .is_some_and(|w| pt_in_rect(pt, w.plate_rect_px));
        if self.tooltip_win.is_some() && !in_dock {
            self.hide_tooltip(cx);
        }
        if let Some(ref wl) = self.winlist_win {
            let in_wl = pt_in_rect(pt, wl.plate_rect_px);
            let in_bridge = self.dock_win.as_ref().is_some_and(|dw| {
                let bridge = RECT {
                    left: wl.plate_rect_px.left.min(dw.plate_rect_px.left),
                    top: wl.plate_rect_px.top,
                    right: wl.plate_rect_px.right.max(dw.plate_rect_px.right),
                    bottom: dw.plate_rect_px.bottom,
                };
                pt_in_rect(pt, bridge)
            });
            if !in_dock && !in_wl && !in_bridge {
                self.close_winlist(cx);
            }
        }
    }

    fn ensure_outside_click_watcher(&mut self, cx: &mut Context<Self>) {
        if self.watcher_running {
            return;
        }
        self.watcher_running = true;
        self.prev_global_mouse_down = true; // ignore the opening click itself
        cx.spawn(async move |weak_ws, cx| {
            loop {
                cx.background_executor().timer(Duration::from_millis(40)).await;
                let keep = weak_ws
                    .update(cx, |ws, cx| {
                        let any_popup = ws.flyout_win.is_some() || ws.context_win.is_some();
                        if !any_popup {
                            ws.watcher_running = false;
                            return false;
                        }
                        let down = unsafe {
                            ((GetAsyncKeyState(VK_LBUTTON.0 as i32) as u16) & 0x8000) != 0
                                || ((GetAsyncKeyState(VK_RBUTTON.0 as i32) as u16) & 0x8000) != 0
                        };
                        if down && !ws.prev_global_mouse_down {
                            let mut pt = POINT::default();
                            if unsafe { GetCursorPos(&mut pt) }.is_ok() {
                                let inside_any = [
                                    ws.dock_win.as_ref(),
                                    ws.tray_win.as_ref(),
                                    ws.flyout_win.as_ref(),
                                    ws.context_win.as_ref(),
                                ]
                                .into_iter()
                                .flatten()
                                .any(|w| pt_in_rect(pt, w.plate_rect_px));
                                if !inside_any {
                                    ws.close_flyout(cx);
                                    ws.close_context_menu(cx);
                                    ws.watcher_running = false;
                                    return false;
                                }
                            }
                        }
                        ws.prev_global_mouse_down = down;
                        true
                    })
                    .unwrap_or(false);
                if !keep {
                    break;
                }
            }
        })
        .detach();
    }

    // ---- Live Settings & Actions

    pub fn apply_live_settings(&mut self, geometry_changed: bool, cx: &mut Context<Self>) {
        self.core.cfg.glass.sanitize();
        self.core.cfg.dock.sanitize();
        self.core.cfg.save();
        if geometry_changed {
            self.core.recompute_geometry();
            if !self.core.fullscreen_hidden {
                let _ = taskbar::reserve_bottom(
                    self.ctrl_hwnd(),
                    self.core.display.rect,
                    self.core.geom.reserve_px,
                    CB_APPBAR,
                );
            }
        }
        self.sync_persistent_windows(cx);
        self.refresh_settings_glass(cx);
        if self.core.open_flyout != OpenFlyout::None {
            self.relayout_active_flyout(cx);
        }
        cx.notify();
    }

    pub fn toggle_pin_item(&mut self, idx: usize, cx: &mut Context<Self>) {
        let Some(it) = self.core.items.get(idx).cloned() else {
            return;
        };
        if it.pinned {
            self.core
                .cfg
                .pinned
                .retain(|t| shell::resolve_target_identity(t).key != it.key);
        } else {
            self.core.cfg.pinned.push(it.target);
        }
        self.core.cfg.save();
        self.core.refresh_dock_items();
        self.sync_persistent_windows(cx);
        cx.notify();
    }

    pub fn resync_pinned_from_windows(&mut self, cx: &mut Context<Self>) {
        self.core.resync_pinned_from_windows();
        self.sync_persistent_windows(cx);
        cx.notify();
    }

    pub fn force_refresh_all(&mut self, cx: &mut Context<Self>) {
        self.core.wallpaper_sig = 0;
        sysctl::spawn_full_refresh(self.core.sys_slot.clone());
        self.poll_tick(cx);
        cx.notify();
    }

    pub fn shutdown_and_quit(&mut self, cx: &mut Context<Self>) {
        if self.shutting_down {
            return;
        }
        self.shutting_down = true;
        self.core.focus_timer.stop();
        notify_cal::restore_focus_dnd_on_exit();
        hotkeys::stop();
        self.close_flyout(cx);
        self.close_winlist(cx);
        self.hide_tooltip(cx);
        self.close_context_menu(cx);
        self.close_settings_window(cx);
        if let Some(w) = self.dock_win.take() {
            w.destroy(cx);
        }
        if let Some(w) = self.tray_win.take() {
            w.destroy(cx);
        }
        tray::stop();
        taskbar::restore(false);
        self.bridge = None;

        // Sweep any remaining GPUI windows (including the currently-clicked window) on the next turn,
        // then guarantee clean message-loop termination via both `cx.quit()` and `PostQuitMessage(0)`.
        let remaining_windows = cx.windows();
        cx.quit();
        cx.spawn(async move |_, cx| {
            cx.update(|cx| {
                for wh in remaining_windows {
                    let _ = wh.update(cx, |_, window, _| {
                        window.remove_window();
                    });
                }
                cx.quit();
            });
            unsafe {
                PostQuitMessage(0);
            }
        })
        .detach();
    }

    // ---- Tooltip (On-demand destroy-on-close, click-through)

    pub fn show_tooltip(&mut self, tip_cx_screen: f32, text: String, cx: &mut Context<Self>) {
        if self.core.fullscreen_hidden || text.is_empty() {
            return;
        }
        let dpi = self.core.display.scale;
        let units: usize = text.chars().map(|c| if c.is_ascii() { 1 } else { 2 }).sum();
        let pill_w = ((units as f32 * 7.4 + 26.0) * dpi).clamp(48.0 * dpi, 280.0 * dpi);
        let pill_h = (30.0 * dpi).round();
        let (wx, wy, ww, wh, pad) = compute_tooltip_window_rect(
            self.core.display.rect,
            self.core.geom.dock_rect.top,
            tip_cx_screen,
            pill_w,
            pill_h,
            dpi,
        );
        let win_r = RECT {
            left: wx,
            top: wy,
            right: wx + ww as i32,
            bottom: wy + wh as i32,
        };
        let plate_r = RECT {
            left: wx + pad as i32,
            top: wy + pad as i32,
            right: wx + pad as i32 + pill_w.round() as i32,
            bottom: wy + pad as i32 + pill_h.round() as i32,
        };

        let mut plate = PlateParams::styled(
            [pad, pad],
            [pill_w, pill_h],
            pill_h * 0.5,
            dpi,
            self.core.is_dark_glass(),
            true,
            self.core.cfg.glass,
            [0.0, 0.0],
            0.0,
        );
        plate.shadow_scale = TOOLTIP_SHADOW_SCALE;
        plate.shadow_alpha *= TOOLTIP_SHADOW_ALPHA;
        let spec = GlassFrameSpec {
            win_origin: (win_r.left, win_r.top),
            plates: vec![plate],
            backdrop: self.core.backdrop.clone(),
        };

        self.tooltip_text = Some(text);
        if let Some(ref mut tw) = self.tooltip_win {
            tw.glass.update(spec);
            tw.rect_px = win_r;
            tw.plate_rect_px = plate_r;
            place_window_px_deferred(tw.handle, tw.hwnd, win_r, true, false, cx);
            tw.refresh(cx);
            cx.notify();
            return;
        }

        self.tooltip_open_gen += 1;
        let gen = self.tooltip_open_gen;
        let glass = GlassPassHandle::new(spec);
        let glass_hook = glass.clone();
        let ov = OverlayBehavior {
            no_activate: true,
            click_through: true,
            hit_rects: Vec::new(),
        };
        let ov_inner = ov.clone();
        let ws_entity = cx.entity();

        cx.spawn(async move |weak_ws, cx| {
            let hwnd_slot = std::rc::Rc::new(std::cell::Cell::new(HWND::default()));
            let hwnd_cap = hwnd_slot.clone();
            let ws_view = ws_entity.clone();
            let task = cx.update(|cx| {
                set_next_popup_overlay(Some(ov));
                cx.open_window(
                    WindowOptions {
                        window_bounds: Some(WindowBounds::Windowed(bounds_from_px(win_r, dpi))),
                        titlebar: None,
                        focus: false,
                        show: true,
                        kind: WindowKind::PopUp,
                        is_movable: false,
                        is_resizable: false,
                        is_minimizable: false,
                        window_background: WindowBackgroundAppearance::Transparent,
                        ..Default::default()
                    },
                    move |window, cx| {
                        if let Some(hwnd) = window_hwnd(window) {
                            hwnd_cap.set(hwnd);
                            set_pre_scene_hook(hwnd, Some(glass_hook.make_hook()));
                            set_window_overlay_behavior(hwnd, Some(ov_inner));
                        }
                        cx.new(|cx| TooltipView::new(ws_view, cx))
                    },
                )
            });
            if let Ok(handle) = task.await {
                let hwnd = hwnd_slot.get();
                let _ = weak_ws.update(cx, |ws, cx| {
                    let mw = ManagedWin {
                        handle: handle.into(),
                        hwnd,
                        glass,
                        rect_px: win_r,
                        plate_rect_px: plate_r,
                        visible: true,
                    };
                    if ws.tooltip_open_gen != gen || ws.tooltip_text.is_none() {
                        mw.destroy(cx);
                    } else {
                        if let Some(old) = ws.tooltip_win.replace(mw) {
                            old.destroy(cx);
                        }
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    pub fn hide_tooltip(&mut self, cx: &mut Context<Self>) {
        self.tooltip_open_gen += 1;
        self.tooltip_text = None;
        if let Some(w) = self.tooltip_win.take() {
            w.destroy(cx);
        }
    }

    // ---- Multi-Window Hover List (WinList, on-demand destroy-on-close)

    pub fn open_winlist(&mut self, item_idx: usize, anchor_cx_screen: f32, cx: &mut Context<Self>) {
        let Some(item) = self.core.items.get(item_idx) else {
            return;
        };
        if item.windows.len() < 2 || self.core.fullscreen_hidden {
            self.close_winlist(cx);
            return;
        }
        self.winlist_item_idx = Some(item_idx);
        let dpi = self.core.display.scale;
        let pad = (SHADOW_PAD_DIP * dpi).round() as i32;
        let w_px = (264.0 * dpi).round() as i32;
        let h_dip = 40.0 + item.windows.len().min(8) as f32 * 34.0;
        let h_px = (h_dip * dpi).round() as i32;
        let mon = self.core.display.rect;
        let gap = (FLYOUT_GAP_DIP * dpi).round() as i32;
        let left = (anchor_cx_screen.round() as i32 - w_px / 2)
            .clamp(mon.left + (8.0 * dpi) as i32, (mon.right - w_px - (8.0 * dpi) as i32).max(mon.left));
        let top = (self.core.geom.dock_rect.top - gap - h_px).max(mon.top + (8.0 * dpi) as i32);
        let plate_r = RECT {
            left,
            top,
            right: left + w_px,
            bottom: top + h_px,
        };
        let win_r = padded_rect(plate_r, pad);
        self.core.capture_flyout_live_backdrop(win_r);

        let plate = PlateParams::styled(
            [pad as f32, pad as f32],
            [w_px as f32, h_px as f32],
            16.0 * dpi,
            dpi,
            self.core.flyout_is_dark(),
            true,
            self.core.cfg.glass,
            [0.0, 0.0],
            0.0,
        );
        let spec = GlassFrameSpec {
            win_origin: (win_r.left, win_r.top),
            plates: vec![plate],
            backdrop: self.core.active_flyout_backdrop(),
        };
        let ov = OverlayBehavior {
            no_activate: true,
            click_through: false,
            hit_rects: vec![hit_rect_for_plate(win_r, plate_r)],
        };

        if let Some(ref mut wl) = self.winlist_win {
            wl.glass.update(spec);
            wl.rect_px = win_r;
            wl.plate_rect_px = plate_r;
            set_window_overlay_behavior(wl.hwnd, Some(ov));
            place_window_px_deferred(wl.handle, wl.hwnd, win_r, true, false, cx);
            wl.refresh(cx);
            cx.notify();
            return;
        }

        self.winlist_open_gen += 1;
        let gen = self.winlist_open_gen;
        let glass = GlassPassHandle::new(spec);
        let glass_hook = glass.clone();
        let ov_inner = ov.clone();
        let ws_entity = cx.entity();

        cx.spawn(async move |weak_ws, cx| {
            let hwnd_slot = std::rc::Rc::new(std::cell::Cell::new(HWND::default()));
            let hwnd_cap = hwnd_slot.clone();
            let ws_view = ws_entity.clone();
            let task = cx.update(|cx| {
                set_next_popup_overlay(Some(ov));
                cx.open_window(
                    WindowOptions {
                        window_bounds: Some(WindowBounds::Windowed(bounds_from_px(win_r, dpi))),
                        titlebar: None,
                        focus: false,
                        show: true,
                        kind: WindowKind::PopUp,
                        is_movable: false,
                        is_resizable: false,
                        is_minimizable: false,
                        window_background: WindowBackgroundAppearance::Transparent,
                        ..Default::default()
                    },
                    move |window, cx| {
                        if let Some(hwnd) = window_hwnd(window) {
                            hwnd_cap.set(hwnd);
                            set_pre_scene_hook(hwnd, Some(glass_hook.make_hook()));
                            set_window_overlay_behavior(hwnd, Some(ov_inner));
                        }
                        cx.new(|cx| WinListView::new(ws_view, cx))
                    },
                )
            });
            if let Ok(handle) = task.await {
                let hwnd = hwnd_slot.get();
                let _ = weak_ws.update(cx, |ws, cx| {
                    let mw = ManagedWin {
                        handle: handle.into(),
                        hwnd,
                        glass,
                        rect_px: win_r,
                        plate_rect_px: plate_r,
                        visible: true,
                    };
                    if ws.winlist_open_gen != gen || ws.winlist_item_idx.is_none() {
                        mw.destroy(cx);
                    } else {
                        if let Some(old) = ws.winlist_win.replace(mw) {
                            old.destroy(cx);
                        }
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    pub fn refresh_winlist_or_close(&mut self, cx: &mut Context<Self>) {
        let keep = self
            .winlist_item_idx
            .and_then(|i| self.core.items.get(i))
            .is_some_and(|it| !it.windows.is_empty());
        if !keep {
            self.close_winlist(cx);
        } else {
            cx.notify();
        }
    }

    pub fn close_winlist(&mut self, cx: &mut Context<Self>) {
        self.winlist_open_gen += 1;
        self.winlist_item_idx = None;
        if let Some(w) = self.winlist_win.take() {
            w.destroy(cx);
        }
    }

    // ---- Primary Flyouts (StartMenu, QuickControl, NotifyCalendar, TrayOverflow)

    pub fn toggle_flyout(&mut self, target: OpenFlyout, cx: &mut Context<Self>) {
        if self.core.open_flyout == target {
            self.close_flyout(cx);
            return;
        }
        self.close_flyout(cx);
        self.close_winlist(cx);
        self.hide_tooltip(cx);
        self.close_context_menu(cx);
        if self.core.fullscreen_hidden {
            return;
        }
        self.core.open_flyout = target;
        match target {
            OpenFlyout::TrayOverflow => {
                let _ = tray::start(self.ctrl_hwnd());
            }
            OpenFlyout::QuickControl => {
                sysctl::spawn_full_refresh(self.core.sys_slot.clone());
                self.core.quick_page = QuickPage::Main;
                self.core.quick_status_msg = None;
                self.spawn_quick_wifi_scan(true, cx);
                self.spawn_quick_bt_scan(cx);
            }
            OpenFlyout::StartMenu => {
                self.core.power_confirm = PowerConfirm::None;
            }
            OpenFlyout::NotifyCalendar => {
                self.core.notices = notify_cal::load_notifications();
                self.core.dnd_enabled = notify_cal::read_dnd();
                let st: SYSTEMTIME = unsafe { GetLocalTime() };
                self.core.cal_view_year = st.wYear as i32;
                self.core.cal_view_month = st.wMonth as u32;
            }
            OpenFlyout::None => return,
        }

        self.spawn_active_flyout_window(cx);
        self.ensure_outside_click_watcher(cx);
        cx.notify();
    }

    fn compute_flyout_geometry(&self) -> Option<(RECT, RECT, Vec<PlateParams>, OverlayBehavior)> {
        let dpi = self.core.display.scale;
        let pad = (SHADOW_PAD_DIP * dpi).round() as i32;
        let gap = (FLYOUT_GAP_DIP * dpi).round() as i32;
        let mon = self.core.display.rect;
        let dark = self.core.flyout_is_dark();

        match self.core.open_flyout {
            OpenFlyout::None => None,
            OpenFlyout::TrayOverflow => {
                let now = Instant::now();
                let cnt = tray::with_icons(|v| v.map(|v| v.iter().filter(|i| i.visible(now)).count()).unwrap_or(0));
                let (w_dip, h_dip, _, _) = overflow_grid_metrics(cnt);
                let w_px = (w_dip * dpi).round() as i32;
                let h_px = (h_dip * dpi).round() as i32;
                let left = self
                    .core
                    .geom
                    .tray_rect
                    .left
                    .clamp(mon.left + (8.0 * dpi) as i32, (mon.right - w_px - (8.0 * dpi) as i32).max(mon.left));
                let top = (self.core.geom.tray_rect.top - gap - h_px).max(mon.top + (8.0 * dpi) as i32);
                let plate_r = RECT {
                    left,
                    top,
                    right: left + w_px,
                    bottom: top + h_px,
                };
                let win_r = padded_rect(plate_r, pad);
                let plate = PlateParams::styled(
                    [pad as f32, pad as f32],
                    [w_px as f32, h_px as f32],
                    16.0 * dpi,
                    dpi,
                    dark,
                    true,
                    self.core.cfg.glass,
                    [0.0, 0.0],
                    0.0,
                );
                let ov = OverlayBehavior {
                    no_activate: true,
                    click_through: false,
                    hit_rects: vec![hit_rect_for_plate(win_r, plate_r)],
                };
                Some((win_r, plate_r, vec![plate], ov))
            }
            OpenFlyout::StartMenu => {
                let w_px = (START_MENU_W_DIP * dpi).round() as i32;
                let h_px = (START_MENU_H_DIP * dpi).round() as i32;
                let left = self
                    .core
                    .geom
                    .dock_rect
                    .left
                    .clamp(mon.left + (8.0 * dpi) as i32, (mon.right - w_px - (8.0 * dpi) as i32).max(mon.left));
                let top = (self.core.geom.dock_rect.top - gap - h_px).max(mon.top + (8.0 * dpi) as i32);
                let plate_r = RECT {
                    left,
                    top,
                    right: left + w_px,
                    bottom: top + h_px,
                };
                let win_r = padded_rect(plate_r, pad);
                let plate = PlateParams::styled(
                    [pad as f32, pad as f32],
                    [w_px as f32, h_px as f32],
                    18.0 * dpi,
                    dpi,
                    dark,
                    true,
                    self.core.cfg.glass,
                    [0.0, 0.0],
                    0.0,
                );
                let ov = OverlayBehavior {
                    no_activate: true,
                    click_through: false,
                    hit_rects: vec![hit_rect_for_plate(win_r, plate_r)],
                };
                Some((win_r, plate_r, vec![plate], ov))
            }
            OpenFlyout::QuickControl => {
                let w_px = (QUICK_W_DIP * dpi).round() as i32;
                let h_dip = if self.core.quick_page == QuickPage::Main {
                    QUICK_MAIN_H_DIP
                } else {
                    QUICK_SUB_H_DIP
                };
                let h_px = (h_dip * dpi).round() as i32;
                let right = self.core.geom.tray_rect.right;
                let left = (right - w_px).max(mon.left + (8.0 * dpi) as i32);
                let top = (self.core.geom.tray_rect.top - gap - h_px).max(mon.top + (8.0 * dpi) as i32);
                let plate_r = RECT {
                    left,
                    top,
                    right: left + w_px,
                    bottom: top + h_px,
                };
                let win_r = padded_rect(plate_r, pad);
                let plate = PlateParams::styled(
                    [pad as f32, pad as f32],
                    [w_px as f32, h_px as f32],
                    18.0 * dpi,
                    dpi,
                    dark,
                    true,
                    self.core.cfg.glass,
                    [0.0, 0.0],
                    0.0,
                );
                let ov = OverlayBehavior {
                    no_activate: true,
                    click_through: false,
                    hit_rects: vec![hit_rect_for_plate(win_r, plate_r)],
                };
                Some((win_r, plate_r, vec![plate], ov))
            }
            OpenFlyout::NotifyCalendar => {
                let (top_h_dip, bot_h_dip) =
                    notify_card_heights_dip(self.core.notices.len(), self.core.cal_expanded);
                let w_px = (NOTIFY_W_DIP * dpi).round() as i32;
                let top_h_px = (top_h_dip * dpi).round() as i32;
                let bot_h_px = (bot_h_dip * dpi).round() as i32;
                let card_gap_px = (NOTIFY_CARD_GAP_DIP * dpi).round() as i32;
                let total_h_px = top_h_px + card_gap_px + bot_h_px;
                let right = self.core.geom.tray_rect.right;
                let left = (right - w_px).max(mon.left + (8.0 * dpi) as i32);
                let top = (self.core.geom.tray_rect.top - gap - total_h_px).max(mon.top + (8.0 * dpi) as i32);
                let plate_r = RECT {
                    left,
                    top,
                    right: left + w_px,
                    bottom: top + total_h_px,
                };
                let win_r = padded_rect(plate_r, pad);
                let plate_top = PlateParams::styled(
                    [pad as f32, pad as f32],
                    [w_px as f32, top_h_px as f32],
                    18.0 * dpi,
                    dpi,
                    dark,
                    true,
                    self.core.cfg.glass,
                    [0.0, 0.0],
                    0.0,
                );
                let plate_bot = PlateParams::styled(
                    [pad as f32, (pad + top_h_px + card_gap_px) as f32],
                    [w_px as f32, bot_h_px as f32],
                    18.0 * dpi,
                    dpi,
                    dark,
                    true,
                    self.core.cfg.glass,
                    [0.0, 0.0],
                    0.0,
                );
                let ov = OverlayBehavior {
                    no_activate: true,
                    click_through: false,
                    hit_rects: vec![
                        [pad, pad, pad + w_px, pad + top_h_px],
                        [
                            pad,
                            pad + top_h_px + card_gap_px,
                            pad + w_px,
                            pad + top_h_px + card_gap_px + bot_h_px,
                        ],
                    ],
                };
                Some((win_r, plate_r, vec![plate_top, plate_bot], ov))
            }
        }
    }

    fn spawn_active_flyout_window(&mut self, cx: &mut Context<Self>) {
        let target = self.core.open_flyout;
        let Some((win_r, _, _, _)) = self.compute_flyout_geometry() else {
            return;
        };
        // Capture live behind-window desktop BEFORE the flyout opens.
        // For TrayOverflow, capture a generous region above the status capsule so growing from
        // 0 -> 8 -> 16 icons always refracts valid behind-window desktop pixels cleanly.
        let capture_r = if target == OpenFlyout::TrayOverflow {
            let dpi = self.core.display.scale;
            let mon = self.core.display.rect;
            let w_cap = (320.0 * dpi).round() as i32;
            let h_cap = (320.0 * dpi).round() as i32;
            RECT {
                left: (self.core.geom.tray_rect.right - w_cap).max(mon.left),
                top: (self.core.geom.tray_rect.top - h_cap).max(mon.top),
                right: mon.right,
                bottom: self.core.geom.tray_rect.bottom.min(mon.bottom),
            }
        } else {
            win_r
        };
        self.core.capture_flyout_live_backdrop(capture_r);
        let Some((win_r, plate_r, plates, ov)) = self.compute_flyout_geometry() else {
            return;
        };
        let dpi = self.core.display.scale;
        let spec = GlassFrameSpec {
            win_origin: (win_r.left, win_r.top),
            plates,
            backdrop: self.core.active_flyout_backdrop(),
        };

        self.flyout_open_gen += 1;
        let gen = self.flyout_open_gen;
        let glass = GlassPassHandle::new(spec);
        let glass_hook = glass.clone();
        let ov_inner = ov.clone();
        let ws_entity = cx.entity();

        cx.spawn(async move |weak_ws, cx| {
            let hwnd_slot = std::rc::Rc::new(std::cell::Cell::new(HWND::default()));
            let hwnd_cap = hwnd_slot.clone();
            let ws_view = ws_entity.clone();
            let opts = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds_from_px(win_r, dpi))),
                titlebar: None,
                focus: false,
                show: true,
                kind: WindowKind::PopUp,
                is_movable: false,
                is_resizable: false,
                is_minimizable: false,
                window_background: WindowBackgroundAppearance::Transparent,
                ..Default::default()
            };

            let handle_opt: Option<AnyWindowHandle> = match target {
                OpenFlyout::TrayOverflow => {
                    let task = cx.update(|cx| {
                        set_next_popup_overlay(Some(ov));
                        cx.open_window(opts, move |window, cx| {
                            if let Some(hwnd) = window_hwnd(window) {
                                hwnd_cap.set(hwnd);
                                set_pre_scene_hook(hwnd, Some(glass_hook.make_hook()));
                                set_window_overlay_behavior(hwnd, Some(ov_inner));
                            }
                            cx.new(|cx| OverflowView::new(ws_view, cx))
                        })
                    });
                    task.await.ok().map(Into::into)
                }
                OpenFlyout::StartMenu => {
                    let task = cx.update(|cx| {
                        set_next_popup_overlay(Some(ov));
                        cx.open_window(opts, move |window, cx| {
                            if let Some(hwnd) = window_hwnd(window) {
                                hwnd_cap.set(hwnd);
                                set_pre_scene_hook(hwnd, Some(glass_hook.make_hook()));
                                set_window_overlay_behavior(hwnd, Some(ov_inner));
                            }
                            cx.new(|cx| StartMenuView::new(ws_view, cx))
                        })
                    });
                    task.await.ok().map(Into::into)
                }
                OpenFlyout::QuickControl => {
                    let task = cx.update(|cx| {
                        set_next_popup_overlay(Some(ov));
                        cx.open_window(opts, move |window, cx| {
                            if let Some(hwnd) = window_hwnd(window) {
                                hwnd_cap.set(hwnd);
                                set_pre_scene_hook(hwnd, Some(glass_hook.make_hook()));
                                set_window_overlay_behavior(hwnd, Some(ov_inner));
                            }
                            cx.new(|cx| QuickView::new(ws_view, cx))
                        })
                    });
                    task.await.ok().map(Into::into)
                }
                OpenFlyout::NotifyCalendar => {
                    let task = cx.update(|cx| {
                        set_next_popup_overlay(Some(ov));
                        cx.open_window(opts, move |window, cx| {
                            if let Some(hwnd) = window_hwnd(window) {
                                hwnd_cap.set(hwnd);
                                set_pre_scene_hook(hwnd, Some(glass_hook.make_hook()));
                                set_window_overlay_behavior(hwnd, Some(ov_inner));
                            }
                            cx.new(|cx| NotifyCalView::new(ws_view, cx))
                        })
                    });
                    task.await.ok().map(Into::into)
                }
                OpenFlyout::None => return,
            };

            if let Some(handle) = handle_opt {
                let hwnd = hwnd_slot.get();
                let _ = weak_ws.update(cx, |ws, cx| {
                    let mw = ManagedWin {
                        handle,
                        hwnd,
                        glass,
                        rect_px: win_r,
                        plate_rect_px: plate_r,
                        visible: true,
                    };
                    if ws.flyout_open_gen != gen || ws.core.open_flyout != target {
                        mw.destroy(cx);
                    } else {
                        if let Some(old) = ws.flyout_win.replace(mw) {
                            old.destroy(cx);
                        }
                        // If tray icons or page state changed while `open_window` was awaiting,
                        // immediately schedule a deferred relayout so size & glass stay locked 1:1.
                        if ws
                            .compute_flyout_geometry()
                            .is_some_and(|(nr, npr, _, _)| nr != win_r || npr != plate_r)
                        {
                            ws.relayout_active_flyout(cx);
                        }
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    pub fn relayout_active_flyout(&mut self, cx: &mut Context<Self>) {
        let Some((win_r, plate_r, plates, ov)) = self.compute_flyout_geometry() else {
            return;
        };
        let spec = GlassFrameSpec {
            win_origin: (win_r.left, win_r.top),
            plates,
            backdrop: self.core.active_flyout_backdrop(),
        };
        if let Some(ref mut fw) = self.flyout_win {
            let geom_changed = fw.rect_px != win_r || fw.plate_rect_px != plate_r;
            fw.glass.update(spec);
            fw.rect_px = win_r;
            fw.plate_rect_px = plate_r;
            set_window_overlay_behavior(fw.hwnd, Some(ov));
            if geom_changed {
                place_window_px_deferred(fw.handle, fw.hwnd, win_r, true, false, cx);
            }
            fw.refresh(cx);
        }
        cx.notify();
    }

    pub fn close_flyout(&mut self, cx: &mut Context<Self>) {
        self.close_flyout_deferred(false, cx);
    }

    pub fn close_flyout_deferred(&mut self, defer_tray_stop: bool, cx: &mut Context<Self>) {
        self.flyout_open_gen += 1;
        let was_overflow = self.core.open_flyout == OpenFlyout::TrayOverflow;
        self.core.open_flyout = OpenFlyout::None;
        self.core.quick_page = QuickPage::Main;
        self.core.quick_status_msg = None;
        self.core.power_confirm = PowerConfirm::None;
        self.core.flyout_backdrop = None;
        if let Some(w) = self.flyout_win.take() {
            w.destroy(cx);
        }
        if was_overflow {
            if defer_tray_stop {
                cx.spawn(async move |weak_ws, cx| {
                    cx.background_executor().timer(Duration::from_millis(320)).await;
                    let _ = weak_ws.update(cx, |ws, _| {
                        if ws.core.open_flyout != OpenFlyout::TrayOverflow {
                            tray::stop();
                        }
                    });
                })
                .detach();
            } else {
                tray::stop();
            }
        }
        cx.notify();
    }

    // ---- Quick Control Subpages & Async Hardware Scans

    pub fn open_quick_subpage(&mut self, page: QuickPage, cx: &mut Context<Self>) {
        self.core.quick_page = page;
        self.core.quick_status_msg = None;
        match page {
            QuickPage::Wifi => {
                let fresh = self
                    .core
                    .last_wifi_scan_at
                    .is_some_and(|t| t.elapsed() < Duration::from_secs(4));
                if !fresh {
                    self.spawn_quick_wifi_scan(true, cx);
                }
            }
            QuickPage::Bluetooth => {
                let fresh = self
                    .core
                    .last_bt_scan_at
                    .is_some_and(|t| t.elapsed() < Duration::from_secs(4));
                if !fresh {
                    self.spawn_quick_bt_scan(cx);
                }
            }
            QuickPage::Main => {}
        }
        self.relayout_active_flyout(cx);
    }

    pub fn spawn_quick_wifi_scan(&mut self, trigger_scan: bool, cx: &mut Context<Self>) {
        self.core.last_wifi_scan_at = Some(Instant::now());
        if let Ok(mut g) = self.core.quick_wifi_slot.lock() {
            g.0 = true;
        }
        let slot = self.core.quick_wifi_slot.clone();
        let (tx, rx) = async_channel::bounded::<()>(8);

        std::thread::spawn(move || {
            if !trigger_scan {
                let nets = sysctl::scan_wifi_networks(false);
                if let Ok(mut g) = slot.lock() {
                    g.0 = false;
                    g.1 = nets;
                }
                let _ = tx.try_send(());
                return;
            }
            let slot_cb = slot.clone();
            let tx_cb = tx.clone();
            let final_nets = sysctl::scan_wifi_networks_progressive(2200, move |nets| {
                if let Ok(mut g) = slot_cb.lock() {
                    g.1 = nets;
                }
                let _ = tx_cb.try_send(());
            });
            if let Ok(mut g) = slot.lock() {
                g.0 = false;
                if !final_nets.is_empty() {
                    g.1 = final_nets;
                }
            }
            let _ = tx.try_send(());
        });

        cx.spawn(async move |weak_ws, cx| {
            while rx.recv().await.is_ok() {
                let _ = weak_ws.update(cx, |_, cx| cx.notify());
            }
        })
        .detach();
    }

    pub fn spawn_quick_bt_scan(&mut self, cx: &mut Context<Self>) {
        self.core.last_bt_scan_at = Some(Instant::now());
        if let Ok(mut g) = self.core.quick_bt_slot.lock() {
            g.0 = true;
        }
        let slot = self.core.quick_bt_slot.clone();
        let (tx, rx) = async_channel::bounded::<()>(2);

        std::thread::spawn(move || {
            let com = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() };
            let devs = sysctl::list_bluetooth_devices();
            if com {
                unsafe { CoUninitialize() };
            }
            if let Ok(mut g) = slot.lock() {
                g.0 = false;
                g.1 = devs;
            }
            let _ = tx.try_send(());
        });

        cx.spawn(async move |weak_ws, cx| {
            if rx.recv().await.is_ok() {
                let _ = weak_ws.update(cx, |_, cx| cx.notify());
            }
        })
        .detach();
    }

    pub fn toggle_quick_subpage_radio(&mut self, is_wifi: bool, cx: &mut Context<Self>) {
        let (tx, rx) = async_channel::bounded::<()>(2);
        if is_wifi {
            let next = !self.core.sys_state.wifi_on;
            self.core.sys_state.wifi_on = next;
            if let Ok(mut g) = self.core.sys_slot.lock() {
                g.wifi_on = next;
            }
            let slot = self.core.sys_slot.clone();
            let wslot = self.core.quick_wifi_slot.clone();
            std::thread::spawn(move || {
                sysctl::set_radio_on(RadioKind::WiFi, next);
                std::thread::sleep(Duration::from_millis(500));
                sysctl::spawn_full_refresh(slot);
                if next {
                    let nets = sysctl::scan_wifi_networks_wait(1800);
                    if let Ok(mut g) = wslot.lock() {
                        g.0 = false;
                        g.1 = nets;
                    }
                }
                let _ = tx.try_send(());
            });
        } else if self.core.sys_state.bt_available {
            let next = !self.core.sys_state.bt_on;
            self.core.sys_state.bt_on = next;
            if let Ok(mut g) = self.core.sys_slot.lock() {
                g.bt_on = next;
            }
            let slot = self.core.sys_slot.clone();
            let bslot = self.core.quick_bt_slot.clone();
            std::thread::spawn(move || {
                sysctl::set_radio_on(RadioKind::Bluetooth, next);
                std::thread::sleep(Duration::from_millis(450));
                sysctl::spawn_full_refresh(slot);
                if next {
                    let com = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() };
                    let devs = sysctl::list_bluetooth_devices();
                    if com {
                        unsafe { CoUninitialize() };
                    }
                    if let Ok(mut g) = bslot.lock() {
                        g.0 = false;
                        g.1 = devs;
                    }
                }
                let _ = tx.try_send(());
            });
        }
        cx.spawn(async move |weak_ws, cx| {
            if rx.recv().await.is_ok() {
                let _ = weak_ws.update(cx, |_, cx| cx.notify());
            }
        })
        .detach();
        cx.notify();
    }

    pub fn activate_wifi_network(&mut self, net: sysctl::WifiNetwork, cx: &mut Context<Self>) {
        if !net.connected && !net.has_profile {
            self.close_flyout(cx);
            shell::launch("ms-settings:network-wifi");
            return;
        }
        let msg = if net.connected {
            format!("正在断开 {}...", net.ssid)
        } else {
            format!("正在连接 {}...", net.ssid)
        };
        self.core.quick_status_msg = Some((msg, Instant::now()));
        let slot = self.core.sys_slot.clone();
        let wslot = self.core.quick_wifi_slot.clone();
        let (tx, rx) = async_channel::bounded::<()>(2);

        std::thread::spawn(move || {
            if net.connected {
                let _ = sysctl::disconnect_wifi();
                std::thread::sleep(Duration::from_millis(500));
            } else {
                let prof = if net.profile_name.is_empty() {
                    net.ssid
                } else {
                    net.profile_name
                };
                let _ = sysctl::connect_wifi_profile(&prof);
                std::thread::sleep(Duration::from_millis(1200));
            }
            sysctl::spawn_full_refresh(slot);
            let nets = sysctl::scan_wifi_networks(false);
            if let Ok(mut g) = wslot.lock() {
                g.0 = false;
                g.1 = nets;
            }
            let _ = tx.try_send(());
        });

        cx.spawn(async move |weak_ws, cx| {
            if rx.recv().await.is_ok() {
                let _ = weak_ws.update(cx, |ws, cx| {
                    ws.core.quick_status_msg = None;
                    cx.notify();
                });
            }
        })
        .detach();
        cx.notify();
    }

    // ---- Liquid Glass Context Menu (On-demand destroy-on-close)

    pub fn open_context_menu(&mut self, kind: ContextMenuKind, anchor_x_px: i32, cx: &mut Context<Self>) {
        self.close_context_menu(cx);
        self.close_flyout(cx);
        self.hide_tooltip(cx);
        self.close_winlist(cx);

        let actions = build_context_actions(self, &kind);
        let (w_dip, h_dip) = context_menu_size_dip(&actions);
        let dpi = self.core.display.scale;
        let pad = (SHADOW_PAD_DIP * dpi).round() as i32;
        let gap = (FLYOUT_GAP_DIP * dpi).round() as i32;
        let w_px = (w_dip * dpi).round() as i32;
        let h_px = (h_dip * dpi).round() as i32;
        let mon = self.core.display.rect;
        let left = (anchor_x_px - w_px / 2)
            .clamp(mon.left + (8.0 * dpi) as i32, (mon.right - w_px - (8.0 * dpi) as i32).max(mon.left));
        let top = (self.core.geom.dock_rect.top - gap - h_px).max(mon.top + (8.0 * dpi) as i32);
        let plate_r = RECT {
            left,
            top,
            right: left + w_px,
            bottom: top + h_px,
        };
        let win_r = padded_rect(plate_r, pad);
        self.core.capture_flyout_live_backdrop(win_r);
        self.context_menu_kind = Some(kind);

        let plate = PlateParams::styled(
            [pad as f32, pad as f32],
            [w_px as f32, h_px as f32],
            15.0 * dpi,
            dpi,
            self.core.flyout_is_dark(),
            true,
            self.core.cfg.glass,
            [0.0, 0.0],
            0.0,
        );
        let spec = GlassFrameSpec {
            win_origin: (win_r.left, win_r.top),
            plates: vec![plate],
            backdrop: self.core.active_flyout_backdrop(),
        };
        let ov = OverlayBehavior {
            no_activate: true,
            click_through: false,
            hit_rects: vec![hit_rect_for_plate(win_r, plate_r)],
        };

        self.context_open_gen += 1;
        let gen = self.context_open_gen;
        let glass = GlassPassHandle::new(spec);
        let glass_hook = glass.clone();
        let ov_inner = ov.clone();
        let ws_entity = cx.entity();

        cx.spawn(async move |weak_ws, cx| {
            let hwnd_slot = std::rc::Rc::new(std::cell::Cell::new(HWND::default()));
            let hwnd_cap = hwnd_slot.clone();
            let ws_view = ws_entity.clone();
            let task = cx.update(|cx| {
                set_next_popup_overlay(Some(ov));
                cx.open_window(
                    WindowOptions {
                        window_bounds: Some(WindowBounds::Windowed(bounds_from_px(win_r, dpi))),
                        titlebar: None,
                        focus: false,
                        show: true,
                        kind: WindowKind::PopUp,
                        is_movable: false,
                        is_resizable: false,
                        is_minimizable: false,
                        window_background: WindowBackgroundAppearance::Transparent,
                        ..Default::default()
                    },
                    move |window, cx| {
                        if let Some(hwnd) = window_hwnd(window) {
                            hwnd_cap.set(hwnd);
                            set_pre_scene_hook(hwnd, Some(glass_hook.make_hook()));
                            set_window_overlay_behavior(hwnd, Some(ov_inner));
                        }
                        cx.new(|cx| ContextMenuView::new(ws_view, cx))
                    },
                )
            });
            if let Ok(handle) = task.await {
                let hwnd = hwnd_slot.get();
                let _ = weak_ws.update(cx, |ws, cx| {
                    let mw = ManagedWin {
                        handle: handle.into(),
                        hwnd,
                        glass,
                        rect_px: win_r,
                        plate_rect_px: plate_r,
                        visible: true,
                    };
                    if ws.context_open_gen != gen || ws.context_menu_kind.is_none() {
                        mw.destroy(cx);
                    } else {
                        if let Some(old) = ws.context_win.replace(mw) {
                            old.destroy(cx);
                        }
                        cx.notify();
                    }
                });
            }
        })
        .detach();

        self.ensure_outside_click_watcher(cx);
        cx.notify();
    }

    pub fn close_context_menu(&mut self, cx: &mut Context<Self>) {
        self.context_open_gen += 1;
        self.context_menu_kind = None;
        if let Some(w) = self.context_win.take() {
            w.destroy(cx);
        }
    }

    // ---- 4-Tab GPUI Settings Studio (On-demand destroy-on-close, focusable)

    pub fn open_settings_window(&mut self, cx: &mut Context<Self>) {
        if let Some(ref sw) = self.settings_win {
            let handle = sw.handle;
            let hwnd = sw.hwnd;
            let rect = sw.rect_px;
            sw.refresh(cx);
            place_window_px_deferred(handle, hwnd, rect, true, true, cx);
            return;
        }
        let dpi = self.core.display.scale;
        let pad = (SHADOW_PAD_DIP * dpi).round() as i32;
        let w_px = (SETTINGS_W_DIP * dpi).round() as i32;
        let h_px = (SETTINGS_H_DIP * dpi).round() as i32;
        let mon = self.core.display.rect;
        let left = mon.left + ((mon.right - mon.left) - w_px) / 2;
        let top = mon.top + ((mon.bottom - mon.top) - h_px) / 2 - (20.0 * dpi) as i32;
        let plate_r = RECT {
            left,
            top: top.max(mon.top + (16.0 * dpi) as i32),
            right: left + w_px,
            bottom: top.max(mon.top + (16.0 * dpi) as i32) + h_px,
        };
        let win_r = padded_rect(plate_r, pad);
        self.core.capture_settings_live_backdrop(win_r);

        let plate = PlateParams::styled(
            [pad as f32, pad as f32],
            [w_px as f32, h_px as f32],
            20.0 * dpi,
            dpi,
            self.core.settings_is_dark(),
            true,
            self.core.cfg.glass,
            [0.0, 0.0],
            0.0,
        );
        let spec = GlassFrameSpec {
            win_origin: (win_r.left, win_r.top),
            plates: vec![plate],
            backdrop: self.core.active_settings_backdrop(),
        };
        let ov = OverlayBehavior {
            no_activate: false,
            click_through: false,
            hit_rects: vec![hit_rect_for_plate(win_r, plate_r)],
        };

        self.settings_open_gen += 1;
        let gen = self.settings_open_gen;
        let glass = GlassPassHandle::new(spec);
        let glass_hook = glass.clone();
        let ov_inner = ov.clone();
        let ws_entity = cx.entity();

        cx.spawn(async move |weak_ws, cx| {
            let hwnd_slot = std::rc::Rc::new(std::cell::Cell::new(HWND::default()));
            let hwnd_cap = hwnd_slot.clone();
            let ws_view = ws_entity.clone();
            let ws_on_close = ws_entity.clone();
            let task = cx.update(|cx| {
                set_next_popup_overlay(Some(ov));
                cx.open_window(
                    WindowOptions {
                        window_bounds: Some(WindowBounds::Windowed(bounds_from_px(win_r, dpi))),
                        titlebar: None,
                        focus: true,
                        show: true,
                        kind: WindowKind::PopUp,
                        is_movable: false,
                        is_resizable: false,
                        is_minimizable: false,
                        window_background: WindowBackgroundAppearance::Transparent,
                        ..Default::default()
                    },
                    move |window, cx| {
                        if let Some(hwnd) = window_hwnd(window) {
                            hwnd_cap.set(hwnd);
                            set_pre_scene_hook(hwnd, Some(glass_hook.make_hook()));
                            set_window_overlay_behavior(hwnd, Some(ov_inner));
                        }
                        let ws_close_cb = ws_on_close.clone();
                        window.on_window_should_close(cx, move |_, cx| {
                            ws_close_cb.update(cx, |ws, _| {
                                ws.settings_win = None;
                                ws.core.settings_backdrop = None;
                            });
                            true
                        });
                        cx.new(|cx| SettingsView::new(ws_view, cx))
                    },
                )
            });
            if let Ok(handle) = task.await {
                let hwnd = hwnd_slot.get();
                let _ = weak_ws.update(cx, |ws, cx| {
                    let mw = ManagedWin {
                        handle: handle.into(),
                        hwnd,
                        glass,
                        rect_px: win_r,
                        plate_rect_px: plate_r,
                        visible: true,
                    };
                    if ws.settings_open_gen != gen {
                        mw.destroy(cx);
                    } else {
                        if let Some(old) = ws.settings_win.replace(mw) {
                            old.destroy(cx);
                        }
                        place_window_px_deferred(handle.into(), hwnd, win_r, true, true, cx);
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    fn refresh_settings_glass(&mut self, cx: &mut Context<Self>) {
        let Some(ref sw) = self.settings_win else {
            return;
        };
        let dpi = self.core.display.scale;
        let pad = (SHADOW_PAD_DIP * dpi).round() as i32;
        let w_px = sw.plate_rect_px.right - sw.plate_rect_px.left;
        let h_px = sw.plate_rect_px.bottom - sw.plate_rect_px.top;
        let plate = PlateParams::styled(
            [pad as f32, pad as f32],
            [w_px as f32, h_px as f32],
            20.0 * dpi,
            dpi,
            self.core.settings_is_dark(),
            true,
            self.core.cfg.glass,
            [0.0, 0.0],
            0.0,
        );
        sw.glass.update(GlassFrameSpec {
            win_origin: (sw.rect_px.left, sw.rect_px.top),
            plates: vec![plate],
            backdrop: self.core.active_settings_backdrop(),
        });
        sw.refresh(cx);
    }

    pub fn close_settings_window(&mut self, cx: &mut Context<Self>) {
        self.settings_open_gen += 1;
        self.core.settings_backdrop = None;
        if let Some(w) = self.settings_win.take() {
            w.destroy(cx);
        }
        cx.notify();
    }
}
