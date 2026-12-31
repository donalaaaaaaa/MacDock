//! Pure-GPUI reusable Liquid Glass component primitives (zero external UI kit dependency):
//! Fluent icon glyphs, dividers, switches, 3-layer Fluent sliders, pill buttons, and headers.

use gpui::{
    div, prelude::*, px, AnyElement, Div, ElementId, FontWeight, Hsla, MouseButton, MouseDownEvent, MouseMoveEvent,
    SharedString, Stateful,
};

use crate::ui::theme::{GlassTheme, FONT_FLUENT, FONT_UI};

/// Render a crisp Windows 11 `Segoe Fluent Icons` glyph at `size_px`.
pub fn fluent_glyph(glyph: &'static str, size_px: f32, color: Hsla) -> Div {
    div()
        .font_family(FONT_FLUENT)
        .text_size(px(size_px))
        .line_height(px(size_px))
        .text_color(color)
        .flex()
        .items_center()
        .justify_center()
        .child(glyph)
}

/// Hairline horizontal divider inside a Liquid Glass card.
pub fn glass_divider(theme: GlassTheme) -> Div {
    div().w_full().h(px(1.0)).bg(theme.border_subtle)
}

/// Compact section caption inside flyouts and settings.
pub fn glass_section_label(label: impl Into<SharedString>, theme: GlassTheme) -> Div {
    div()
        .font_family(FONT_UI)
        .text_size(px(11.5))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(theme.ink_muted)
        .child(label.into())
}

/// Tactile Liquid Glass pill/rounded button with hover & active surface feedback.
pub fn glass_button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    active: bool,
    danger: bool,
    theme: GlassTheme,
) -> Stateful<Div> {
    let (bg, hover_bg, fg) = if danger {
        (theme.danger_bg, theme.danger_bg, theme.danger_text)
    } else if active {
        (theme.accent, theme.accent_hover, theme.accent_text)
    } else {
        (theme.surface_card, theme.surface_hover, theme.ink)
    };
    div()
        .id(id)
        .font_family(FONT_UI)
        .px(px(12.0))
        .py(px(6.0))
        .rounded(px(10.0))
        .bg(bg)
        .border_1()
        .border_color(if active || danger {
            gpui::transparent_black()
        } else {
            theme.border_subtle
        })
        .text_size(px(12.5))
        .font_weight(FontWeight::MEDIUM)
        .text_color(fg)
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .child(label.into())
}

/// Tactile Fluent toggle switch.
pub fn glass_switch(id: impl Into<ElementId>, checked: bool, theme: GlassTheme) -> Stateful<Div> {
    let track_bg = if checked { theme.accent } else { theme.track_bg };
    let thumb_color = if checked {
        theme.accent_text
    } else if theme.dark {
        gpui::rgba(0xF0F4FFFF).into()
    } else {
        gpui::rgba(0xFFFFFFFF).into()
    };
    div()
        .id(id)
        .w(px(38.0))
        .h(px(21.0))
        .rounded(px(10.5))
        .bg(track_bg)
        .border_1()
        .border_color(if checked {
            gpui::transparent_black()
        } else {
            theme.border_subtle
        })
        .p(px(2.5))
        .flex()
        .items_center()
        .when(checked, |d| d.justify_end())
        .when(!checked, |d| d.justify_start())
        .cursor_pointer()
        .child(div().size(px(14.0)).rounded(px(7.0)).bg(thumb_color))
}

/// Interactive Windows 11 3-layer Fluent liquid-glass slider (`value` in `0.0..=1.0`).
/// Supports direct click-to-seek and smooth pointer-drag along `track_w_dip`.
pub fn glass_slider(
    id: impl Into<ElementId>,
    value: f32,
    track_w_dip: f32,
    theme: GlassTheme,
    on_change: impl Fn(f32, &mut gpui::Window, &mut gpui::App) + 'static,
) -> AnyElement {
    let v = value.clamp(0.0, 1.0);
    let thumb_d = 18.0f32;
    let usable = (track_w_dip - thumb_d).max(1.0);
    let thumb_left = (usable * v).round();
    let fill_w = (thumb_left + thumb_d * 0.5).max(5.0);

    let halo_col: Hsla = if theme.dark {
        gpui::rgba(0x00000080).into()
    } else {
        gpui::rgba(0x0A122448).into()
    };
    let shell_col: Hsla = if theme.dark {
        gpui::rgba(0x363E52FF).into()
    } else {
        gpui::rgba(0xFFFFFFFF).into()
    };

    let cb = std::rc::Rc::new(on_change);
    let cb_down = cb.clone();
    let cb_move = cb;

    let origin_x_cell = std::rc::Rc::new(std::cell::Cell::new(0.0f32));
    let origin_for_canvas = origin_x_cell.clone();
    let origin_for_down = origin_x_cell.clone();
    let origin_for_move = origin_x_cell;

    div()
        .id(id)
        .relative()
        .w(px(track_w_dip))
        .h(px(24.0))
        .flex()
        .items_center()
        .cursor_pointer()
        .child(
            gpui::canvas(
                move |bounds, _window, _cx| {
                    origin_for_canvas.set(f32::from(bounds.origin.x));
                },
                |_, _, _, _| {},
            )
            .absolute()
            .inset_0(),
        )
        .on_mouse_down(MouseButton::Left, move |ev: &MouseDownEvent, window, cx| {
            let local_x = f32::from(ev.position.x) - origin_for_down.get();
            let frac = crate::core::slider_frac_from_x(local_x, track_w_dip, thumb_d * 0.5);
            cb_down(frac, window, cx);
        })
        .on_mouse_move(move |ev: &MouseMoveEvent, window, cx| {
            if ev.pressed_button == Some(MouseButton::Left) {
                let local_x = f32::from(ev.position.x) - origin_for_move.get();
                let frac = crate::core::slider_frac_from_x(local_x, track_w_dip, thumb_d * 0.5);
                cb_move(frac, window, cx);
            }
        })
        // Track background
        .child(
            div()
                .w(px(track_w_dip))
                .h(px(4.5))
                .rounded(px(2.25))
                .bg(theme.track_bg)
                .child(div().w(px(fill_w)).h(px(4.5)).rounded(px(2.25)).bg(theme.accent)),
        )
        // 3-layer Fluent thumb (halo + disc + accent core)
        .child(
            div()
                .absolute()
                .left(px(thumb_left - 1.0))
                .top(px((24.0 - (thumb_d + 2.0)) * 0.5))
                .size(px(thumb_d + 2.0))
                .rounded(px((thumb_d + 2.0) * 0.5))
                .bg(halo_col)
                .flex()
                .items_center()
                .justify_center()
                .child(
                    div()
                        .size(px(thumb_d))
                        .rounded(px(thumb_d * 0.5))
                        .bg(shell_col)
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(div().size(px(9.0)).rounded(px(4.5)).bg(theme.accent)),
                ),
        )
        .into_any_element()
}
