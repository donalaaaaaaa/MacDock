//! Bottom Liquid Glass Dock view: Start button, grouped pinned & running app icons,
//! hover magnification + lift + moving optical glass lens, drag-to-reorder,
//! external `.exe`/`.lnk` drop-to-pin, multi-window preview, and tooltip triggers.

use gpui::{
    div, img, prelude::*, px, Context, Entity, ExternalPaths, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, Window,
};

use crate::core::{
    pick_cycle_window, ContextMenuKind, OpenFlyout, HOVER_MAX_LIFT_DIP, SHADOW_PAD_DIP,
};
use crate::shell;
use crate::ui::theme::GlassTheme;
use crate::ui::WorkspaceState;

pub struct DockView {
    ws: Entity<WorkspaceState>,
    hovered_slot: Option<isize>, // -1 = Start, 0..N = item index
    pressed_slot: Option<usize>,
    press_x: f32,
    dragging: bool,
    drag_from: usize,
    drag_target: usize,
}

impl DockView {
    pub fn new(ws: Entity<WorkspaceState>, cx: &mut Context<Self>) -> Self {
        cx.observe(&ws, |_, _, cx| cx.notify()).detach();
        Self {
            ws,
            hovered_slot: None,
            pressed_slot: None,
            press_x: 0.0,
            dragging: false,
            drag_from: 0,
            drag_target: 0,
        }
    }

    fn slot_center_screen_x(&self, slot_idx: isize, cx: &Context<Self>) -> f32 {
        let ws = self.ws.read(cx);
        let g = ws.core.geom;
        let dpi = ws.core.display.scale;
        let idx = (slot_idx + 1).max(0) as f32;
        let cx_dip = g.pad_x_dip + idx * (g.slot_dip + g.gap_dip) + g.slot_dip * 0.5;
        g.dock_rect.left as f32 + cx_dip * dpi
    }
}

impl Render for DockView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let ws = self.ws.read(cx);
        let dark = ws.core.is_dark_glass();
        let theme = GlassTheme::new(dark);
        let geom = ws.core.geom;
        let hover_scale = ws.core.cfg.dock.hover_scale;
        let start_logo = ws.core.start_logo_img.clone();
        let items = ws.core.items.clone();
        let item_count = items.len();
        let plate_w_dip = (geom.dock_rect.right - geom.dock_rect.left) as f32 / ws.core.display.scale;
        let plate_h_dip = geom.plate_h_dip;

        let hovered_slot = self.hovered_slot;
        let dragging = self.dragging;
        let drag_target = self.drag_target;

        let ws_move = self.ws.clone();
        let ws_drop = self.ws.clone();
        let ws_start_l = self.ws.clone();
        let ws_start_r = self.ws.clone();
        let ws_bg_r = self.ws.clone();

        div()
            .id("dock-root")
            .size_full()
            .p(px(SHADOW_PAD_DIP))
            .on_drop::<ExternalPaths>(cx.listener(move |_this, paths: &ExternalPaths, _window, cx| {
                let mut added = false;
                ws_drop.update(cx, |ws, cx| {
                    for p in paths.paths() {
                        let s = p.to_string_lossy().into_owned();
                        let low = s.to_ascii_lowercase();
                        if !(low.ends_with(".exe") || low.ends_with(".lnk")) {
                            continue;
                        }
                        let norm = shell::normalize_shortcut_target(&s);
                        let ident = shell::resolve_target_identity(&norm);
                        let exists = ws
                            .core
                            .cfg
                            .pinned
                            .iter()
                            .any(|t| shell::resolve_target_identity(t).key == ident.key);
                        if !exists {
                            ws.core.cfg.pinned.push(norm);
                            added = true;
                        }
                    }
                    if added {
                        ws.core.cfg.save();
                        ws.core.refresh_dock_items();
                        ws.sync_persistent_windows(cx);
                        cx.notify();
                    }
                });
            }))
            .on_mouse_move(cx.listener(move |this, ev: &MouseMoveEvent, _window, cx| {
                let lx = f32::from(ev.position.x) - SHADOW_PAD_DIP;
                let ly = f32::from(ev.position.y) - SHADOW_PAD_DIP;
                let inside = lx >= 0.0 && lx <= plate_w_dip && ly >= 0.0 && ly <= plate_h_dip;

                // Update moving optical glass lens directly in Pass-0 shader!
                let lens_pt = if inside {
                    Some((f32::from(ev.position.x), f32::from(ev.position.y)))
                } else {
                    None
                };
                ws_move.update(cx, |ws, _| {
                    ws.set_dock_lens(lens_pt);
                });

                // Drag-to-reorder pinned Dock items
                if let Some(from) = this.pressed_slot {
                    if ev.pressed_button == Some(MouseButton::Left) {
                        if !this.dragging && (lx - this.press_x).abs() > 8.0 {
                            this.dragging = true;
                            this.drag_from = from;
                            this.drag_target = from;
                            ws_move.update(cx, |ws, cx| {
                                ws.hide_tooltip(cx);
                                ws.close_winlist(cx);
                            });
                        }
                        if this.dragging && item_count > 0 {
                            let step = (geom.slot_dip + geom.gap_dip).max(1.0);
                            let rel = (lx - geom.pad_x_dip - step) / step;
                            let target = (rel.floor() as isize).clamp(0, item_count as isize - 1) as usize;
                            if target != this.drag_target {
                                this.drag_target = target;
                                cx.notify();
                            }
                        }
                    } else if this.dragging {
                        this.dragging = false;
                        this.pressed_slot = None;
                        cx.notify();
                    }
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _ev: &MouseUpEvent, _window, cx| {
                    if this.dragging {
                        let from = this.drag_from;
                        let to = this.drag_target;
                        this.dragging = false;
                        this.pressed_slot = None;
                        if from != to {
                            this.ws.update(cx, |ws, cx| {
                                crate::core::reorder_vec(&mut ws.core.items, from, to);
                                ws.core.persist_pinned_order();
                                cx.notify();
                            });
                        } else {
                            cx.notify();
                        }
                    } else {
                        this.pressed_slot = None;
                    }
                }),
            )
            .child(
                div()
                    .id("dock-plate")
                    .w(px(plate_w_dip))
                    .h(px(plate_h_dip))
                    .px(px(geom.pad_x_dip))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(geom.gap_dip))
                    .on_mouse_down(MouseButton::Right, move |ev, _, cx| {
                        let screen_x = ws_bg_r.read(cx).core.geom.dock_rect.left
                            + ((f32::from(ev.position.x) - SHADOW_PAD_DIP) * ws_bg_r.read(cx).core.display.scale)
                                .round() as i32;
                        ws_bg_r.update(cx, |ws, cx| {
                            ws.open_context_menu(ContextMenuKind::DockItem { item_idx: None }, screen_x, cx);
                        });
                    })
                    // Start button
                    .child({
                        let is_hov = hovered_slot == Some(-1);
                        let sz = if is_hov {
                            geom.icon_dip * hover_scale.min(1.16)
                        } else {
                            geom.icon_dip
                        };
                        let lift = if is_hov { HOVER_MAX_LIFT_DIP } else { 0.0 };
                        div()
                            .id("dock-start")
                            .w(px(geom.slot_dip))
                            .h(px(plate_h_dip))
                            .flex()
                            .flex_col()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .on_hover(cx.listener(|this, hovered: &bool, _window, cx| {
                                if *hovered {
                                    this.hovered_slot = Some(-1);
                                    let cx_scr = this.slot_center_screen_x(-1, cx);
                                    this.ws.update(cx, |ws, cx| {
                                        ws.close_winlist(cx);
                                        ws.show_tooltip(cx_scr, "开始".to_string(), cx);
                                    });
                                } else if this.hovered_slot == Some(-1) {
                                    this.hovered_slot = None;
                                    this.ws.update(cx, |ws, cx| ws.hide_tooltip(cx));
                                }
                                cx.notify();
                            }))
                            .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                cx.stop_propagation();
                                ws_start_l.update(cx, |ws, cx| {
                                    ws.close_flyout(cx);
                                    ws.hide_tooltip(cx);
                                });
                                shell::open_native_start_menu();
                            })
                            .on_mouse_down(MouseButton::Right, move |_, _, cx| {
                                cx.stop_propagation();
                                ws_start_r.update(cx, |ws, cx| {
                                    ws.hide_tooltip(cx);
                                    ws.toggle_flyout(OpenFlyout::StartMenu, cx);
                                });
                            })
                            .child(
                                div()
                                    .mb(px(lift))
                                    .size(px(sz * 0.82))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(img(start_logo).size(px(sz * 0.82))),
                            )
                    })
                    // App slots
                    .children(items.into_iter().enumerate().map(|(idx, item)| {
                        let is_hov = hovered_slot == Some(idx as isize);
                        let is_drag_slot = dragging && drag_target == idx;
                        let sz = if is_hov && !dragging {
                            geom.icon_dip * hover_scale
                        } else {
                            geom.icon_dip
                        };
                        let lift = if is_hov && !dragging { HOVER_MAX_LIFT_DIP } else { 0.0 };
                        let running = item.is_running();
                        let active = item.is_active();
                        let win_count = item.windows.len();
                        let name = item.name.clone();
                        let target = item.target.clone();
                        let windows_snap = item.windows.clone();
                        let icon_img = item.icon_img.clone();
                        let ws_click = self.ws.clone();
                        let ws_rclick = self.ws.clone();

                        div()
                            .id(("dock-item", idx))
                            .relative()
                            .w(px(geom.slot_dip))
                            .h(px(plate_h_dip))
                            .rounded(px(12.0))
                            .when(is_drag_slot, |d| d.bg(theme.accent_soft))
                            .flex()
                            .flex_col()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .on_hover(cx.listener(move |this, hovered: &bool, _window, cx| {
                                if *hovered && !this.dragging {
                                    this.hovered_slot = Some(idx as isize);
                                    let cx_scr = this.slot_center_screen_x(idx as isize, cx);
                                    if win_count >= 2 {
                                        this.ws.update(cx, |ws, cx| {
                                            ws.hide_tooltip(cx);
                                            ws.open_winlist(idx, cx_scr, cx);
                                        });
                                    } else {
                                        this.ws.update(cx, |ws, cx| {
                                            ws.close_winlist(cx);
                                            ws.show_tooltip(cx_scr, name.clone(), cx);
                                        });
                                    }
                                } else if this.hovered_slot == Some(idx as isize) {
                                    this.hovered_slot = None;
                                    this.ws.update(cx, |ws, cx| ws.hide_tooltip(cx));
                                }
                                cx.notify();
                            }))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, ev: &MouseDownEvent, _window, cx| {
                                    cx.stop_propagation();
                                    this.pressed_slot = Some(idx);
                                    this.press_x = f32::from(ev.position.x) - SHADOW_PAD_DIP;
                                    this.dragging = false;
                                }),
                            )
                            .on_mouse_up(
                                MouseButton::Left,
                                cx.listener(move |this, _ev: &MouseUpEvent, _window, cx| {
                                    if this.dragging {
                                        return;
                                    }
                                    this.pressed_slot = None;
                                    ws_click.update(cx, |ws, cx| {
                                        ws.close_flyout(cx);
                                        ws.close_winlist(cx);
                                        ws.hide_tooltip(cx);
                                    });
                                    if windows_snap.is_empty() {
                                        shell::launch(&target);
                                    } else if windows_snap.len() == 1 {
                                        shell::focus_or_toggle_minimize(windows_snap[0].hwnd);
                                    } else if let Some(next_hwnd) = pick_cycle_window(&windows_snap) {
                                        shell::focus_window_reliable(next_hwnd);
                                    }
                                }),
                            )
                            .on_mouse_down(MouseButton::Right, move |_, _, cx| {
                                cx.stop_propagation();
                                let g = ws_rclick.read(cx).core.geom;
                                let dpi = ws_rclick.read(cx).core.display.scale;
                                let cx_dip = g.pad_x_dip
                                    + (idx as f32 + 1.0) * (g.slot_dip + g.gap_dip)
                                    + g.slot_dip * 0.5;
                                let screen_x = g.dock_rect.left + (cx_dip * dpi).round() as i32;
                                ws_rclick.update(cx, |ws, cx| {
                                    ws.hide_tooltip(cx);
                                    ws.close_winlist(cx);
                                    ws.open_context_menu(ContextMenuKind::DockItem { item_idx: Some(idx) }, screen_x, cx);
                                });
                            })
                            .child(
                                div()
                                    .mb(px(lift))
                                    .size(px(sz))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .when_some(icon_img, |d, image| d.child(img(image).size(px(sz)))),
                            )
                            // Running dot / active pill indicator
                            .when(running, |d| {
                                let dot_w = if active {
                                    14.0
                                } else if win_count >= 2 {
                                    8.0
                                } else {
                                    5.0
                                };
                                d.child(
                                    div()
                                        .absolute()
                                        .bottom(px(3.0))
                                        .w(px(dot_w))
                                        .h(px(3.0))
                                        .rounded(px(1.5))
                                        .bg(if active { theme.accent } else { theme.ink_muted }),
                                )
                            })
                    })),
            )
    }
}
