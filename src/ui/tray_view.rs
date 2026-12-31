//! Bottom-right anchored Liquid Glass Status Capsule:
//! `^` hidden tray chevron | `中`/`英` live IME | Wi-Fi + Volume + Battery | 2-line HH:MM / YYYY/M/D clock.

use std::sync::Arc;

use gpui::{
    div, img, prelude::*, px, Context, Entity, FontWeight, MouseButton, MouseMoveEvent, RenderImage, ScrollDelta,
    ScrollEvent, Window,
};

use crate::core::{ContextMenuKind, OpenFlyout, SHADOW_PAD_DIP, TRAY_WIDTH_DIP};
use crate::{draw, ime, sysctl};
use crate::ui::primitives::fluent_glyph;
use crate::ui::theme::{pixmap_to_render_image, GlassTheme, FONT_UI};
use crate::ui::WorkspaceState;

pub struct TrayView {
    ws: Entity<WorkspaceState>,
    bat_cache_key: (u8, bool, bool, u32),
    bat_img: Option<Arc<RenderImage>>,
}

impl TrayView {
    pub fn new(ws: Entity<WorkspaceState>, cx: &mut Context<Self>) -> Self {
        cx.observe(&ws, |_, _, cx| cx.notify()).detach();
        Self {
            ws,
            bat_cache_key: (255, false, false, 0),
            bat_img: None,
        }
    }

    fn battery_image(&mut self, pct: u8, charging: bool, dark: bool, dpi: f32) -> Arc<RenderImage> {
        let px_w = (22.0 * dpi).round().max(18.0) as u32;
        let px_h = (13.0 * dpi).round().max(10.0) as u32;
        let key = (pct, charging, dark, px_w);
        if self.bat_cache_key != key || self.bat_img.is_none() {
            let ink_rgb = if dark { [245, 248, 255] } else { [16, 20, 32] };
            let pm = draw::battery_icon(px_w, px_h, pct, charging, ink_rgb);
            self.bat_img = Some(pixmap_to_render_image(&pm));
            self.bat_cache_key = key;
        }
        self.bat_img.clone().unwrap()
    }
}

impl Render for TrayView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (dark, plate_h_dip, dpi, open_flyout, ime_state, sys, clock_time, clock_date) = {
            let ws = self.ws.read(cx);
            (
                ws.core.is_dark_glass(),
                ws.core.geom.plate_h_dip,
                ws.core.display.scale,
                ws.core.open_flyout,
                ws.core.ime_state,
                ws.core.sys_state.clone(),
                ws.core.clock_time.clone(),
                ws.core.clock_date.clone(),
            )
        };
        let ime_label = ime_state.label();
        let theme = GlassTheme::new(dark);

        let wifi_glyph = if !sys.wifi_on {
            "\u{F384}"
        } else if sys.wifi_connected {
            "\u{E701}"
        } else {
            "\u{E871}"
        };
        let vol_glyph = if sys.muted || sys.volume <= 0.01 {
            "\u{E74F}"
        } else if sys.volume < 0.34 {
            "\u{E993}"
        } else if sys.volume < 0.67 {
            "\u{E994}"
        } else {
            "\u{E767}"
        };
        let bat_img = sys
            .battery_pct
            .map(|pct| self.battery_image(pct, sys.charging, dark, dpi));

        let ws_move = self.ws.clone();
        let ws_chev = self.ws.clone();
        let ws_ime = self.ws.clone();
        let ws_quick = self.ws.clone();
        let ws_wheel = self.ws.clone();
        let ws_clock = self.ws.clone();
        let ws_rclick = self.ws.clone();

        div()
            .id("tray-root")
            .size_full()
            .p(px(SHADOW_PAD_DIP))
            .on_mouse_move(move |ev: &MouseMoveEvent, _, cx| {
                let lx = f32::from(ev.position.x) - SHADOW_PAD_DIP;
                let ly = f32::from(ev.position.y) - SHADOW_PAD_DIP;
                let inside = lx >= 0.0 && lx <= TRAY_WIDTH_DIP && ly >= 0.0 && ly <= plate_h_dip;
                let pt = if inside {
                    Some((f32::from(ev.position.x), f32::from(ev.position.y)))
                } else {
                    None
                };
                ws_move.update(cx, |ws, _| ws.set_tray_lens(pt));
            })
            .on_scroll(move |ev: &ScrollEvent, _, cx| {
                let dy = match ev.delta {
                    ScrollDelta::Lines(p) => p.y,
                    ScrollDelta::Pixels(p) => f32::from(p.y) / 24.0,
                };
                if dy.abs() > 0.01 {
                    ws_wheel.update(cx, |ws, cx| {
                        let step = if dy > 0.0 { 0.04 } else { -0.04 };
                        let next = (ws.core.sys_state.volume + step).clamp(0.0, 1.0);
                        sysctl::set_volume(next);
                        ws.core.sys_state.volume = next;
                        ws.core.sys_state.muted = next <= 0.005;
                        ws.core.vol_user_until = std::time::Instant::now() + std::time::Duration::from_millis(700);
                        if let Ok(mut g) = ws.core.sys_slot.lock() {
                            g.volume = next;
                            g.muted = ws.core.sys_state.muted;
                        }
                        cx.notify();
                    });
                }
            })
            .child(
                div()
                    .id("tray-plate")
                    .w(px(TRAY_WIDTH_DIP))
                    .h(px(plate_h_dip))
                    .px(px(6.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(2.0))
                    .on_mouse_down(MouseButton::Right, move |_, _, cx| {
                        let r = ws_rclick.read(cx).core.geom.tray_rect;
                        let screen_x = (r.left + r.right) / 2;
                        ws_rclick.update(cx, |ws, cx| {
                            ws.open_context_menu(ContextMenuKind::Tray, screen_x, cx);
                        });
                    })
                    // Zone 1: Chevron `^` hidden tray overflow
                    .child(
                        div()
                            .id("tray-chevron")
                            .w(px(24.0))
                            .h(px(36.0))
                            .rounded(px(10.0))
                            .when(open_flyout == OpenFlyout::TrayOverflow, |d| d.bg(theme.surface_active))
                            .hover(move |s| s.bg(theme.surface_hover))
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                cx.stop_propagation();
                                ws_chev.update(cx, |ws, cx| ws.toggle_flyout(OpenFlyout::TrayOverflow, cx));
                            })
                            .child(fluent_glyph("\u{E70E}", 11.0, theme.ink)),
                    )
                    // Zone 2: Live IME (`中` / `英`)
                    .child(
                        div()
                            .id("tray-ime")
                            .w(px(26.0))
                            .h(px(36.0))
                            .rounded(px(10.0))
                            .hover(move |s| s.bg(theme.surface_hover))
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .font_family(FONT_UI)
                            .text_size(px(13.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.ink)
                            .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                cx.stop_propagation();
                                ime::toggle(ime_state);
                                ws_ime.update(cx, |ws, cx| {
                                    ws.core.ime_state.is_chinese = !ws.core.ime_state.is_chinese;
                                    cx.notify();
                                });
                            })
                            .child(ime_label),
                    )
                    // Zone 3: Quick Control cluster (Wi-Fi · Volume · Battery)
                    .child(
                        div()
                            .id("tray-quick")
                            .h(px(36.0))
                            .px(px(6.0))
                            .rounded(px(10.0))
                            .when(open_flyout == OpenFlyout::QuickControl, |d| d.bg(theme.surface_active))
                            .hover(move |s| s.bg(theme.surface_hover))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(5.0))
                            .cursor_pointer()
                            .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                cx.stop_propagation();
                                ws_quick.update(cx, |ws, cx| ws.toggle_flyout(OpenFlyout::QuickControl, cx));
                            })
                            .child(fluent_glyph(wifi_glyph, 13.5, theme.ink))
                            .child(fluent_glyph(vol_glyph, 13.5, theme.ink))
                            .when_some(bat_img, |d, image| {
                                d.child(img(image).w(px(21.0)).h(px(12.5)))
                            }),
                    )
                    // Zone 4: 2-line right-aligned clock (`HH:MM` / `YYYY/M/D`)
                    .child(
                        div()
                            .id("tray-clock")
                            .h(px(38.0))
                            .px(px(6.0))
                            .rounded(px(10.0))
                            .when(open_flyout == OpenFlyout::NotifyCalendar, |d| {
                                d.bg(theme.surface_active)
                            })
                            .hover(move |s| s.bg(theme.surface_hover))
                            .flex()
                            .flex_col()
                            .items_end()
                            .justify_center()
                            .cursor_pointer()
                            .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                cx.stop_propagation();
                                ws_clock.update(cx, |ws, cx| ws.toggle_flyout(OpenFlyout::NotifyCalendar, cx));
                            })
                            .child(
                                div()
                                    .font_family(FONT_UI)
                                    .text_size(px(12.5))
                                    .line_height(px(14.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.ink)
                                    .child(clock_time),
                            )
                            .child(
                                div()
                                    .font_family(FONT_UI)
                                    .text_size(px(10.5))
                                    .line_height(px(13.0))
                                    .text_color(theme.ink_muted)
                                    .child(clock_date),
                            ),
                    ),
            )
    }
}
