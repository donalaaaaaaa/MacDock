//! Liquid Glass GPUI right-click context menu for Dock items and Status Capsule
//! (replaces blocking Win32 `TrackPopupMenu` with non-blocking native optical glass).

use gpui::{div, prelude::*, px, Context, Entity, FontWeight, MouseButton, Window};

use crate::config;
use crate::core::{ContextMenuKind, SHADOW_PAD_DIP};
use crate::shell;
use crate::ui::primitives::{fluent_glyph, glass_divider};
use crate::ui::theme::{GlassTheme, FONT_UI};
use crate::ui::WorkspaceState;

#[derive(Clone)]
pub struct ContextAction {
    pub id: u32,
    pub glyph: &'static str,
    pub label: String,
    pub danger: bool,
    pub separator_before: bool,
}

pub const CTX_LAUNCH_NEW: u32 = 101;
pub const CTX_TOGGLE_PIN: u32 = 102;
pub const CTX_CLOSE_WIN: u32 = 103;
pub const CTX_OPEN_SETTINGS: u32 = 200;
pub const CTX_WIN_SETTINGS: u32 = 201;
pub const CTX_REFRESH: u32 = 202;
pub const CTX_RESYNC_TASKBAR: u32 = 203;
pub const CTX_NATIVE_WIN_N: u32 = 204;
pub const CTX_TOGGLE_AUTOSTART: u32 = 205;
pub const CTX_EXIT_RESTORE: u32 = 299;

pub fn build_context_actions(ws: &WorkspaceState, kind: &ContextMenuKind) -> Vec<ContextAction> {
    let auto_lbl = if config::is_autostart_enabled() {
        "开机自动启动 (已开启)".to_string()
    } else {
        "开机自动启动".to_string()
    };
    let mut actions = Vec::new();
    match kind {
        ContextMenuKind::DockItem { item_idx } => {
            if let Some(item) = item_idx.and_then(|i| ws.core.items.get(i)) {
                actions.push(ContextAction {
                    id: CTX_LAUNCH_NEW,
                    glyph: "\u{E710}",
                    label: format!("新建窗口 · {}", item.name),
                    danger: false,
                    separator_before: false,
                });
                actions.push(ContextAction {
                    id: CTX_TOGGLE_PIN,
                    glyph: if item.pinned { "\u{E77A}" } else { "\u{E718}" },
                    label: if item.pinned {
                        "取消固定到 Dock".to_string()
                    } else {
                        "固定到 Dock".to_string()
                    },
                    danger: false,
                    separator_before: false,
                });
                if item.is_running() {
                    actions.push(ContextAction {
                        id: CTX_CLOSE_WIN,
                        glyph: "\u{E711}",
                        label: "关闭当前窗口".to_string(),
                        danger: false,
                        separator_before: false,
                    });
                }
            }
            let sep = !actions.is_empty();
            actions.push(ContextAction {
                id: CTX_OPEN_SETTINGS,
                glyph: "\u{E713}",
                label: "MacDock 偏好设置 / 玻璃调参".to_string(),
                danger: false,
                separator_before: sep,
            });
            actions.push(ContextAction {
                id: CTX_RESYNC_TASKBAR,
                glyph: "\u{E895}",
                label: "重新同步 Win11 任务栏固定项".to_string(),
                danger: false,
                separator_before: false,
            });
            actions.push(ContextAction {
                id: CTX_TOGGLE_AUTOSTART,
                glyph: "\u{E7E8}",
                label: auto_lbl,
                danger: false,
                separator_before: false,
            });
            actions.push(ContextAction {
                id: CTX_EXIT_RESTORE,
                glyph: "\u{E8BB}",
                label: "退出并恢复原生任务栏".to_string(),
                danger: true,
                separator_before: true,
            });
        }
        ContextMenuKind::Tray => {
            actions.push(ContextAction {
                id: CTX_OPEN_SETTINGS,
                glyph: "\u{E713}",
                label: "MacDock 偏好设置 / 玻璃调参".to_string(),
                danger: false,
                separator_before: false,
            });
            actions.push(ContextAction {
                id: CTX_NATIVE_WIN_N,
                glyph: "\u{EA8F}",
                label: "打开原生通知中心 (Win+N)".to_string(),
                danger: false,
                separator_before: false,
            });
            actions.push(ContextAction {
                id: CTX_WIN_SETTINGS,
                glyph: "\u{E770}",
                label: "打开 Windows 设置".to_string(),
                danger: false,
                separator_before: false,
            });
            actions.push(ContextAction {
                id: CTX_RESYNC_TASKBAR,
                glyph: "\u{E895}",
                label: "重新同步 Win11 任务栏固定项".to_string(),
                danger: false,
                separator_before: true,
            });
            actions.push(ContextAction {
                id: CTX_REFRESH,
                glyph: "\u{E72C}",
                label: "刷新壁纸与系统状态".to_string(),
                danger: false,
                separator_before: false,
            });
            actions.push(ContextAction {
                id: CTX_TOGGLE_AUTOSTART,
                glyph: "\u{E7E8}",
                label: auto_lbl,
                danger: false,
                separator_before: false,
            });
            actions.push(ContextAction {
                id: CTX_EXIT_RESTORE,
                glyph: "\u{E8BB}",
                label: "退出并恢复原生任务栏".to_string(),
                danger: true,
                separator_before: true,
            });
        }
    }
    actions
}

pub fn context_menu_size_dip(actions: &[ContextAction]) -> (f32, f32) {
    let seps = actions.iter().filter(|a| a.separator_before).count();
    let w = 236.0;
    let h = 16.0 + actions.len() as f32 * 32.0 + seps as f32 * 9.0;
    (w, h)
}

pub struct ContextMenuView {
    ws: Entity<WorkspaceState>,
}

impl ContextMenuView {
    pub fn new(ws: Entity<WorkspaceState>, cx: &mut Context<Self>) -> Self {
        cx.observe(&ws, |_, _, cx| cx.notify()).detach();
        Self { ws }
    }
}

impl Render for ContextMenuView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let ws = self.ws.read(cx);
        let dark = ws.core.flyout_is_dark();
        let theme = GlassTheme::new(dark);
        let kind = ws
            .context_menu_kind
            .clone()
            .unwrap_or(ContextMenuKind::Tray);
        let actions = build_context_actions(ws, &kind);
        let item_idx = match kind {
            ContextMenuKind::DockItem { item_idx } => item_idx,
            ContextMenuKind::Tray => None,
        };
        let ws_entity = self.ws.clone();

        div()
            .size_full()
            .p(px(SHADOW_PAD_DIP))
            .child(
                div()
                    .w_full()
                    .h_full()
                    .p(px(8.0))
                    .flex()
                    .flex_col()
                    .children(actions.into_iter().map(|act| {
                        let id = act.id;
                        let ws_cb = ws_entity.clone();
                        let fg = if act.danger {
                            if dark {
                                gpui::rgba(0xFF7B7BFF).into()
                            } else {
                                gpui::rgba(0xC62828FF).into()
                            }
                        } else {
                            theme.ink
                        };
                        let hover_bg = if act.danger {
                            theme.danger_bg
                        } else {
                            theme.surface_hover
                        };
                        let hover_fg = if act.danger { theme.danger_text } else { fg };

                        div()
                            .flex()
                            .flex_col()
                            .when(act.separator_before, |d| {
                                d.child(div().py(px(4.0)).child(glass_divider(theme)))
                            })
                            .child(
                                div()
                                    .id(("ctx-act", id as usize))
                                    .w_full()
                                    .h(px(32.0))
                                    .px(px(10.0))
                                    .rounded(px(8.0))
                                    .flex()
                                    .items_center()
                                    .gap(px(9.0))
                                    .cursor_pointer()
                                    .text_color(fg)
                                    .hover(move |s| s.bg(hover_bg).text_color(hover_fg))
                                    .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                        ws_cb.update(cx, |ws, cx| {
                                            ws.close_context_menu(cx);
                                            match id {
                                                CTX_LAUNCH_NEW => {
                                                    if let Some(it) = item_idx.and_then(|i| ws.core.items.get(i)) {
                                                        shell::launch(&it.target);
                                                    }
                                                }
                                                CTX_TOGGLE_PIN => {
                                                    if let Some(i) = item_idx {
                                                        ws.toggle_pin_item(i, cx);
                                                    }
                                                }
                                                CTX_CLOSE_WIN => {
                                                    if let Some(h) = item_idx
                                                        .and_then(|i| ws.core.items.get(i))
                                                        .and_then(|it| it.primary_hwnd())
                                                    {
                                                        shell::close_window(h);
                                                    }
                                                }
                                                CTX_OPEN_SETTINGS => ws.open_settings_window(cx),
                                                CTX_WIN_SETTINGS => shell::launch("ms-settings:"),
                                                CTX_NATIVE_WIN_N => shell::open_native_calendar_notifications(),
                                                CTX_RESYNC_TASKBAR => ws.resync_pinned_from_windows(cx),
                                                CTX_REFRESH => ws.force_refresh_all(cx),
                                                CTX_TOGGLE_AUTOSTART => {
                                                    let _ = config::set_autostart_enabled(!config::is_autostart_enabled());
                                                    cx.notify();
                                                }
                                                CTX_EXIT_RESTORE => ws.shutdown_and_quit(cx),
                                                _ => {}
                                            }
                                        });
                                    })
                                    .child(fluent_glyph(act.glyph, 13.0, fg))
                                    .child(
                                        div()
                                            .font_family(FONT_UI)
                                            .text_size(px(12.5))
                                            .font_weight(FontWeight::MEDIUM)
                                            .child(act.label),
                                    ),
                            )
                    })),
            )
    }
}
