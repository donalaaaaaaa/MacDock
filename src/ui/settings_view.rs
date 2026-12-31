//! Brand-new 4-tab GPUI「MacDock 偏好设置 / 玻璃调参」window (destroy-on-close):
//! 1. Liquid Glass optical live tuning (frost, bevel refraction, opacity, shadow, lens, theme mode)
//! 2. Dock geometry & motion (height, corner radius, icon size, hover scale, fullscreen auto-hide)
//! 3. System & pinned items (autostart, Win11 taskbar resync, reorder/unpin, reset defaults)
//! 4. Diagnostics & emergency recovery (live RAM/WS/handles/DPI/config path, open folder, restore)

use gpui::{div, img, prelude::*, px, Context, Entity, FontWeight, MouseButton, Window};

use crate::config::{self, ThemeMode};
use crate::core::{sample_process_diagnostics, ProcessDiagnostics, SettingsTab, SHADOW_PAD_DIP};
use crate::shell;
use crate::ui::primitives::{
    fluent_glyph, glass_button, glass_divider, glass_section_label, glass_slider, glass_switch,
};
use crate::ui::theme::{GlassTheme, FONT_UI};
use crate::ui::WorkspaceState;

pub const SETTINGS_W_DIP: f32 = 560.0;
pub const SETTINGS_H_DIP: f32 = 452.0;

pub struct SettingsView {
    ws: Entity<WorkspaceState>,
    diag: ProcessDiagnostics,
}

impl SettingsView {
    pub fn new(ws: Entity<WorkspaceState>, cx: &mut Context<Self>) -> Self {
        cx.observe(&ws, |_, _, cx| cx.notify()).detach();
        let disp = ws.read(cx).core.display;
        Self {
            ws,
            diag: sample_process_diagnostics(disp),
        }
    }

    fn render_glass_tab(&self, theme: GlassTheme, cx: &Context<Self>) -> impl IntoElement {
        let glass = self.ws.read(cx).core.cfg.glass;
        let ws1 = self.ws.clone();
        let ws2 = self.ws.clone();
        let ws3 = self.ws.clone();
        let ws4 = self.ws.clone();
        let ws5 = self.ws.clone();
        let ws_t1 = self.ws.clone();
        let ws_t2 = self.ws.clone();
        let ws_t3 = self.ws.clone();

        div()
            .flex()
            .flex_col()
            .gap(px(12.0))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(glass_section_label("玻璃明暗模式", theme))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap(px(6.0))
                            .child(
                                glass_button("st-auto", "自动跟随", glass.theme_mode == ThemeMode::Auto, false, theme)
                                    .h(px(28.0))
                                    .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                        ws_t1.update(cx, |ws, cx| {
                                            ws.core.cfg.glass.theme_mode = ThemeMode::Auto;
                                            ws.apply_live_settings(false, cx);
                                        });
                                    }),
                            )
                            .child(
                                glass_button("st-light", "浅色玻璃", glass.theme_mode == ThemeMode::Light, false, theme)
                                    .h(px(28.0))
                                    .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                        ws_t2.update(cx, |ws, cx| {
                                            ws.core.cfg.glass.theme_mode = ThemeMode::Light;
                                            ws.apply_live_settings(false, cx);
                                        });
                                    }),
                            )
                            .child(
                                glass_button("st-dark", "深色玻璃", glass.theme_mode == ThemeMode::Dark, false, theme)
                                    .h(px(28.0))
                                    .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                        ws_t3.update(cx, |ws, cx| {
                                            ws.core.cfg.glass.theme_mode = ThemeMode::Dark;
                                            ws.apply_live_settings(false, cx);
                                        });
                                    }),
                            ),
                    ),
            )
            .child(glass_divider(theme))
            .child(slider_row(
                "s-frost",
                "内部磨砂雾度",
                format!("{:.0}%", glass.frost_strength * 100.0),
                glass.frost_strength,
                theme,
                move |f, _, cx| {
                    ws1.update(cx, |ws, cx| {
                        ws.core.cfg.glass.frost_strength = f.clamp(0.0, 1.0);
                        ws.apply_live_settings(false, cx);
                    });
                },
            ))
            .child(slider_row(
                "s-bevel",
                "边缘光学折射",
                format!("{:.2}×", glass.bevel_scale),
                (glass.bevel_scale - 0.35) / (1.80 - 0.35),
                theme,
                move |f, _, cx| {
                    ws2.update(cx, |ws, cx| {
                        ws.core.cfg.glass.bevel_scale = 0.35 + f.clamp(0.0, 1.0) * (1.80 - 0.35);
                        ws.apply_live_settings(false, cx);
                    });
                },
            ))
            .child(slider_row(
                "s-alpha",
                "胶囊不透明度",
                format!("{:.0}%", glass.plate_alpha * 100.0),
                (glass.plate_alpha - 0.40) / 0.60,
                theme,
                move |f, _, cx| {
                    ws3.update(cx, |ws, cx| {
                        ws.core.cfg.glass.plate_alpha = 0.40 + f.clamp(0.0, 1.0) * 0.60;
                        ws.apply_live_settings(false, cx);
                    });
                },
            ))
            .child(slider_row(
                "s-shadow",
                "环境投影强度",
                format!("{:.0}%", glass.shadow_alpha * 100.0),
                glass.shadow_alpha / 1.50,
                theme,
                move |f, _, cx| {
                    ws4.update(cx, |ws, cx| {
                        ws.core.cfg.glass.shadow_alpha = f.clamp(0.0, 1.0) * 1.50;
                        ws.apply_live_settings(false, cx);
                    });
                },
            ))
            .child(slider_row(
                "s-lens",
                "光标光学透镜",
                format!("{:.0}%", glass.lens_strength * 100.0),
                glass.lens_strength / 1.50,
                theme,
                move |f, _, cx| {
                    ws5.update(cx, |ws, cx| {
                        ws.core.cfg.glass.lens_strength = f.clamp(0.0, 1.0) * 1.50;
                        ws.apply_live_settings(false, cx);
                    });
                },
            ))
    }

    fn render_dock_tab(&self, theme: GlassTheme, cx: &Context<Self>) -> impl IntoElement {
        let dock = self.ws.read(cx).core.cfg.dock;
        let ws1 = self.ws.clone();
        let ws2 = self.ws.clone();
        let ws3 = self.ws.clone();
        let ws4 = self.ws.clone();
        let ws5 = self.ws.clone();

        div()
            .flex()
            .flex_col()
            .gap(px(12.0))
            .child(slider_row(
                "d-height",
                "Dock 胶囊高度",
                format!("{:.0} dp", dock.plate_height_dip),
                (dock.plate_height_dip - 42.0) / 26.0,
                theme,
                move |f, _, cx| {
                    ws1.update(cx, |ws, cx| {
                        ws.core.cfg.dock.plate_height_dip = (42.0 + f * 26.0).round();
                        ws.apply_live_settings(true, cx);
                    });
                },
            ))
            .child(slider_row(
                "d-radius",
                "胶囊圆角半径",
                format!("{:.0} dp", dock.plate_radius_dip),
                (dock.plate_radius_dip - 8.0) / 24.0,
                theme,
                move |f, _, cx| {
                    ws2.update(cx, |ws, cx| {
                        ws.core.cfg.dock.plate_radius_dip = (8.0 + f * 24.0).round();
                        ws.apply_live_settings(true, cx);
                    });
                },
            ))
            .child(slider_row(
                "d-icon",
                "基础图标尺寸",
                format!("{:.0} dp", dock.icon_size_dip),
                (dock.icon_size_dip - 26.0) / 22.0,
                theme,
                move |f, _, cx| {
                    ws3.update(cx, |ws, cx| {
                        ws.core.cfg.dock.icon_size_dip = (26.0 + f * 22.0).round();
                        ws.apply_live_settings(true, cx);
                    });
                },
            ))
            .child(slider_row(
                "d-hover",
                "悬停放大倍率",
                format!("{:.2}×", dock.hover_scale),
                (dock.hover_scale - 1.0) / 0.35,
                theme,
                move |f, _, cx| {
                    ws4.update(cx, |ws, cx| {
                        ws.core.cfg.dock.hover_scale = 1.0 + f * 0.35;
                        ws.apply_live_settings(true, cx);
                    });
                },
            ))
            .child(glass_divider(theme))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .py(px(4.0))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .font_family(FONT_UI)
                                    .text_size(px(13.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(theme.ink)
                                    .child("全屏应用自动隐藏"),
                            )
                            .child(
                                div()
                                    .font_family(FONT_UI)
                                    .text_size(px(11.0))
                                    .text_color(theme.ink_muted)
                                    .child("全屏视频或游戏时自动让位并释放底部 AppBar 工作区"),
                            ),
                    )
                    .child(
                        glass_switch("d-fs-switch", dock.auto_hide_fullscreen, theme).on_mouse_down(
                            MouseButton::Left,
                            move |_, _, cx| {
                                ws5.update(cx, |ws, cx| {
                                    ws.core.cfg.dock.auto_hide_fullscreen = !ws.core.cfg.dock.auto_hide_fullscreen;
                                    ws.apply_live_settings(true, cx);
                                });
                            },
                        ),
                    ),
            )
    }

    fn render_system_tab(&self, theme: GlassTheme, cx: &Context<Self>) -> impl IntoElement {
        let ws = self.ws.read(cx);
        let auto_on = config::is_autostart_enabled();
        let pinned_items: Vec<_> = ws
            .core
            .items
            .iter()
            .enumerate()
            .filter(|(_, it)| it.pinned)
            .map(|(idx, it)| (idx, it.name.clone(), it.icon_img.clone()))
            .collect();
        let pinned_len = pinned_items.len();

        let ws_auto = self.ws.clone();
        let ws_sync = self.ws.clone();
        let ws_reset = self.ws.clone();
        let ws_pin = self.ws.clone();

        div()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .flex_1()
            .min_h_0()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .font_family(FONT_UI)
                            .text_size(px(13.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(theme.ink)
                            .child("开机自动启动 MacDock"),
                    )
                    .child(
                        glass_switch("sys-auto", auto_on, theme).on_mouse_down(
                            MouseButton::Left,
                            move |_, _, cx| {
                                let _ = config::set_autostart_enabled(!config::is_autostart_enabled());
                                ws_auto.update(cx, |_, cx| cx.notify());
                            },
                        ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap(px(8.0))
                    .child(
                        glass_button("sys-resync", "重新同步 Win11 任务栏固定项", false, false, theme)
                            .flex_1()
                            .h(px(32.0))
                            .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                ws_sync.update(cx, |ws, cx| ws.resync_pinned_from_windows(cx));
                            }),
                    )
                    .child(
                        glass_button("sys-reset", "恢复默认外观参数", false, false, theme)
                            .h(px(32.0))
                            .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                ws_reset.update(cx, |ws, cx| {
                                    ws.core.cfg.reset_appearance_defaults();
                                    ws.apply_live_settings(true, cx);
                                });
                            }),
                    ),
            )
            .child(glass_divider(theme))
            .child(glass_section_label(format!("已固定应用 ({pinned_len}) · 支持直接拖入 .exe/.lnk 到 Dock"), theme))
            .child(
                div()
                    .id("sys-pin-list")
                    .flex_1()
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap(px(5.0))
                    .children(pinned_items.into_iter().enumerate().map(|(pos, (idx, name, icon))| {
                        let ws_up = ws_pin.clone();
                        let ws_dn = ws_pin.clone();
                        let ws_unpin = ws_pin.clone();
                        div()
                            .id(("pin-row", idx))
                            .w_full()
                            .h(px(34.0))
                            .px(px(10.0))
                            .rounded(px(9.0))
                            .bg(theme.surface_card)
                            .border_1()
                            .border_color(theme.border_subtle)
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
                                    .min_w_0()
                                    .when_some(icon, |d, image| d.child(img(image).size(px(18.0))))
                                    .child(
                                        div()
                                            .font_family(FONT_UI)
                                            .text_size(px(12.5))
                                            .text_color(theme.ink)
                                            .truncate()
                                            .child(name),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .gap(px(4.0))
                                    .when(pos > 0, |d| {
                                        d.child(
                                            glass_button(("pin-up", idx), "↑", false, false, theme)
                                                .size(px(24.0))
                                                .p(px(0.0))
                                                .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                                    ws_up.update(cx, |ws, cx| {
                                                        crate::core::reorder_vec(&mut ws.core.items, idx, idx - 1);
                                                        ws.core.persist_pinned_order();
                                                        cx.notify();
                                                    });
                                                }),
                                        )
                                    })
                                    .when(pos + 1 < pinned_len, |d| {
                                        d.child(
                                            glass_button(("pin-dn", idx), "↓", false, false, theme)
                                                .size(px(24.0))
                                                .p(px(0.0))
                                                .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                                    ws_dn.update(cx, |ws, cx| {
                                                        crate::core::reorder_vec(&mut ws.core.items, idx, idx + 1);
                                                        ws.core.persist_pinned_order();
                                                        cx.notify();
                                                    });
                                                }),
                                        )
                                    })
                                    .child(
                                        glass_button(("pin-del", idx), "移除", false, false, theme)
                                            .h(px(24.0))
                                            .px(px(8.0))
                                            .text_size(px(11.0))
                                            .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                                ws_unpin.update(cx, |ws, cx| ws.toggle_pin_item(idx, cx));
                                            }),
                                    ),
                            )
                    })),
            )
    }

    fn render_diag_tab(&self, theme: GlassTheme, cx: &Context<Self>) -> impl IntoElement {
        let diag = &self.diag;
        let ws_refresh = self.ws.clone();
        let ws_exit = self.ws.clone();

        div()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .child(
                div()
                    .p(px(12.0))
                    .rounded(px(12.0))
                    .bg(theme.surface_card)
                    .border_1()
                    .border_color(theme.border_subtle)
                    .flex()
                    .flex_col()
                    .gap(px(7.0))
                    .child(kv_row("渲染引擎", "GPUI 0.3.0 + Pass-0 D3D11 glass.hlsl (同 SwapChain)", theme))
                    .child(kv_row("显示器规格", &diag.display_desc, theme))
                    .child(kv_row(
                        "实时内存占用",
                        &format!("私有提交 {:.1} MB · 总工作集 {:.1} MB", diag.private_ws_mb, diag.working_set_mb),
                        theme,
                    ))
                    .child(kv_row("系统句柄数", &format!("{} Handles", diag.handles), theme))
                    .child(kv_row(
                        "配置存储模式",
                        if diag.portable_mode { "便携模式 (portable)" } else { "标准模式 (%APPDATA%)" },
                        theme,
                    ))
                    .child(kv_row("配置文件路径", &diag.config_path, theme)),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap(px(8.0))
                    .child(
                        glass_button("diag-sample", "刷新资源采样", false, false, theme)
                            .flex_1()
                            .h(px(32.0))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, _, cx| {
                                    let disp = this.ws.read(cx).core.display;
                                    this.diag = sample_process_diagnostics(disp);
                                    cx.notify();
                                }),
                            ),
                    )
                    .child(
                        glass_button("diag-dir", "打开配置目录", false, false, theme)
                            .flex_1()
                            .h(px(32.0))
                            .on_mouse_down(MouseButton::Left, |_, _, _| {
                                if let Some(dir) = config::data_dir() {
                                    shell::launch(&dir.to_string_lossy());
                                }
                            }),
                    )
                    .child(
                        glass_button("diag-wall", "刷新壁纸与状态", false, false, theme)
                            .flex_1()
                            .h(px(32.0))
                            .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                ws_refresh.update(cx, |ws, cx| ws.force_refresh_all(cx));
                            }),
                    ),
            )
            .child(glass_divider(theme))
            .child(
                div()
                    .p(px(12.0))
                    .rounded(px(12.0))
                    .bg(theme.surface_card)
                    .border_1()
                    .border_color(theme.border_subtle)
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(12.0))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .child(
                                div()
                                    .font_family(FONT_UI)
                                    .text_size(px(13.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.ink)
                                    .child("安全兜底恢复"),
                            )
                            .child(
                                div()
                                    .font_family(FONT_UI)
                                    .text_size(px(11.0))
                                    .text_color(theme.ink_muted)
                                    .child("随时可按 Ctrl + Alt + Shift + Q 或运行 --restore 无损还原原生任务栏"),
                            ),
                    )
                    .child(
                        glass_button("diag-restore", "退出并恢复任务栏", false, true, theme)
                            .h(px(32.0))
                            .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                ws_exit.update(cx, |ws, cx| ws.shutdown_and_quit(cx));
                            }),
                    ),
            )
    }
}

impl Render for SettingsView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let ws = self.ws.read(cx);
        let theme = GlassTheme::new(ws.core.settings_is_dark());
        let active_tab = ws.core.settings_tab;
        let ws_close = self.ws.clone();
        let ws_tab = self.ws.clone();

        let tabs = [
            (SettingsTab::Glass, "\u{E790}", "液态玻璃"),
            (SettingsTab::Dock, "\u{E737}", "Dock 布局"),
            (SettingsTab::System, "\u{E713}", "系统与固定项"),
            (SettingsTab::Diagnostics, "\u{E9D9}", "诊断与恢复"),
        ];

        div()
            .size_full()
            .p(px(SHADOW_PAD_DIP))
            .child(
                div()
                    .w(px(SETTINGS_W_DIP))
                    .h(px(SETTINGS_H_DIP))
                    .p(px(16.0))
                    .flex()
                    .flex_col()
                    .gap(px(12.0))
                    // Title bar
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
                                    .child(fluent_glyph("\u{E713}", 16.0, theme.accent))
                                    .child(
                                        div()
                                            .font_family(FONT_UI)
                                            .text_size(px(15.0))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(theme.ink)
                                            .child("MacDock 偏好设置 · 实时光学玻璃调参"),
                                    ),
                            )
                            .child(
                                div()
                                    .id("settings-close")
                                    .size(px(28.0))
                                    .rounded(px(8.0))
                                    .bg(theme.surface_card)
                                    .hover(move |s| s.bg(theme.danger_bg).text_color(theme.danger_text))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .cursor_pointer()
                                    .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                        ws_close.update(cx, |ws, cx| ws.close_settings_window(cx));
                                    })
                                    .child(fluent_glyph("\u{E711}", 11.0, theme.ink)),
                            ),
                    )
                    // 4-tab segmented pill bar
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .gap(px(6.0))
                            .p(px(4.0))
                            .rounded(px(12.0))
                            .bg(theme.surface_card)
                            .border_1()
                            .border_color(theme.border_subtle)
                            .children(tabs.into_iter().enumerate().map(|(i, (tab, glyph, label))| {
                                let selected = active_tab == tab;
                                let ws_t = ws_tab.clone();
                                let fg = if selected { theme.accent_text } else { theme.ink };
                                div()
                                    .id(("st-tab", i))
                                    .flex_1()
                                    .h(px(30.0))
                                    .rounded(px(9.0))
                                    .bg(if selected {
                                        theme.accent
                                    } else {
                                        gpui::transparent_black()
                                    })
                                    .hover(move |s| {
                                        s.bg(if selected {
                                            theme.accent_hover
                                        } else {
                                            theme.surface_hover
                                        })
                                    })
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .justify_center()
                                    .gap(px(6.0))
                                    .cursor_pointer()
                                    .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                        ws_t.update(cx, |ws, cx| {
                                            ws.core.settings_tab = tab;
                                            cx.notify();
                                        });
                                    })
                                    .child(fluent_glyph(glyph, 12.5, fg))
                                    .child(
                                        div()
                                            .font_family(FONT_UI)
                                            .text_size(px(12.0))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(fg)
                                            .child(label),
                                    )
                            })),
                    )
                    // Active tab content
                    .child(
                        div()
                            .flex_1()
                            .min_h_0()
                            .flex()
                            .flex_col()
                            .child(match active_tab {
                                SettingsTab::Glass => self.render_glass_tab(theme, cx).into_any_element(),
                                SettingsTab::Dock => self.render_dock_tab(theme, cx).into_any_element(),
                                SettingsTab::System => self.render_system_tab(theme, cx).into_any_element(),
                                SettingsTab::Diagnostics => self.render_diag_tab(theme, cx).into_any_element(),
                            }),
                    ),
            )
    }
}

fn slider_row(
    id: &'static str,
    label: &'static str,
    val_text: String,
    frac: f32,
    theme: GlassTheme,
    on_change: impl Fn(f32, &mut Window, &mut gpui::App) + 'static,
) -> impl IntoElement {
    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(12.0))
        .child(
            div()
                .w(px(116.0))
                .font_family(FONT_UI)
                .text_size(px(12.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.ink)
                .child(label),
        )
        .child(glass_slider(id, frac, 310.0, theme, on_change))
        .child(
            div()
                .w(px(58.0))
                .font_family(FONT_UI)
                .text_size(px(12.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.ink_muted)
                .flex()
                .justify_end()
                .child(val_text),
        )
}

fn kv_row(k: &'static str, v: &str, theme: GlassTheme) -> impl IntoElement {
    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(12.0))
        .child(
            div()
                .font_family(FONT_UI)
                .text_size(px(12.0))
                .text_color(theme.ink_muted)
                .child(k),
        )
        .child(
            div()
                .font_family(FONT_UI)
                .text_size(px(12.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(theme.ink)
                .truncate()
                .child(v.to_string()),
        )
}
