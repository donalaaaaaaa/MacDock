//! Multi-window hover list popover for grouped Dock applications.

use gpui::{div, prelude::*, px, Context, Entity, FontWeight, MouseButton, Window};

use crate::core::SHADOW_PAD_DIP;
use crate::shell;
use crate::ui::primitives::fluent_glyph;
use crate::ui::theme::{GlassTheme, FONT_UI};
use crate::ui::WorkspaceState;

pub struct WinListView {
    ws: Entity<WorkspaceState>,
}

impl WinListView {
    pub fn new(ws: Entity<WorkspaceState>, cx: &mut Context<Self>) -> Self {
        cx.observe(&ws, |_, _, cx| cx.notify()).detach();
        Self { ws }
    }
}

impl Render for WinListView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let ws = self.ws.read(cx);
        let dark = ws.core.flyout_is_dark();
        let theme = GlassTheme::new(dark);

        let item_idx = ws.winlist_item_idx;
        let (app_name, windows_list) = item_idx
            .and_then(|idx| ws.core.items.get(idx))
            .map(|it| (it.name.clone(), it.windows.clone()))
            .unwrap_or_default();

        let ws_entity = self.ws.clone();

        div()
            .size_full()
            .p(px(SHADOW_PAD_DIP))
            .child(
                div()
                    .w_full()
                    .h_full()
                    .px(px(10.0))
                    .py(px(8.0))
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(
                        div()
                            .font_family(FONT_UI)
                            .px(px(6.0))
                            .pb(px(2.0))
                            .text_size(px(11.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.ink_muted)
                            .child(format!("{app_name} ({})", windows_list.len())),
                    )
                    .children(windows_list.into_iter().enumerate().map(|(row_i, w)| {
                        let hwnd = w.hwnd;
                        let ws_focus = ws_entity.clone();
                        let ws_close = ws_entity.clone();
                        let row_bg = if w.active {
                            theme.accent_soft
                        } else {
                            gpui::transparent_black()
                        };

                        div()
                            .id(("winlist-row", row_i))
                            .w_full()
                            .h(px(30.0))
                            .px(px(8.0))
                            .rounded(px(8.0))
                            .bg(row_bg)
                            .hover(move |s| s.bg(theme.surface_hover))
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(6.0))
                            .cursor_pointer()
                            .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                ws_focus.update(cx, |ws, cx| {
                                    ws.close_winlist(cx);
                                });
                                shell::focus_window_reliable(hwnd);
                            })
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.0))
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .child(
                                        div()
                                            .size(px(5.0))
                                            .rounded(px(2.5))
                                            .bg(if w.active {
                                                theme.accent
                                            } else {
                                                theme.ink_subtle
                                            }),
                                    )
                                    .child(
                                        div()
                                            .font_family(FONT_UI)
                                            .text_size(px(12.5))
                                            .text_color(theme.ink)
                                            .truncate()
                                            .child(w.title),
                                    ),
                            )
                            .child(
                                div()
                                    .id(("winlist-close", row_i))
                                    .size(px(22.0))
                                    .rounded(px(6.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .hover(move |s| s.bg(theme.danger_bg).text_color(theme.danger_text))
                                    .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                        cx.stop_propagation();
                                        shell::close_window(hwnd);
                                        ws_close.update(cx, |ws, cx| {
                                            if let Some(idx) = ws.winlist_item_idx {
                                                if let Some(it) = ws.core.items.get_mut(idx) {
                                                    it.windows.retain(|e| e.hwnd != hwnd);
                                                }
                                            }
                                            ws.refresh_winlist_or_close(cx);
                                        });
                                    })
                                    .child(fluent_glyph("\u{E711}", 10.0, theme.ink_muted)),
                            )
                    })),
            )
    }
}
