//! Adaptive Liquid Glass design tokens (dark & light glass contrast palettes)
//! and crisp zero-halo `tiny_skia::Pixmap` -> `gpui::RenderImage` conversion.

use std::sync::Arc;

use gpui::{Hsla, RenderImage, rgba};
use image::{Frame, ImageBuffer, Rgba};
use tiny_skia::Pixmap;

pub const FONT_UI: &str = "Microsoft YaHei UI";
pub const FONT_FLUENT: &str = "Segoe Fluent Icons";

/// Adaptive color tokens computed from behind-glass luminance (`dark: bool`).
#[derive(Clone, Copy, Debug)]
pub struct GlassTheme {
    pub dark: bool,
    pub ink: Hsla,
    pub ink_muted: Hsla,
    pub ink_subtle: Hsla,
    pub accent: Hsla,
    pub accent_hover: Hsla,
    pub accent_soft: Hsla,
    pub accent_text: Hsla,
    pub surface_card: Hsla,
    pub surface_hover: Hsla,
    pub surface_active: Hsla,
    pub border_subtle: Hsla,
    pub track_bg: Hsla,
    pub danger_bg: Hsla,
    pub danger_text: Hsla,
}

impl GlassTheme {
    pub fn new(dark: bool) -> Self {
        if dark {
            Self {
                dark: true,
                ink: rgba(0xF5F8FFFF).into(),
                ink_muted: rgba(0xDCE4F2C8).into(),
                ink_subtle: rgba(0xC8D4E88C).into(),
                accent: rgba(0x3DBDF9FF).into(),
                accent_hover: rgba(0x5CCBFFFA).into(),
                accent_soft: rgba(0x3DBDF942).into(),
                accent_text: rgba(0x0A1220FF).into(),
                surface_card: rgba(0xFFFFFF18).into(),
                surface_hover: rgba(0xFFFFFF2A).into(),
                surface_active: rgba(0xFFFFFF38).into(),
                border_subtle: rgba(0xFFFFFF22).into(),
                track_bg: rgba(0xFFFFFF38).into(),
                danger_bg: rgba(0xE84646D8).into(),
                danger_text: rgba(0xFFFFFFFF).into(),
            }
        } else {
            Self {
                dark: false,
                ink: rgba(0x101420FF).into(),
                ink_muted: rgba(0x1E2638C2).into(),
                ink_subtle: rgba(0x2A34488A).into(),
                accent: rgba(0x0078D7FF).into(),
                accent_hover: rgba(0x0066BEFF).into(),
                accent_soft: rgba(0x0078D726).into(),
                accent_text: rgba(0xFFFFFFFF).into(),
                surface_card: rgba(0x0F152412).into(),
                surface_hover: rgba(0x0F152420).into(),
                surface_active: rgba(0x0F152430).into(),
                border_subtle: rgba(0x0F15241A).into(),
                track_bg: rgba(0x0F15242E).into(),
                danger_bg: rgba(0xD93838EC).into(),
                danger_text: rgba(0xFFFFFFFF).into(),
            }
        }
    }
}

/// Convert a premultiplied BGRA `tiny_skia::Pixmap` to a GPUI `RenderImage`.
/// GPUI's DirectX polychrome sprite shader reads straight BGRA (`D3D11_BLEND_SRC_ALPHA`),
/// so we un-premultiply RGB cleanly while keeping the BGRA channel order intact.
pub fn pixmap_to_render_image(pm: &Pixmap) -> Arc<RenderImage> {
    let w = pm.width().max(1);
    let h = pm.height().max(1);
    let src = pm.data();
    let mut bgra = Vec::with_capacity(src.len());
    for px in src.chunks_exact(4) {
        let a = px[3];
        if a == 0 {
            bgra.extend_from_slice(&[0, 0, 0, 0]);
        } else if a == 255 {
            bgra.extend_from_slice(px);
        } else {
            let a32 = a as u32;
            let half = a32 / 2;
            let b = ((px[0] as u32 * 255 + half) / a32).min(255) as u8;
            let g = ((px[1] as u32 * 255 + half) / a32).min(255) as u8;
            let r = ((px[2] as u32 * 255 + half) / a32).min(255) as u8;
            bgra.extend_from_slice(&[b, g, r, a]);
        }
    }
    let buf: ImageBuffer<Rgba<u8>, Vec<u8>> =
        ImageBuffer::from_raw(w, h, bgra).unwrap_or_else(|| ImageBuffer::from_pixel(1, 1, Rgba([0, 0, 0, 0])));
    Arc::new(RenderImage::new(vec![Frame::new(buf)]))
}
