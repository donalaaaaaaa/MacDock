//! Start Right-Click / `Win+X` compact 2×4 Liquid Glass System Tools & Power card.

use std::time::Instant;

use gpui::{div, prelude::*, px, Context, Entity, FontWeight, MouseButton, Window};

use crate::core::{PowerConfirm, SHADOW_PAD_DIP, START_MENU_ROWS};
use crate::shell;
use crate::ui::primitives::{fluent_glyph, glass_button, glass_divider};
use crate::ui::theme::{GlassTheme, FONT_UI};
use crate::ui::WorkspaceState;

pub const START_MENU_W_DIP: f32 = 286.0;
pub const START_MENU_H_DIP: f32 = 278.0;

pub struct StartMenuView {
    ws: Entity<WorkspaceState>,
}

impl StartMenuView {
    pub fn new(ws: Entity<WorkspaceState>, cx: &mut Context<Self>) -> Self {
        cx.observe(&ws, |_, _, cx| cx.notify()).detach();
        Self { ws }
    }
}

impl Render for StartMenuView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let ws = self.ws.read(cx);
        let dark = ws.core.flyout_is_dark();
        let theme = GlassTheme::new(dark);
        let power_confirm = ws.core.power_confirm;
        let ws_entity = self.ws.clone();

        div()
            .size_full()
            .p(px(SHADOW_PAD_DIP))
            .child(
                div()
                    .w(px(START_MENU_W_DIP))
                    .h(px(START_MENU_H_DIP))
                    .p(px(12.0))
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    // 2x4 System Tools grid
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(6.0))
                            .children(START_MENU_ROWS.chunks(2).enumerate().map(|(r, pair)| {
                                div()
                                    .id(("sm-row", r))
                                    .flex()
                                    .flex_row()
                                    .gap(px(6.0))
                                    .children(pair.iter().map(|&(glyph, label, id)| {
                                        let ws_cb = ws_entity.clone();
                                        div()
                                            .id(("sm-tool", id as usize))
                                            .flex_1()
                                            .h(px(34.0))
                                            .px(px(10.0))
                                            .rounded(px(10.0))
                                            .bg(theme.surface_card)
                                            .border_1()
                                            .border_color(theme.border_subtle)
                                            .hover(move |s| s.bg(theme.surface_hover))
                                            .flex()
                                            .items_center()
                                            .gap(px(8.0))
                                            .cursor_pointer()
                                            .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                                ws_cb.update(cx, |ws, cx| ws.close_flyout(cx));
                                                match id {
                                                    0 => shell::launch("wt.exe"),
                                                    1 => shell::launch_elevated("wt.exe"),
                                                    2 => shell::launch("taskmgr.exe"),
                                                    3 => shell::launch("ms-settings:"),
                                                    4 => shell::launch("explorer.exe"),
                                                    5 => shell::launch("devmgmt.msc"),
                                                    6 => shell::launch("diskmgmt.msc"),
                                                    7 => shell::open_run_dialog(),
                                                    _ => {}
                                                }
                                            })
                                            .child(fluent_glyph(glyph, 13.5, theme.ink))
                                            .child(
                                                div()
                                                    .font_family(FONT_UI)
                                                    .text_size(px(12.0))
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(theme.ink)
                                                    .truncate()
                                                    .child(label),
                                            )
                                    }))
                            })),
                    )
                    .child(glass_divider(theme))
                    // Power row: Lock, Sleep, Restart (2-click), Shutdown (2-click)
                    .child({
                        let ws_lock = ws_entity.clone();
                        let ws_sleep = ws_entity.clone();
                        let ws_restart = ws_entity.clone();
                        let ws_shut = ws_entity.clone();
                        let rst_confirm = power_confirm == PowerConfirm::Restart;
                        let sht_confirm = power_confirm == PowerConfirm::Shutdown;
                        div()
                            .flex()
                            .flex_row()
                            .gap(px(6.0))
                            .child(
                                glass_button("sm-lock", "锁定", false, false, theme)
                                    .flex_1()
                                    .h(px(32.0))
                                    .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                        ws_lock.update(cx, |ws, cx| ws.close_flyout(cx));
                                        shell::lock_workstation();
                                    }),
                            )
                            .child(
                                glass_button("sm-sleep", "睡眠", false, false, theme)
                                    .flex_1()
                                    .h(px(32.0))
                                    .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                        ws_sleep.update(cx, |ws, cx| ws.close_flyout(cx));
                                        shell::sleep_pc();
                                    }),
                            )
                            .child(
                                glass_button(
                                    "sm-restart",
                                    if rst_confirm { "确认重启" } else { "重启" },
                                    false,
                                    rst_confirm,
                                    theme,
                                )
                                .flex_1()
                                .h(px(32.0))
                                .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                    ws_restart.update(cx, |ws, cx| {
                                        if ws.core.power_confirm == PowerConfirm::Restart {
                                            ws.close_flyout(cx);
                                            shell::restart_pc();
                                        } else {
                                            ws.core.power_confirm = PowerConfirm::Restart;
                                            ws.core.power_confirm_at = Instant::now();
                                            cx.notify();
                                        }
                                    });
                                }),
                            )
                            .child(
                                glass_button(
                                    "sm-shutdown",
                                    if sht_confirm { "确认关机" } else { "关机" },
                                    false,
                                    sht_confirm,
                                    theme,
                                )
                                .flex_1()
                                .h(px(32.0))
                                .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                    ws_shut.update(cx, |ws, cx| {
                                        if ws.core.power_confirm == PowerConfirm::Shutdown {
                                            ws.close_flyout(cx);
                                            shell::shutdown_pc();
                                        } else {
                                            ws.core.power_confirm = PowerConfirm::Shutdown;
                                            ws.core.power_confirm_at = Instant::now();
                                            cx.notify();
                                        }
                                    });
                                }),
                            )
                    })
                    .child(glass_divider(theme))
                    // Footer row: MacDock Settings | Resync | Exit & Restore
                    .child({
                        let ws_cfg = ws_entity.clone();
                        let ws_sync = ws_entity.clone();
                        let ws_exit = ws_entity.clone();
                        div()
                            .flex()
                            .flex_row()
                            .gap(px(6.0))
                            .child(
                                glass_button("sm-prefs", "偏好设置", false, false, theme)
                                    .flex_1()
                                    .h(px(32.0))
                                    .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                        ws_cfg.update(cx, |ws, cx| {
                                            ws.close_flyout(cx);
                                            ws.open_settings_window(cx);
                                        });
                                    }),
                            )
                            .child(
                                glass_button("sm-sync", "同步任务栏", false, false, theme)
                                    .flex_1()
                                    .h(px(32.0))
                                    .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                        ws_sync.update(cx, |ws, cx| {
                                            ws.close_flyout(cx);
                                            ws.resync_pinned_from_windows(cx);
                                        });
                                    }),
                            )
                            .child(
                                glass_button("sm-exit", "退出并恢复", false, true, theme)
                                    .flex_1()
                                    .h(px(32.0))
                                    .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                        ws_exit.update(cx, |ws, cx| ws.shutdown_and_quit(cx));
                                    }),
                            )
                    }),
            )
    }
}
