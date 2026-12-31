//! Native Windows 11 DirectWrite ClearType RGB subpixel text rasterizer.
//! Produces crisp 1:1 pixel-grid-snapped glyph coverage masks `[B_cov, G_cov, R_cov, Gray_cov]`
//! consumed by D3D11 dual-source ClearType blending (`ps_text_ct`) with zero blur.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex, OnceLock};

use windows::core::{implement, BOOL, PCWSTR};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::DirectWrite::{
    DWriteCreateFactory, IDWriteFactory, IDWriteInlineObject, IDWritePixelSnapping_Impl, IDWriteTextLayout,
    IDWriteTextRenderer, IDWriteTextRenderer_Impl, DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL,
    DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT, DWRITE_GLYPH_RUN, DWRITE_GLYPH_RUN_DESCRIPTION, DWRITE_MATRIX,
    DWRITE_MEASURING_MODE, DWRITE_RENDERING_MODE_CLEARTYPE_NATURAL_SYMMETRIC, DWRITE_STRIKETHROUGH,
    DWRITE_TEXTURE_ALIASED_1x1, DWRITE_TEXTURE_CLEARTYPE_3x1, DWRITE_TEXT_METRICS, DWRITE_UNDERLINE,
    DWRITE_WORD_WRAPPING_NO_WRAP,
};

#[derive(Clone)]
pub struct GlyphMask {
    pub key: u64,
    pub w: u32,
    pub h: u32,
    pub bgra: Arc<Vec<u8>>,
}

struct DwFactory(IDWriteFactory);
unsafe impl Send for DwFactory {}
unsafe impl Sync for DwFactory {}

static DW_FACTORY: OnceLock<Option<DwFactory>> = OnceLock::new();

fn factory() -> Option<&'static IDWriteFactory> {
    DW_FACTORY
        .get_or_init(|| unsafe { DWriteCreateFactory::<IDWriteFactory>(DWRITE_FACTORY_TYPE_SHARED).ok().map(DwFactory) })
        .as_ref()
        .map(|f| &f.0)
}

fn wide_z(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

struct MaskCanvas {
    w: usize,
    h: usize,
    bgra: Vec<u8>,
}

#[inline]
fn screen_u8(dst: u8, src: u8) -> u8 {
    let d = dst as u32;
    let s = src as u32;
    (d + s - (d * s + 127) / 255).min(255) as u8
}

#[implement(IDWriteTextRenderer)]
struct ClearTypeRenderer {
    factory: IDWriteFactory,
    grayscale_only: bool,
    canvas: Arc<Mutex<MaskCanvas>>,
}

impl IDWritePixelSnapping_Impl for ClearTypeRenderer_Impl {
    fn IsPixelSnappingDisabled(&self, _ctx: *const core::ffi::c_void) -> windows::core::Result<BOOL> {
        Ok(BOOL(0))
    }

    fn GetCurrentTransform(
        &self,
        _ctx: *const core::ffi::c_void,
        transform: *mut DWRITE_MATRIX,
    ) -> windows::core::Result<()> {
        if !transform.is_null() {
            unsafe {
                *transform = DWRITE_MATRIX {
                    m11: 1.0,
                    m12: 0.0,
                    m21: 0.0,
                    m22: 1.0,
                    dx: 0.0,
                    dy: 0.0,
                };
            }
        }
        Ok(())
    }

    fn GetPixelsPerDip(&self, _ctx: *const core::ffi::c_void) -> windows::core::Result<f32> {
        Ok(1.0)
    }
}

impl IDWriteTextRenderer_Impl for ClearTypeRenderer_Impl {
    fn DrawGlyphRun(
        &self,
        _ctx: *const core::ffi::c_void,
        baseline_x: f32,
        baseline_y: f32,
        measuring_mode: DWRITE_MEASURING_MODE,
        glyph_run: *const DWRITE_GLYPH_RUN,
        _desc: *const DWRITE_GLYPH_RUN_DESCRIPTION,
        _effect: windows_core::Ref<'_, windows::core::IUnknown>,
    ) -> windows::core::Result<()> {
        if glyph_run.is_null() {
            return Ok(());
        }
        unsafe {
            let Ok(analysis) = self.factory.CreateGlyphRunAnalysis(
                glyph_run,
                1.0,
                None,
                DWRITE_RENDERING_MODE_CLEARTYPE_NATURAL_SYMMETRIC,
                measuring_mode,
                baseline_x,
                baseline_y,
            ) else {
                return Ok(());
            };

            let bounds: RECT = match analysis.GetAlphaTextureBounds(DWRITE_TEXTURE_CLEARTYPE_3x1) {
                Ok(r) if r.right > r.left && r.bottom > r.top => r,
                _ => {
                    let Ok(r) = analysis.GetAlphaTextureBounds(DWRITE_TEXTURE_ALIASED_1x1) else {
                        return Ok(());
                    };
                    if r.right <= r.left || r.bottom <= r.top {
                        return Ok(());
                    }
                    let bw = (r.right - r.left) as usize;
                    let bh = (r.bottom - r.top) as usize;
                    let mut buf = vec![0u8; bw * bh];
                    if analysis.CreateAlphaTexture(DWRITE_TEXTURE_ALIASED_1x1, &r, &mut buf).is_err() {
                        return Ok(());
                    }
                    let mut c = self.canvas.lock().unwrap();
                    for py in 0..bh {
                        let dy = r.top + py as i32;
                        if dy < 0 || dy >= c.h as i32 {
                            continue;
                        }
                        for px in 0..bw {
                            let dx = r.left + px as i32;
                            if dx < 0 || dx >= c.w as i32 {
                                continue;
                            }
                            let a = buf[py * bw + px];
                            if a == 0 {
                                continue;
                            }
                            let o = (dy as usize * c.w + dx as usize) * 4;
                            c.bgra[o] = screen_u8(c.bgra[o], a);
                            c.bgra[o + 1] = screen_u8(c.bgra[o + 1], a);
                            c.bgra[o + 2] = screen_u8(c.bgra[o + 2], a);
                            c.bgra[o + 3] = screen_u8(c.bgra[o + 3], a);
                        }
                    }
                    return Ok(());
                }
            };

            let bw = (bounds.right - bounds.left) as usize;
            let bh = (bounds.bottom - bounds.top) as usize;
            let mut rgb = vec![0u8; bw * bh * 3];
            if analysis.CreateAlphaTexture(DWRITE_TEXTURE_CLEARTYPE_3x1, &bounds, &mut rgb).is_err() {
                return Ok(());
            }

            let mut c = self.canvas.lock().unwrap();
            let cw = c.w as i32;
            let ch = c.h as i32;
            for py in 0..bh {
                let dy = bounds.top + py as i32;
                if dy < 0 || dy >= ch {
                    continue;
                }
                for px in 0..bw {
                    let dx = bounds.left + px as i32;
                    if dx < 0 || dx >= cw {
                        continue;
                    }
                    let si = (py * bw + px) * 3;
                    let r_cov = rgb[si];
                    let g_cov = rgb[si + 1];
                    let b_cov = rgb[si + 2];
                    if (r_cov | g_cov | b_cov) == 0 {
                        continue;
                    }
                    let gray = ((r_cov as u32 + g_cov as u32 + b_cov as u32 + 1) / 3) as u8;
                    let o = (dy as usize * c.w + dx as usize) * 4;
                    if self.grayscale_only {
                        c.bgra[o] = screen_u8(c.bgra[o], gray);
                        c.bgra[o + 1] = screen_u8(c.bgra[o + 1], gray);
                        c.bgra[o + 2] = screen_u8(c.bgra[o + 2], gray);
                        c.bgra[o + 3] = screen_u8(c.bgra[o + 3], gray);
                    } else {
                        c.bgra[o] = screen_u8(c.bgra[o], b_cov);
                        c.bgra[o + 1] = screen_u8(c.bgra[o + 1], g_cov);
                        c.bgra[o + 2] = screen_u8(c.bgra[o + 2], r_cov);
                        c.bgra[o + 3] = screen_u8(c.bgra[o + 3], gray);
                    }
                }
            }
        }
        Ok(())
    }

    fn DrawUnderline(
        &self,
        _ctx: *const core::ffi::c_void,
        _x: f32,
        _y: f32,
        _u: *const DWRITE_UNDERLINE,
        _effect: windows_core::Ref<'_, windows::core::IUnknown>,
    ) -> windows::core::Result<()> {
        Ok(())
    }

    fn DrawStrikethrough(
        &self,
        _ctx: *const core::ffi::c_void,
        _x: f32,
        _y: f32,
        _s: *const DWRITE_STRIKETHROUGH,
        _effect: windows_core::Ref<'_, windows::core::IUnknown>,
    ) -> windows::core::Result<()> {
        Ok(())
    }

    fn DrawInlineObject(
        &self,
        _ctx: *const core::ffi::c_void,
        _x: f32,
        _y: f32,
        _obj: windows_core::Ref<'_, IDWriteInlineObject>,
        _sideways: BOOL,
        _rtl: BOOL,
        _effect: windows_core::Ref<'_, windows::core::IUnknown>,
    ) -> windows::core::Result<()> {
        Ok(())
    }
}

#[derive(Default)]
pub struct DirectWriteCache {
    map: HashMap<(String, String, u32, i32, bool), GlyphMask>,
}

impl DirectWriteCache {
    pub fn get_or_rasterize(&mut self, text: &str, px: u32, weight: i32) -> Option<GlyphMask> {
        let face = if text.is_ascii() {
            "Segoe UI Variable Text"
        } else {
            "Microsoft YaHei UI"
        };
        self.get_with_face(face, text, px, weight, false)
    }

    /// Render a crisp Windows 11 native `Segoe Fluent Icons` vector glyph (grayscale, zero subpixel fringing).
    pub fn get_fluent_icon(&mut self, glyph: &str, px: u32) -> Option<GlyphMask> {
        self.get_with_face("Segoe Fluent Icons", glyph, px, 400, true)
    }

    fn get_with_face(
        &mut self,
        face: &str,
        text: &str,
        px: u32,
        weight: i32,
        grayscale_only: bool,
    ) -> Option<GlyphMask> {
        if text.is_empty() {
            return None;
        }
        let px = px.max(9);
        let key_t = (face.to_string(), text.to_string(), px, weight, grayscale_only);
        if let Some(hit) = self.map.get(&key_t) {
            return Some(hit.clone());
        }
        if self.map.len() > 300 {
            self.map.clear();
        }
        let mask = rasterize_uncached(face, text, px, weight, grayscale_only)?;
        self.map.insert(key_t, mask.clone());
        Some(mask)
    }
}

fn create_layout(fac: &IDWriteFactory, face: &str, text: &str, px: u32, weight: i32) -> Option<IDWriteTextLayout> {
    let family = wide_z(face);
    let locale = wide_z("zh-CN");
    let utf16: Vec<u16> = text.encode_utf16().collect();
    if utf16.is_empty() {
        return None;
    }
    unsafe {
        let fmt = fac
            .CreateTextFormat(
                PCWSTR(family.as_ptr()),
                None,
                DWRITE_FONT_WEIGHT(weight.clamp(100, 950)),
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                px as f32,
                PCWSTR(locale.as_ptr()),
            )
            .ok()?;
        let _ = fmt.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
        fac.CreateTextLayout(&utf16, &fmt, 4096.0, 4096.0).ok()
    }
}

fn rasterize_uncached(face: &str, text: &str, px: u32, weight: i32, grayscale_only: bool) -> Option<GlyphMask> {
    let fac = factory()?;
    let layout = create_layout(fac, face, text, px, weight)?;
    let mut metrics = DWRITE_TEXT_METRICS::default();
    unsafe { layout.GetMetrics(&mut metrics).ok()? };
    let overhang = unsafe { layout.GetOverhangMetrics() }.unwrap_or_default();

    let pad_l = (overhang.left.max(0.0).ceil() as i32 + 1).min(4);
    let pad_r = (overhang.right.max(0.0).ceil() as i32 + 1).min(4);
    let pad_y = (overhang.top.max(overhang.bottom).max(0.0).ceil() as i32 + 1).min(4);

    let base_w = metrics.widthIncludingTrailingWhitespace.max(metrics.width).ceil().max(1.0) as i32;
    let base_h = metrics.height.ceil().max(1.0) as i32;
    let w = (base_w + pad_l + pad_r).max(1) as usize;
    let h = (base_h + pad_y * 2).max(1) as usize;

    let canvas = Arc::new(Mutex::new(MaskCanvas {
        w,
        h,
        bgra: vec![0u8; w * h * 4],
    }));
    let renderer: IDWriteTextRenderer = ClearTypeRenderer {
        factory: fac.clone(),
        grayscale_only,
        canvas: canvas.clone(),
    }
    .into();
    unsafe {
        let _ = layout.Draw(None, &renderer, pad_l as f32, pad_y as f32);
    }
    drop(renderer);

    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    "dw_ct".hash(&mut hasher);
    face.hash(&mut hasher);
    text.hash(&mut hasher);
    px.hash(&mut hasher);
    weight.hash(&mut hasher);
    grayscale_only.hash(&mut hasher);

    let bgra = canvas.lock().unwrap().bgra.split_off(0);
    Some(GlyphMask {
        key: hasher.finish(),
        w: w as u32,
        h: h as u32,
        bgra: Arc::new(bgra),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directwrite_cleartype_renders_crisp_cjk_and_clock() {
        let mut cache = DirectWriteCache::default();
        let zh = cache.get_or_rasterize("中", 21, 500).expect("zh glyph");
        assert!(zh.w >= 12 && zh.h >= 16);
        let max_a = zh.bgra.chunks_exact(4).map(|p| p[3]).max().unwrap_or(0);
        assert!(max_a >= 200, "expected crisp solid core, got {max_a}");

        let clk = cache.get_or_rasterize("16:18", 19, 600).expect("clock glyph");
        assert!(clk.w >= 30 && clk.h >= 14);
        assert!(clk.bgra.chunks_exact(4).any(|p| p[0] != p[2]), "expected RGB subpixel coverage");
    }
}
