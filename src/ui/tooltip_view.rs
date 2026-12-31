//! Click-through Liquid Glass hover tooltip pill for Dock items.

use gpui::{div, prelude::*, px, Context, Entity, FontWeight, Window};

use crate::core::TOOLTIP_SHADOW_PAD_DIP;
use crate::ui::theme::{GlassTheme, FONT_UI};
use crate::ui::WorkspaceState;

pub struct TooltipView {
    ws: Entity<WorkspaceState>,
}

impl TooltipView {
    pub fn new(ws: Entity<WorkspaceState>, cx: &mut Context<Self>) -> Self {
        cx.observe(&ws, |_, _, cx| cx.notify()).detach();
        Self { ws }
    }
}

impl Render for TooltipView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let ws = self.ws.read(cx);
        let dark = ws.core.is_dark_glass();
        let theme = GlassTheme::new(dark);
        let text = ws
            .tooltip_text
            .clone()
            .unwrap_or_default();

        div()
            .size_full()
            .p(px(TOOLTIP_SHADOW_PAD_DIP))
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .w_full()
                    .h_full()
                    .px(px(11.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .font_family(FONT_UI)
                    .text_size(px(12.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(theme.ink)
                    .whitespace_nowrap()
                    .child(text),
            )
    }
}
