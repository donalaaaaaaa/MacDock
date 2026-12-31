//! On-demand hidden system tray overflow flyout (`^` chevron -> `Shell_TrayWnd` proxy).

use std::sync::Arc;
use std::time::Instant;

use gpui::{div, img, prelude::*, px, Context, Entity, MouseButton, RenderImage, Window};
use windows::Win32::Foundation::{POINT, RECT};
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_RBUTTONDOWN, WM_RBUTTONUP,
};

use crate::core::{overflow_grid_metrics, SHADOW_PAD_DIP};
use crate::tray;
use crate::ui::theme::{pixmap_to_render_image, GlassTheme, FONT_UI};
use crate::ui::WorkspaceState;

#[derive(Clone)]
struct OverflowEntry {
    index: usize,
    image: Arc<RenderImage>,
}

pub struct OverflowView {
    ws: Entity<WorkspaceState>,
}

impl OverflowView {
    pub fn new(ws: Entity<WorkspaceState>, cx: &mut Context<Self>) -> Self {
        cx.observe(&ws, |_, _, cx| cx.notify()).detach();
        Self { ws }
    }
}

impl Render for OverflowView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let ws = self.ws.read(cx);
        let dark = ws.core.flyout_is_dark();
        let theme = GlassTheme::new(dark);

        let now = Instant::now();
        let entries: Vec<OverflowEntry> = tray::with_icons(|icons| {
            let Some(icons) = icons else {
                return Vec::new();
            };
            icons
                .iter()
                .enumerate()
                .filter(|(_, ic)| ic.visible(now))
                .filter_map(|(idx, ic)| {
                    let pm = ic.image.as_ref()?;
                    Some(OverflowEntry {
                        index: idx,
                        image: pixmap_to_render_image(pm),
                    })
                })
                .collect()
        });

        let (plate_w_dip, plate_h_dip, cols, _) = overflow_grid_metrics(entries.len());
        let ws_entity = self.ws.clone();

        div()
            .size_full()
            .p(px(SHADOW_PAD_DIP))
            .child(
                div()
                    .w(px(plate_w_dip))
                    .h(px(plate_h_dip))
                    .overflow_hidden()
                    .p(px(8.0))
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .when(entries.is_empty(), |d| {
                        d.child(
                            div()
                                .font_family(FONT_UI)
                                .text_size(px(12.0))
                                .text_color(theme.ink_muted)
                                .child("暂无隐藏图标"),
                        )
                    })
                    .when(!entries.is_empty(), |d| {
                        d.gap(px(4.0))
                            .children(entries.chunks(cols).enumerate().map(|(row_i, chunk)| {
                                div()
                                    .id(("ov-row", row_i))
                                    .flex()
                                    .flex_row()
                                    .gap(px(4.0))
                                    .children(chunk.iter().map(|entry| {
                                        let idx = entry.index;
                                        let image = entry.image.clone();
                                        let ws_l = ws_entity.clone();
                                        let ws_r = ws_entity.clone();
                                        div()
                                            .id(("ov-ic", idx))
                                            .size(px(34.0))
                                            .rounded(px(9.0))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .cursor_pointer()
                                            .hover(move |s| s.bg(theme.surface_hover))
                                            .on_mouse_down(MouseButton::Left, move |ev, _, cx| {
                                                let dbl = ev.click_count >= 2;
                                                tray::with_icons(|icons| {
                                                    if let Some(ic) = icons.and_then(|v| v.get_mut(idx)) {
                                                        update_icon_place_near_cursor(ic);
                                                        if dbl {
                                                            tray::send_mouse(ic, WM_LBUTTONDBLCLK);
                                                        } else {
                                                            tray::send_mouse(ic, WM_LBUTTONDOWN);
                                                            tray::send_mouse(ic, WM_LBUTTONUP);
                                                            tray::send_mouse(ic, tray::NIN_SELECT);
                                                        }
                                                    }
                                                });
                                                ws_l.update(cx, |ws, cx| ws.close_flyout_deferred(true, cx));
                                            })
                                            .on_mouse_down(MouseButton::Right, move |_, _, cx| {
                                                tray::with_icons(|icons| {
                                                    if let Some(ic) = icons.and_then(|v| v.get_mut(idx)) {
                                                        update_icon_place_near_cursor(ic);
                                                        tray::send_mouse(ic, WM_RBUTTONDOWN);
                                                        tray::send_mouse(ic, WM_RBUTTONUP);
                                                    }
                                                });
                                                ws_r.update(cx, |ws, cx| ws.close_flyout_deferred(true, cx));
                                            })
                                            .child(img(image).size(px(20.0)))
                                    }))
                            }))
                    }),
            )
    }
}

fn update_icon_place_near_cursor(ic: &mut tray::TrayIcon) {
    let mut pt = POINT::default();
    if unsafe { GetCursorPos(&mut pt) }.is_ok() {
        ic.place = RECT {
            left: pt.x - 16,
            top: pt.y - 16,
            right: pt.x + 16,
            bottom: pt.y + 16,
        };
    }
}
