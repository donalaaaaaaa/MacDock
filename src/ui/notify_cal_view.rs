//! Dual-card Liquid Glass Notification Center (`wpndatabase.db` live Toasts) +
//! 1900–2100 Chinese Lunar Calendar (expandable 6×7 grid) + Focus Session countdown (`Win+N`).

use gpui::{div, img, prelude::*, px, Context, Entity, FontWeight, MouseButton, Window};
use windows::Win32::Foundation::SYSTEMTIME;
use windows::Win32::System::SystemInformation::GetLocalTime;

use crate::core::{notice_launch_target, SHADOW_PAD_DIP};
use crate::{notify_cal, shell};
use crate::ui::primitives::{fluent_glyph, glass_button, glass_divider};
use crate::ui::theme::{GlassTheme, FONT_UI};
use crate::ui::WorkspaceState;

pub const NOTIFY_W_DIP: f32 = 348.0;
pub const NOTIFY_CARD_GAP_DIP: f32 = 10.0;

pub fn notify_card_heights_dip(notice_count: usize, cal_expanded: bool) -> (f32, f32) {
    let top_h = if notice_count == 0 {
        92.0
    } else {
        (54.0 + notice_count.min(3) as f32 * 64.0).clamp(118.0, 250.0)
    };
    let bot_h = if cal_expanded { 338.0 } else { 108.0 };
    (top_h, bot_h)
}

pub struct NotifyCalView {
    ws: Entity<WorkspaceState>,
}

impl NotifyCalView {
    pub fn new(ws: Entity<WorkspaceState>, cx: &mut Context<Self>) -> Self {
        cx.observe(&ws, |_, _, cx| cx.notify()).detach();
        Self { ws }
    }
}

impl Render for NotifyCalView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (dark, notices, dnd, cal_expanded, view_y, view_m, focus, dpi) = {
            let ws = self.ws.read(cx);
            (
                ws.core.flyout_is_dark(),
                ws.core.notices.clone(),
                ws.core.dnd_enabled,
                ws.core.cal_expanded,
                ws.core.cal_view_year,
                ws.core.cal_view_month,
                ws.core.focus_timer.clone(),
                ws.core.display.scale,
            )
        };
        let theme = GlassTheme::new(dark);
        let (top_h, bot_h) = notify_card_heights_dip(notices.len(), cal_expanded);

        let st: SYSTEMTIME = unsafe { GetLocalTime() };
        let (ty, tm, td) = (st.wYear as i32, st.wMonth as u32, st.wDay as u32);
        let today_header = format!("{}月{}日 · {}", tm, td, notify_cal::weekday_zh(st.wDayOfWeek));
        let today_lunar = notify_cal::lunar_label(ty, tm, td);
        let grid = notify_cal::build_month_grid(view_y, view_m, ty, tm, td);
        let (prev_y, prev_m) = if view_m == 1 { (view_y - 1, 12) } else { (view_y, view_m - 1) };
        let (next_y, next_m) = if view_m == 12 { (view_y + 1, 1) } else { (view_y, view_m + 1) };

        let icon_px = (18.0 * dpi).round().clamp(16.0, 32.0) as u32;
        let notice_icons: Vec<_> = {
            let ws_ref = self.ws.clone();
            notices
                .iter()
                .map(|n| {
                    let target = notice_launch_target(&n.aumid);
                    ws_ref.update(cx, |ws, _| ws.core.cached_real_icon(&target, icon_px))
                })
                .collect()
        };

        let ws_dnd = self.ws.clone();
        let ws_clear = self.ws.clone();
        let ws_notice = self.ws.clone();
        let ws_cal_toggle = self.ws.clone();
        let ws_prev = self.ws.clone();
        let ws_today = self.ws.clone();
        let ws_next = self.ws.clone();
        let ws_fminus = self.ws.clone();
        let ws_fplus = self.ws.clone();
        let ws_fstart = self.ws.clone();
        let ws_fstop = self.ws.clone();

        div()
            .size_full()
            .p(px(SHADOW_PAD_DIP))
            .flex()
            .flex_col()
            .gap(px(NOTIFY_CARD_GAP_DIP))
            // Card 1: Notification Center
            .child(
                div()
                    .w(px(NOTIFY_W_DIP))
                    .h(px(top_h))
                    .p(px(12.0))
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .font_family(FONT_UI)
                                    .text_size(px(13.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(theme.ink)
                                    .child(if notices.is_empty() {
                                        "通知".to_string()
                                    } else {
                                        format!("通知 ({})", notices.len())
                                    }),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(6.0))
                                    .child(
                                        glass_button("n-dnd", if dnd { "勿扰已开" } else { "勿扰" }, dnd, false, theme)
                                            .h(px(24.0))
                                            .px(px(9.0))
                                            .text_size(px(11.0))
                                            .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                                ws_dnd.update(cx, |ws, cx| {
                                                    ws.core.dnd_enabled = !ws.core.dnd_enabled;
                                                    notify_cal::set_dnd(ws.core.dnd_enabled);
                                                    cx.notify();
                                                });
                                            }),
                                    )
                                    .when(!notices.is_empty(), |d| {
                                        d.child(
                                            glass_button("n-clear", "全部清除", false, false, theme)
                                                .h(px(24.0))
                                                .px(px(9.0))
                                                .text_size(px(11.0))
                                                .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                                    ws_clear.update(cx, |ws, cx| {
                                                        let latest =
                                                            ws.core.notices.iter().map(|n| n.arrival_ft).max().unwrap_or(0);
                                                        notify_cal::clear_all_notices(latest);
                                                        ws.core.notices.clear();
                                                        ws.relayout_active_flyout(cx);
                                                    });
                                                }),
                                        )
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .id("n-scroll")
                            .flex_1()
                            .overflow_y_scroll()
                            .flex()
                            .flex_col()
                            .gap(px(6.0))
                            .when(notices.is_empty(), |d| {
                                d.items_center().justify_center().child(
                                    div()
                                        .font_family(FONT_UI)
                                        .text_size(px(12.0))
                                        .text_color(theme.ink_muted)
                                        .child("没有新通知"),
                                )
                            })
                            .children(notices.into_iter().zip(notice_icons).enumerate().map(|(i, (item, icon))| {
                                let ws_open = ws_notice.clone();
                                let ws_del = ws_notice.clone();
                                let aumid = item.aumid.clone();
                                let nid = item.id;
                                let nft = item.arrival_ft;
                                div()
                                    .id(("n-card", i))
                                    .w_full()
                                    .px(px(10.0))
                                    .py(px(7.0))
                                    .rounded(px(11.0))
                                    .bg(theme.surface_card)
                                    .border_1()
                                    .border_color(theme.border_subtle)
                                    .hover(move |s| s.bg(theme.surface_hover))
                                    .flex()
                                    .flex_col()
                                    .gap(px(3.0))
                                    .cursor_pointer()
                                    .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                        ws_open.update(cx, |ws, cx| ws.close_flyout(cx));
                                        shell::launch(&notice_launch_target(&aumid));
                                    })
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
                                                    .gap(px(6.0))
                                                    .min_w_0()
                                                    .when_some(icon, |d, image| d.child(img(image).size(px(14.0))))
                                                    .child(
                                                        div()
                                                            .font_family(FONT_UI)
                                                            .text_size(px(11.0))
                                                            .font_weight(FontWeight::MEDIUM)
                                                            .text_color(theme.ink_muted)
                                                            .truncate()
                                                            .child(item.app_name),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .flex()
                                                    .flex_row()
                                                    .items_center()
                                                    .gap(px(6.0))
                                                    .child(
                                                        div()
                                                            .font_family(FONT_UI)
                                                            .text_size(px(10.5))
                                                            .text_color(theme.ink_subtle)
                                                            .child(item.time_label),
                                                    )
                                                    .child(
                                                        div()
                                                            .id(("n-dismiss", i))
                                                            .size(px(18.0))
                                                            .rounded(px(5.0))
                                                            .hover(move |s| s.bg(theme.surface_active))
                                                            .flex()
                                                            .items_center()
                                                            .justify_center()
                                                            .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                                                cx.stop_propagation();
                                                                notify_cal::dismiss_notice(nid, nft);
                                                                ws_del.update(cx, |ws, cx| {
                                                                    ws.core.notices.retain(|n| n.id != nid);
                                                                    ws.relayout_active_flyout(cx);
                                                                });
                                                            })
                                                            .child(fluent_glyph("\u{E711}", 9.0, theme.ink_muted)),
                                                    ),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .font_family(FONT_UI)
                                            .text_size(px(12.0))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(theme.ink)
                                            .truncate()
                                            .child(item.title),
                                    )
                                    .when(!item.body.is_empty(), |d| {
                                        d.child(
                                            div()
                                                .font_family(FONT_UI)
                                                .text_size(px(11.0))
                                                .text_color(theme.ink_muted)
                                                .truncate()
                                                .child(item.body),
                                        )
                                    })
                            })),
                    ),
            )
            // Card 2: Chinese Lunar Calendar + Focus Session Timer
            .child(
                div()
                    .w(px(NOTIFY_W_DIP))
                    .h(px(bot_h))
                    .p(px(12.0))
                    .flex()
                    .flex_col()
                    .justify_between()
                    .gap(px(8.0))
                    // Calendar header
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .child(
                                        div()
                                            .font_family(FONT_UI)
                                            .text_size(px(13.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(theme.ink)
                                            .child(today_header),
                                    )
                                    .child(
                                        div()
                                            .font_family(FONT_UI)
                                            .text_size(px(11.0))
                                            .text_color(theme.ink_muted)
                                            .child(format!("农历 {today_lunar}")),
                                    ),
                            )
                            .child(
                                div()
                                    .id("cal-toggle")
                                    .size(px(28.0))
                                    .rounded(px(9.0))
                                    .bg(theme.surface_card)
                                    .hover(move |s| s.bg(theme.surface_hover))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .cursor_pointer()
                                    .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                        ws_cal_toggle.update(cx, |ws, cx| {
                                            ws.core.cal_expanded = !ws.core.cal_expanded;
                                            ws.relayout_active_flyout(cx);
                                        });
                                    })
                                    .child(fluent_glyph(
                                        if cal_expanded { "\u{E70D}" } else { "\u{E70E}" },
                                        11.0,
                                        theme.ink,
                                    )),
                            ),
                    )
                    // Expandable 6x7 Lunar Month Grid
                    .when(cal_expanded, |d| {
                        d.child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(5.0))
                                // Month navigation row
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .items_center()
                                        .justify_between()
                                        .child(
                                            div()
                                                .font_family(FONT_UI)
                                                .text_size(px(12.5))
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(theme.ink)
                                                .child(format!("{view_y}年{view_m}月")),
                                        )
                                        .child(
                                            div()
                                                .flex()
                                                .flex_row()
                                                .items_center()
                                                .gap(px(4.0))
                                                .child(
                                                    glass_button("cal-prev", "‹", false, false, theme)
                                                        .size(px(24.0))
                                                        .p(px(0.0))
                                                        .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                                            ws_prev.update(cx, |ws, cx| {
                                                                if ws.core.cal_view_month == 1 {
                                                                    ws.core.cal_view_year =
                                                                        (ws.core.cal_view_year - 1).max(1900);
                                                                    ws.core.cal_view_month = 12;
                                                                } else {
                                                                    ws.core.cal_view_month -= 1;
                                                                }
                                                                cx.notify();
                                                            });
                                                        }),
                                                )
                                                .child(
                                                    glass_button("cal-today", "今", false, false, theme)
                                                        .h(px(24.0))
                                                        .px(px(8.0))
                                                        .text_size(px(11.0))
                                                        .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                                            ws_today.update(cx, |ws, cx| {
                                                                ws.core.cal_view_year = ty;
                                                                ws.core.cal_view_month = tm;
                                                                cx.notify();
                                                            });
                                                        }),
                                                )
                                                .child(
                                                    glass_button("cal-next", "›", false, false, theme)
                                                        .size(px(24.0))
                                                        .p(px(0.0))
                                                        .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                                            ws_next.update(cx, |ws, cx| {
                                                                if ws.core.cal_view_month == 12 {
                                                                    ws.core.cal_view_year =
                                                                        (ws.core.cal_view_year + 1).min(2100);
                                                                    ws.core.cal_view_month = 1;
                                                                } else {
                                                                    ws.core.cal_view_month += 1;
                                                                }
                                                                cx.notify();
                                                            });
                                                        }),
                                                ),
                                        ),
                                )
                                // Weekday header
                                .child(
                                    div()
                                        .flex()
                                        .flex_row()
                                        .children(["一", "二", "三", "四", "五", "六", "日"].into_iter().map(|w| {
                                            div()
                                                .flex_1()
                                                .flex()
                                                .justify_center()
                                                .font_family(FONT_UI)
                                                .text_size(px(10.5))
                                                .text_color(theme.ink_muted)
                                                .child(w)
                                        })),
                                )
                                // 6 rows x 7 columns
                                .children(grid.chunks(7).enumerate().map(|(r, week)| {
                                    div()
                                        .id(("cal-w", r))
                                        .flex()
                                        .flex_row()
                                        .gap(px(2.0))
                                        .children(week.iter().map(|cell| {
                                            let is_today = cell.is_today;
                                            let (cy, cm) = if cell.in_month {
                                                (view_y, view_m)
                                            } else if r <= 1 {
                                                (prev_y, prev_m)
                                            } else {
                                                (next_y, next_m)
                                            };
                                            let lunar = notify_cal::lunar_label(cy, cm, cell.day);
                                            let fg = if is_today {
                                                theme.accent_text
                                            } else if cell.in_month {
                                                theme.ink
                                            } else {
                                                theme.ink_subtle
                                            };
                                            let sub_fg = if is_today {
                                                theme.accent_text
                                            } else if cell.in_month {
                                                theme.ink_muted
                                            } else {
                                                theme.ink_subtle
                                            };
                                            div()
                                                .flex_1()
                                                .h(px(30.0))
                                                .rounded(px(8.0))
                                                .when(is_today, |d| d.bg(theme.accent))
                                                .flex()
                                                .flex_col()
                                                .items_center()
                                                .justify_center()
                                                .child(
                                                    div()
                                                        .font_family(FONT_UI)
                                                        .text_size(px(11.5))
                                                        .line_height(px(13.0))
                                                        .font_weight(if is_today {
                                                            FontWeight::BOLD
                                                        } else {
                                                            FontWeight::MEDIUM
                                                        })
                                                        .text_color(fg)
                                                        .child(cell.day.to_string()),
                                                )
                                                .child(
                                                    div()
                                                        .font_family(FONT_UI)
                                                        .text_size(px(9.0))
                                                        .line_height(px(10.5))
                                                        .text_color(sub_fg)
                                                        .child(lunar),
                                                )
                                        }))
                                })),
                        )
                    })
                    .child(glass_divider(theme))
                    // Focus Session timer bar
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
                                    .gap(px(6.0))
                                    .when(!focus.running, |d| {
                                        d.child(
                                            glass_button("f-minus", "-", false, false, theme)
                                                .size(px(24.0))
                                                .p(px(0.0))
                                                .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                                    ws_fminus.update(cx, |ws, cx| {
                                                        ws.core.focus_timer.adjust_minutes(-5);
                                                        cx.notify();
                                                    });
                                                }),
                                        )
                                    })
                                    .child(
                                        div()
                                            .font_family(FONT_UI)
                                            .text_size(px(12.5))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(theme.ink)
                                            .child(if focus.running {
                                                format!("专注 {}", focus.remaining_label())
                                            } else {
                                                format!("{} 分钟", focus.minutes)
                                            }),
                                    )
                                    .when(!focus.running, |d| {
                                        d.child(
                                            glass_button("f-plus", "+", false, false, theme)
                                                .size(px(24.0))
                                                .p(px(0.0))
                                                .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                                    ws_fplus.update(cx, |ws, cx| {
                                                        ws.core.focus_timer.adjust_minutes(5);
                                                        cx.notify();
                                                    });
                                                }),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .gap(px(6.0))
                                    .child(
                                        glass_button(
                                            "f-start",
                                            if !focus.running {
                                                "开始专注"
                                            } else if focus.paused {
                                                "继续"
                                            } else {
                                                "暂停"
                                            },
                                            focus.running && !focus.paused,
                                            false,
                                            theme,
                                        )
                                        .h(px(28.0))
                                        .px(px(12.0))
                                        .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                            ws_fstart.update(cx, |ws, cx| {
                                                if !ws.core.focus_timer.running {
                                                    ws.core.focus_timer.start();
                                                    ws.core.dnd_enabled = notify_cal::read_dnd();
                                                } else {
                                                    ws.core.focus_timer.toggle_pause();
                                                }
                                                cx.notify();
                                            });
                                        }),
                                    )
                                    .when(focus.running, |d| {
                                        d.child(
                                            glass_button("f-stop", "结束", false, true, theme)
                                                .h(px(28.0))
                                                .px(px(10.0))
                                                .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                                                    ws_fstop.update(cx, |ws, cx| {
                                                        ws.core.focus_timer.stop();
                                                        ws.core.dnd_enabled = notify_cal::read_dnd();
                                                        cx.notify();
                                                    });
                                                }),
                                        )
                                    }),
                            ),
                    ),
            )
    }
}
