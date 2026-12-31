//! Quick Control Liquid Glass flyout (`Win+A`):
//! - Main page: Wi-Fi & Bluetooth split tiles, Power Saver, Dark Mode, Brightness & Volume
//!   3-layer Fluent sliders, vivid battery status capsule, and Settings Studio button.
//! - Wi-Fi subpage: progressive high-speed network scan & one-click connect/disconnect.
//! - Bluetooth subpage: paired Classic + BLE devices with live Windows PnP battery %.

use std::time::{Duration, Instant};

use gpui::{div, img, prelude::*, px, Context, Entity, FontWeight, MouseButton, Window};
use windows::Devices::Radios::RadioKind;

use crate::core::{QuickPage, SHADOW_PAD_DIP};
use crate::{draw, shell, sysctl};
use crate::ui::primitives::{fluent_glyph, glass_button, glass_divider, glass_slider, glass_switch};
use crate::ui::theme::{pixmap_to_render_image, GlassTheme, FONT_UI};
use crate::ui::WorkspaceState;

pub const QUICK_W_DIP: f32 = 342.0;
pub const QUICK_MAIN_H_DIP: f32 = 304.0;
pub const QUICK_SUB_H_DIP: f32 = 334.0;

pub struct QuickView {
    ws: Entity<WorkspaceState>,
}

impl QuickView {
    pub fn new(ws: Entity<WorkspaceState>, cx: &mut Context<Self>) -> Self {
        cx.observe(&ws, |_, _, cx| cx.notify()).detach();
        Self { ws }
    }

    fn render_main(&self, theme: GlassTheme, cx: &Context<Self>) -> impl IntoElement {
        let ws = self.ws.read(cx);
        let sys = ws.core.sys_state.clone();
        let dpi = ws.core.display.scale;
        let ws_entity = self.ws.clone();

        let wifi_sub = if !sys.wifi_on {
            "已关闭".to_string()
        } else if sys.wifi_connected && !sys.wifi_name.is_empty() {
            sys.wifi_name.clone()
        } else {
            "未连接".to_string()
        };
        let bt_sub = if !sys.bt_available {
            "不可用".to_string()
        } else if sys.bt_on {
            "已开启".to_string()
        } else {
            "已关闭".to_string()
        };

        let bright_frac = sys.brightness.unwrap_or(70) as f32 / 100.0;
        let vol_frac = if sys.muted { 0.0 } else { sys.volume };
        let vol_glyph = if sys.muted || sys.volume <= 0.01 {
            "\u{E74F}"
        } else {
            "\u{E767}"
        };

        let bat_pct = sys.battery_pct;
        let bat_img = bat_pct.map(|pct| {
            let w = (24.0 * dpi).round().max(20.0) as u32;
            let h = (14.0 * dpi).round().max(11.0) as u32;
            let ink_rgb = if theme.dark { [245, 248, 255] } else { [16, 20, 32] };
            pixmap_to_render_image(&draw::battery_icon(w, h, pct, sys.charging, ink_rgb))
        });

        let ws_wifi = ws_entity.clone();
        let ws_wifi_sub = ws_entity.clone();
        let ws_bt = ws_entity.clone();
        let ws_bt_sub = ws_entity.clone();
        let ws_pwr = ws_entity.clone();
        let ws_dark = ws_entity.clone();
        let ws_bright = ws_entity.clone();
        let ws_mute = ws_entity.clone();
        let ws_vol = ws_entity.clone();
        let ws_prefs = ws_entity.clone();

        div()
            .w(px(QUICK_W_DIP))
            .h(px(QUICK_MAIN_H_DIP))
            .p(px(14.0))
            .flex()
            .flex_col()
            .justify_between()
            .gap(px(10.0))
            // Row 1: Wi-Fi + Bluetooth split tiles
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap(px(10.0))
                    .child(split_tile(
                        "q-wifi",
                        "\u{E701}",
                        "Wi-Fi",
                        wifi_sub,
                        sys.wifi_on,
                        theme,
                        move |cx| {
                            ws_wifi.update(cx, |ws, cx| {
                                let next = !ws.core.sys_state.wifi_on;
                                ws.core.sys_state.wifi_on = next;
                                if let Ok(mut g) = ws.core.sys_slot.lock() {
                                    g.wifi_on = next;
                                }
                                let slot = ws.core.sys_slot.clone();
                                std::thread::spawn(move || {
                                    sysctl::set_radio_on(RadioKind::WiFi, next);
                                    sysctl::spawn_full_refresh(slot);
                                });
                                cx.notify();
                            });
                        },
                        move |cx| {
                            ws_wifi_sub.update(cx, |ws, cx| ws.open_quick_subpage(QuickPage::Wifi, cx));
                        },
                    ))
                    .child(split_tile(
                        "q-bt",
                        "\u{E702}",
                        "蓝牙",
                        bt_sub,
                        sys.bt_available && sys.bt_on,
                        theme,
                        move |cx| {
                            ws_bt.update(cx, |ws, cx| {
                                if !ws.core.sys_state.bt_available {
                                    return;
                                }
                                let next = !ws.core.sys_state.bt_on;
                                ws.core.sys_state.bt_on = next;
                                if let Ok(mut g) = ws.core.sys_slot.lock() {
                                    g.bt_on = next;
                                }
                                let slot = ws.core.sys_slot.clone();
                                std::thread::spawn(move || {
                                    sysctl::set_radio_on(RadioKind::Bluetooth, next);
                                    sysctl::spawn_full_refresh(slot);
                                });
                                cx.notify();
                            });
                        },
                        move |cx| {
                            ws_bt_sub.update(cx, |ws, cx| ws.open_quick_subpage(QuickPage::Bluetooth, cx));
                        },
                    )),
            )
            // Row 2: Power Saver + Dark/Light Mode
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap(px(10.0))
                    .child(simple_tile(
                        "q-pwr",
                        "\u{EC0A}",
                        "节能模式",
                        if sys.power_saver { "已开启" } else { "平衡" },
                        sys.power_saver,
                        theme,
                        move |cx| {
                            ws_pwr.update(cx, |ws, cx| {
                                let next = !ws.core.sys_state.power_saver;
                                ws.core.sys_state.power_saver = next;
                                if let Ok(mut g) = ws.core.sys_slot.lock() {
                                    g.power_saver = next;
                                }
                                sysctl::set_power_saver(next);
                                cx.notify();
                            });
                        },
                    ))
                    .child(simple_tile(
                        "q-dark",
                        if sys.dark_mode { "\u{E708}" } else { "\u{E706}" },
                        "系统外观",
                        if sys.dark_mode { "深色" } else { "浅色" },
                        sys.dark_mode,
                        theme,
                        move |cx| {
                            ws_dark.update(cx, |ws, cx| {
                                let next = !ws.core.sys_state.dark_mode;
                                ws.core.sys_state.dark_mode = next;
                                if let Ok(mut g) = ws.core.sys_slot.lock() {
                                    g.dark_mode = next;
                                }
                                sysctl::set_dark_mode(next);
                                cx.notify();
                            });
                        },
                    )),
            )
            // Sliders card: Brightness + Volume
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .py(px(6.0))
                    .px(px(8.0))
                    .rounded(px(14.0))
                    .bg(theme.surface_card)
                    .border_1()
                    .border_color(theme.border_subtle)
                    // Brightness row
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(10.0))
                            .child(
                                div()
                                    .size(px(26.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .child(fluent_glyph("\u{E706}", 15.0, theme.ink)),
                            )
                            .child(glass_slider("q-bright-slider", bright_frac, 224.0, theme, move |f, _, cx| {
                                let pct = (f * 100.0).round().clamp(5.0, 100.0) as u8;
                                ws_bright.update(cx, |ws, cx| {
                                    ws.core.sys_state.brightness = Some(pct);
                                    ws.core.bright_user_until = Instant::now() + Duration::from_millis(2500);
                                    if let Ok(mut g) = ws.core.sys_slot.lock() {
                                        g.brightness = Some(pct);
                                    }
                                    sysctl::enqueue_brightness(pct);
                                    cx.notify();
                                });
                            }))
                            .child(
                                div()
                                    .w(px(30.0))
                                    .font_family(FONT_UI)
                                    .text_size(px(11.5))
                                    .text_color(theme.ink_muted)
                                    .flex()
                                    .justify_end()
                                    .child(format!("{}%", sys.brightness.unwrap_or(70))),
                            ),
                    )
                    // Volume row
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(10.0))
                            .child(
                                div()
                                    .id("q-mute-btn")
                                    .size(px(26.0))
                                    .rounded(px(8.0))
                                    .hover(move |s| s.bg(theme.surface_hover))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .cursor_pointer()
                                    .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                        ws_mute.update(cx, |ws, cx| {
                                            let (vol, muted) = sysctl::toggle_mute();
                                            ws.core.sys_state.volume = vol;
                                            ws.core.sys_state.muted = muted;
                                            ws.core.vol_user_until = Instant::now() + Duration::from_millis(700);
                                            if let Ok(mut g) = ws.core.sys_slot.lock() {
                                                g.volume = vol;
                                                g.muted = muted;
                                            }
                                            cx.notify();
                                        });
                                    })
                                    .child(fluent_glyph(vol_glyph, 15.0, theme.ink)),
                            )
                            .child(glass_slider("q-vol-slider", vol_frac, 224.0, theme, move |f, _, cx| {
                                ws_vol.update(cx, |ws, cx| {
                                    let clamped = f.clamp(0.0, 1.0);
                                    sysctl::set_volume(clamped);
                                    ws.core.sys_state.volume = clamped;
                                    ws.core.sys_state.muted = clamped <= 0.005;
                                    ws.core.vol_user_until = Instant::now() + Duration::from_millis(700);
                                    if let Ok(mut g) = ws.core.sys_slot.lock() {
                                        g.volume = clamped;
                                        g.muted = ws.core.sys_state.muted;
                                    }
                                    cx.notify();
                                });
                            }))
                            .child(
                                div()
                                    .w(px(30.0))
                                    .font_family(FONT_UI)
                                    .text_size(px(11.5))
                                    .text_color(theme.ink_muted)
                                    .flex()
                                    .justify_end()
                                    .child(format!("{}%", (vol_frac * 100.0).round() as u32)),
                            ),
                    ),
            )
            // Bottom footer: Battery status + Settings Studio trigger
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .pt(px(2.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .when_some(bat_img, |d, image| {
                                d.child(img(image).w(px(24.0)).h(px(14.0)))
                            })
                            .child(
                                div()
                                    .font_family(FONT_UI)
                                    .text_size(px(12.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.ink)
                                    .child(match bat_pct {
                                        Some(p) if sys.charging => format!("{p}% · 正在充电"),
                                        Some(p) => format!("{p}% · 电池供电"),
                                        None => "交流电源".to_string(),
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .id("q-open-prefs")
                            .px(px(8.0))
                            .h(px(28.0))
                            .rounded(px(9.0))
                            .bg(theme.surface_card)
                            .hover(move |s| s.bg(theme.surface_hover))
                            .flex()
                            .items_center()
                            .gap(px(5.0))
                            .cursor_pointer()
                            .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                ws_prefs.update(cx, |ws, cx| {
                                    ws.close_flyout(cx);
                                    ws.open_settings_window(cx);
                                });
                            })
                            .child(fluent_glyph("\u{E713}", 13.0, theme.ink))
                            .child(
                                div()
                                    .font_family(FONT_UI)
                                    .text_size(px(11.5))
                                    .text_color(theme.ink)
                                    .child("调参"),
                            ),
                    ),
            )
    }

    fn render_subpage(&self, page: QuickPage, theme: GlassTheme, cx: &Context<Self>) -> impl IntoElement {
        let ws = self.ws.read(cx);
        let is_wifi = page == QuickPage::Wifi;
        let title = if is_wifi { "WLAN 网络" } else { "蓝牙设备" };
        let radio_on = if is_wifi {
            ws.core.sys_state.wifi_on
        } else {
            ws.core.sys_state.bt_available && ws.core.sys_state.bt_on
        };
        let dpi = ws.core.display.scale;
        let status_msg = ws.core.quick_status_msg.as_ref().map(|(m, _)| m.clone());
        let (scanning_wifi, wifi_nets) = ws
            .core
            .quick_wifi_slot
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        let (scanning_bt, bt_devs) = ws
            .core
            .quick_bt_slot
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default();
        let scanning = if is_wifi { scanning_wifi } else { scanning_bt };

        let ws_back = self.ws.clone();
        let ws_refresh = self.ws.clone();
        let ws_toggle = self.ws.clone();
        let ws_more = self.ws.clone();
        let ws_item = self.ws.clone();

        div()
            .w(px(QUICK_W_DIP))
            .h(px(QUICK_SUB_H_DIP))
            .p(px(14.0))
            .flex()
            .flex_col()
            .gap(px(10.0))
            // Header
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .id("q-sub-back")
                                    .size(px(28.0))
                                    .rounded(px(9.0))
                                    .bg(theme.surface_card)
                                    .hover(move |s| s.bg(theme.surface_hover))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .cursor_pointer()
                                    .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                        ws_back.update(cx, |ws, cx| ws.open_quick_subpage(QuickPage::Main, cx));
                                    })
                                    .child(fluent_glyph("\u{E72B}", 13.0, theme.ink)),
                            )
                            .child(
                                div()
                                    .font_family(FONT_UI)
                                    .text_size(px(14.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.ink)
                                    .child(title),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .id("q-sub-refresh")
                                    .size(px(28.0))
                                    .rounded(px(9.0))
                                    .bg(theme.surface_card)
                                    .hover(move |s| s.bg(theme.surface_hover))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .cursor_pointer()
                                    .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                        ws_refresh.update(cx, |ws, cx| {
                                            if is_wifi {
                                                ws.spawn_quick_wifi_scan(true, cx);
                                            } else {
                                                ws.spawn_quick_bt_scan(cx);
                                            }
                                        });
                                    })
                                    .child(fluent_glyph("\u{E72C}", 13.0, theme.ink)),
                            )
                            .child(glass_switch("q-sub-switch", radio_on, theme).on_mouse_down(
                                MouseButton::Left,
                                move |_, _, cx| {
                                    ws_toggle.update(cx, |ws, cx| {
                                        ws.toggle_quick_subpage_radio(is_wifi, cx);
                                    });
                                },
                            )),
                    ),
            )
            .child(glass_divider(theme))
            .when_some(status_msg, |d, msg| {
                d.child(
                    div()
                        .font_family(FONT_UI)
                        .text_size(px(11.5))
                        .text_color(theme.accent)
                        .child(msg),
                )
            })
            // Scrollable list
            .child(
                div()
                    .id("q-sub-list")
                    .flex_1()
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap(px(5.0))
                    .when(is_wifi, |d| {
                        d.when(wifi_nets.is_empty(), |d| {
                            d.child(
                                div()
                                    .py(px(24.0))
                                    .flex()
                                    .justify_center()
                                    .font_family(FONT_UI)
                                    .text_size(px(12.5))
                                    .text_color(theme.ink_muted)
                                    .child(if scanning { "正在扫描附近 Wi-Fi..." } else { "未发现可用 Wi-Fi" }),
                            )
                        })
                        .children(wifi_nets.into_iter().enumerate().map(|(i, net)| {
                            let ws_net = ws_item.clone();
                            let net_clone = net.clone();
                            let sig_glyph = if net.signal >= 75 {
                                "\u{E701}"
                            } else if net.signal >= 45 {
                                "\u{E874}"
                            } else {
                                "\u{E872}"
                            };
                            let sub_txt = if net.connected {
                                "已连接 · 点击断开".to_string()
                            } else if net.has_profile {
                                format!("已保存 · 信号 {}%", net.signal)
                            } else {
                                format!("信号 {}% · 系统设置连接", net.signal)
                            };
                            div()
                                .id(("q-wifi-row", i))
                                .w_full()
                                .px(px(10.0))
                                .py(px(8.0))
                                .rounded(px(11.0))
                                .bg(if net.connected {
                                    theme.accent_soft
                                } else {
                                    theme.surface_card
                                })
                                .hover(move |s| s.bg(theme.surface_hover))
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .cursor_pointer()
                                .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                    ws_net.update(cx, |ws, cx| ws.activate_wifi_network(net_clone.clone(), cx));
                                })
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(10.0))
                                        .min_w_0()
                                        .child(fluent_glyph(
                                            sig_glyph,
                                            15.0,
                                            if net.connected { theme.accent } else { theme.ink },
                                        ))
                                        .child(
                                            div()
                                                .flex()
                                                .flex_col()
                                                .min_w_0()
                                                .child(
                                                    div()
                                                        .font_family(FONT_UI)
                                                        .text_size(px(12.5))
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .text_color(theme.ink)
                                                        .truncate()
                                                        .child(net.ssid),
                                                )
                                                .child(
                                                    div()
                                                        .font_family(FONT_UI)
                                                        .text_size(px(11.0))
                                                        .text_color(theme.ink_muted)
                                                        .child(sub_txt),
                                                ),
                                        ),
                                )
                                .when(net.secured, |d| d.child(fluent_glyph("\u{E72E}", 11.5, theme.ink_muted)))
                        }))
                    })
                    .when(!is_wifi, |d| {
                        d.when(bt_devs.is_empty(), |d| {
                            d.child(
                                div()
                                    .py(px(24.0))
                                    .flex()
                                    .justify_center()
                                    .font_family(FONT_UI)
                                    .text_size(px(12.5))
                                    .text_color(theme.ink_muted)
                                    .child(if scanning { "正在读取已配对蓝牙设备..." } else { "未找到已配对蓝牙设备" }),
                            )
                        })
                        .children(bt_devs.into_iter().enumerate().map(|(i, dev)| {
                            let ws_bt_row = ws_item.clone();
                            let cat_glyph = match dev.category {
                                sysctl::BtCategory::Mouse => "\u{E962}",
                                sysctl::BtCategory::Keyboard => "\u{E765}",
                                sysctl::BtCategory::Audio => "\u{E7F6}",
                                sysctl::BtCategory::Phone => "\u{E8EA}",
                                sysctl::BtCategory::Other => "\u{E702}",
                            };
                            let bat_img = dev.battery_pct.map(|pct| {
                                let w = (18.0 * dpi).round().max(16.0) as u32;
                                let h = (11.0 * dpi).round().max(9.0) as u32;
                                pixmap_to_render_image(&draw::bt_battery_icon(w, h, pct, theme.dark))
                            });
                            div()
                                .id(("q-bt-row", i))
                                .w_full()
                                .px(px(10.0))
                                .py(px(8.0))
                                .rounded(px(11.0))
                                .bg(if dev.connected {
                                    theme.accent_soft
                                } else {
                                    theme.surface_card
                                })
                                .hover(move |s| s.bg(theme.surface_hover))
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .cursor_pointer()
                                .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                    ws_bt_row.update(cx, |ws, cx| ws.close_flyout(cx));
                                    shell::launch("ms-settings:bluetooth");
                                })
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(10.0))
                                        .min_w_0()
                                        .child(fluent_glyph(
                                            cat_glyph,
                                            15.0,
                                            if dev.connected { theme.accent } else { theme.ink },
                                        ))
                                        .child(
                                            div()
                                                .flex()
                                                .flex_col()
                                                .min_w_0()
                                                .child(
                                                    div()
                                                        .font_family(FONT_UI)
                                                        .text_size(px(12.5))
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .text_color(theme.ink)
                                                        .truncate()
                                                        .child(dev.name),
                                                )
                                                .child(
                                                    div()
                                                        .font_family(FONT_UI)
                                                        .text_size(px(11.0))
                                                        .text_color(theme.ink_muted)
                                                        .child(if dev.connected { "已连接" } else { "已配对" }),
                                                ),
                                        ),
                                )
                                .when_some(dev.battery_pct, |d, pct| {
                                    d.child(
                                        div()
                                            .flex()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(5.0))
                                            .when_some(bat_img, |d2, image| {
                                                d2.child(img(image).w(px(18.0)).h(px(11.0)))
                                            })
                                            .child(
                                                div()
                                                    .font_family(FONT_UI)
                                                    .text_size(px(11.5))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(theme.ink)
                                                    .child(format!("{pct}%")),
                                            ),
                                    )
                                })
                        }))
                    }),
            )
            // Footer link to Windows Settings
            .child(
                glass_button(
                    "q-sub-more",
                    if is_wifi { "更多 WLAN 设置" } else { "更多蓝牙设置" },
                    false,
                    false,
                    theme,
                )
                .w_full()
                .h(px(30.0))
                .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                    ws_more.update(cx, |ws, cx| ws.close_flyout(cx));
                    shell::launch(if is_wifi {
                        "ms-settings:network-wifi"
                    } else {
                        "ms-settings:bluetooth"
                    });
                }),
            )
    }
}

impl Render for QuickView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let ws = self.ws.read(cx);
        let theme = GlassTheme::new(ws.core.flyout_is_dark());
        let page = ws.core.quick_page;

        div().size_full().p(px(SHADOW_PAD_DIP)).child(match page {
            QuickPage::Main => self.render_main(theme, cx).into_any_element(),
            QuickPage::Wifi | QuickPage::Bluetooth => self.render_subpage(page, theme, cx).into_any_element(),
        })
    }
}

#[allow(clippy::too_many_arguments)]
fn split_tile(
    id: &'static str,
    glyph: &'static str,
    title: &'static str,
    subtitle: String,
    active: bool,
    theme: GlassTheme,
    on_toggle: impl Fn(&mut gpui::App) + 'static,
    on_expand: impl Fn(&mut gpui::App) + 'static,
) -> impl IntoElement {
    let bg = if active { theme.accent } else { theme.surface_card };
    let hover = if active { theme.accent_hover } else { theme.surface_hover };
    let fg = if active { theme.accent_text } else { theme.ink };
    let sub_fg = if active { theme.accent_text } else { theme.ink_muted };

    div()
        .flex_1()
        .h(px(58.0))
        .rounded(px(14.0))
        .bg(bg)
        .border_1()
        .border_color(if active {
            gpui::transparent_black()
        } else {
            theme.border_subtle
        })
        .flex()
        .flex_row()
        .overflow_hidden()
        .child(
            div()
                .id(id)
                .flex_1()
                .h_full()
                .px(px(11.0))
                .hover(move |s| s.bg(hover))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(9.0))
                .cursor_pointer()
                .on_mouse_down(MouseButton::Left, move |_, _, cx| on_toggle(cx))
                .child(fluent_glyph(glyph, 16.0, fg))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .min_w_0()
                        .child(
                            div()
                                .font_family(FONT_UI)
                                .text_size(px(12.5))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(fg)
                                .child(title),
                        )
                        .child(
                            div()
                                .font_family(FONT_UI)
                                .text_size(px(10.5))
                                .text_color(sub_fg)
                                .truncate()
                                .child(subtitle),
                        ),
                ),
        )
        .child(
            div()
                .id((id, 1usize))
                .w(px(30.0))
                .h_full()
                .hover(move |s| s.bg(hover))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .on_mouse_down(MouseButton::Left, move |_, _, cx| on_expand(cx))
                .child(fluent_glyph("\u{E76C}", 11.0, fg)),
        )
}

fn simple_tile(
    id: &'static str,
    glyph: &'static str,
    title: &'static str,
    subtitle: &'static str,
    active: bool,
    theme: GlassTheme,
    on_toggle: impl Fn(&mut gpui::App) + 'static,
) -> impl IntoElement {
    let bg = if active { theme.accent } else { theme.surface_card };
    let hover = if active { theme.accent_hover } else { theme.surface_hover };
    let fg = if active { theme.accent_text } else { theme.ink };
    let sub_fg = if active { theme.accent_text } else { theme.ink_muted };

    div()
        .id(id)
        .flex_1()
        .h(px(54.0))
        .px(px(12.0))
        .rounded(px(14.0))
        .bg(bg)
        .border_1()
        .border_color(if active {
            gpui::transparent_black()
        } else {
            theme.border_subtle
        })
        .hover(move |s| s.bg(hover))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(10.0))
        .cursor_pointer()
        .on_mouse_down(MouseButton::Left, move |_, _, cx| on_toggle(cx))
        .child(fluent_glyph(glyph, 16.0, fg))
        .child(
            div()
                .flex()
                .flex_col()
                .child(
                    div()
                        .font_family(FONT_UI)
                        .text_size(px(12.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(fg)
                        .child(title),
                )
                .child(
                    div()
                        .font_family(FONT_UI)
                        .text_size(px(10.5))
                        .text_color(sub_fg)
                        .child(subtitle),
                ),
        )
}
