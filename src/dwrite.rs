//! Pure-Rust Windows DirectWrite + ClearType RGB Subpixel Text & Symbol Engine (`src/dwrite.rs`).
//!
//! Replaces legacy GDI `ANTIALIASED_QUALITY` + 2x2 box-filter downsampling with native Windows 11
//! DirectWrite (`DWRITE_RENDERING_MODE_CLEARTYPE_NATURAL_SYMMETRIC`), providing:
//! - Exact 1x vertical pixel-grid stem snapping + 3x horizontal RGB subpixel resolution.
//! - Direct loading of private `fonts/Inter.ttf` via `IDWriteFactory5::CreateFontSetBuilder` so
//!   Latin/numeric UI uses geometric `Inter` while CJK uses Windows' natively hinted `Microsoft YaHei UI`.
//! - Dual-purpose `GlyphMask` (B=blue_cov, G=green_cov, R=red_cov, A=gray_cov):
//!   * Consumed by D3D11 Dual-Source Color Blending (`ps_ui_ct`) for true ClearType RGB on glass cards & solid bars.
//!   * Consumed by DirectWrite gamma-corrected grayscale (`ps_ui` Mode 7) on transparent areas & icon glyphs.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use tiny_skia::{IntSize, Pixmap};
use windows::core::{implement, Interface, PCWSTR};
use windows::Win32::Foundation::{BOOL, RECT};
use windows::Win32::Graphics::DirectWrite::*;

use crate::gfx::Font;

/// DirectWrite glyph coverage mask in BGRA layout (`[B_cov, G_cov, R_cov, Gray_cov]`).
/// Not premultiplied: uploaded directly to `DXGI_FORMAT_B8G8R8A8_UNORM` for D3D11 shaders.
#[derive(Clone)]
pub struct GlyphMask {
    pub w: u32,
    pub h: u32,
    pub bgra: Arc<Vec<u8>>,
}

impl GlyphMask {
    /// Convert the grayscale coverage channel (`A`) into a premultiplied BGRA `Pixmap` for CPU paths.
    pub fn to_premul_pixmap(&self, rgb: (u8, u8, u8)) -> Option<Pixmap> {
        let mut out = vec![0u8; self.bgra.len()];
        let (r, g, b) = (rgb.0 as u32, rgb.1 as u32, rgb.2 as u32);
        let fg_luma = (0.2126 * rgb.0 as f32 + 0.7152 * rgb.1 as f32 + 0.0722 * rgb.2 as f32) / 255.0;
        for (dst, src) in out.chunks_exact_mut(4).zip(self.bgra.chunks_exact(4)) {
            let cov = src[3] as f32 / 255.0;
            let eff = if cov <= 0.0 {
                0.0
            } else if cov >= 1.0 {
                1.0
            } else {
                let d = cov.powf(1.45);
                let l = 1.0 - (1.0 - cov).powf(1.80);
                d + (l - d) * fg_luma
            };
            let a = (eff * 255.0).round().clamp(0.0, 255.0) as u32;
            dst[0] = ((b * a + 127) / 255) as u8;
            dst[1] = ((g * a + 127) / 255) as u8;
            dst[2] = ((r * a + 127) / 255) as u8;
            dst[3] = a as u8;
        }
        Pixmap::from_vec(out, IntSize::from_wh(self.w, self.h)?)
    }
}

struct DwState {
    factory: IDWriteFactory,
    inter_collection: Option<IDWriteFontCollection>,
}

// IDWriteFactory and IDWriteFontCollection are thread-safe (Free-threaded COM objects).
unsafe impl Send for DwState {}
unsafe impl Sync for DwState {}

static DW: OnceLock<Option<DwState>> = OnceLock::new();

fn inter_font_paths() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(mut exe) = std::env::current_exe() {
        exe.pop();
        let p = exe.join("fonts").join("Inter.ttf");
        if p.exists() {
            out.push(p);
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        let p = cwd.join("fonts").join("Inter.ttf");
        if p.exists() && !out.contains(&p) {
            out.push(p);
        }
    }
    out
}

fn load_inter_collection(factory: &IDWriteFactory) -> Option<IDWriteFontCollection> {
    let factory5: IDWriteFactory5 = factory.cast().ok()?;
    let paths = inter_font_paths();
    let path = paths.first()?;
    let wide: Vec<u16> = path.as_os_str().to_string_lossy().encode_utf16().chain(Some(0)).collect();
    unsafe {
        let font_file = factory.CreateFontFileReference(PCWSTR(wide.as_ptr()), None).ok()?;
        let builder: IDWriteFontSetBuilder1 = factory5.CreateFontSetBuilder().ok()?;
        builder.AddFontFile(&font_file).ok()?;
        let font_set = builder.CreateFontSet().ok()?;
        let coll1 = factory5.CreateFontCollectionFromFontSet(&font_set).ok()?;
        coll1.cast::<IDWriteFontCollection>().ok()
    }
}

fn dw() -> Option<&'static DwState> {
    DW.get_or_init(|| unsafe {
        let factory: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED).ok()?;
        let inter_collection = load_inter_collection(&factory);
        Some(DwState { factory, inter_collection })
    })
    .as_ref()
}

pub fn has_inter() -> bool {
    dw().is_some_and(|s| s.inter_collection.is_some())
}

fn wide_str(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn dwrite_weight(w: i32) -> DWRITE_FONT_WEIGHT {
    DWRITE_FONT_WEIGHT(w.clamp(100, 950))
}

fn create_layout(st: &DwState, s: &str, f: Font) -> Option<IDWriteTextLayout> {
    let px = (f.px.max(1)) as f32;
    let use_inter = f.face == "Inter" && st.inter_collection.is_some();
    let family = wide_str(if use_inter { "Inter" } else { f.face });
    let locale = wide_str(if crate::i18n::lang() == crate::i18n::Lang::ZhCn { "zh-CN" } else { "en-US" });
    let utf16: Vec<u16> = s.encode_utf16().collect();
    if utf16.is_empty() {
        return None;
    }
    unsafe {
        let coll = if use_inter { st.inter_collection.as_ref() } else { None };
        let fmt = st
            .factory
            .CreateTextFormat(
                PCWSTR(family.as_ptr()),
                coll,
                dwrite_weight(f.weight),
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                px,
                PCWSTR(locale.as_ptr()),
            )
            .ok()?;
        let _ = fmt.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
        st.factory.CreateTextLayout(&utf16, &fmt, 10000.0, 10000.0).ok()
    }
}

struct MaskCanvas {
    w: usize,
    h: usize,
    bgra: Vec<u8>,
}

#[implement(IDWriteTextRenderer)]
struct ClearTypeRenderer {
    factory: IDWriteFactory,
    grayscale_only: bool,
    canvas: Arc<std::sync::Mutex<MaskCanvas>>,
}

#[inline]
fn screen_blend_u8(dst: u8, src: u8) -> u8 {
    let d = dst as u32;
    let s = src as u32;
    (d + s - (d * s + 127) / 255).min(255) as u8
}

impl IDWritePixelSnapping_Impl for ClearTypeRenderer_Impl {
    fn IsPixelSnappingDisabled(&self, _ctx: *const core::ffi::c_void) -> windows::core::Result<BOOL> {
        Ok(BOOL(0))
    }

    fn GetCurrentTransform(&self, _ctx: *const core::ffi::c_void, transform: *mut DWRITE_MATRIX) -> windows::core::Result<()> {
        if !transform.is_null() {
            unsafe {
                *transform = DWRITE_MATRIX { m11: 1.0, m12: 0.0, m21: 0.0, m22: 1.0, dx: 0.0, dy: 0.0 };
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
        _effect: Option<&windows::core::IUnknown>,
    ) -> windows::core::Result<()> {
        if glyph_run.is_null() {
            return Ok(());
        }
        unsafe {
            let analysis = match self.factory.CreateGlyphRunAnalysis(
                glyph_run,
                1.0,
                None,
                DWRITE_RENDERING_MODE_CLEARTYPE_NATURAL_SYMMETRIC,
                measuring_mode,
                baseline_x,
                baseline_y,
            ) {
                Ok(a) => a,
                Err(_) => return Ok(()),
            };
            let bounds: RECT = match analysis.GetAlphaTextureBounds(DWRITE_TEXTURE_CLEARTYPE_3x1) {
                Ok(r) if r.right > r.left && r.bottom > r.top => r,
                _ => {
                    // Fallback to aliased 1x1 mask if font/glyph has no 3x1 ClearType bitmap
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
                            c.bgra[o] = screen_blend_u8(c.bgra[o], a);
                            c.bgra[o + 1] = screen_blend_u8(c.bgra[o + 1], a);
                            c.bgra[o + 2] = screen_blend_u8(c.bgra[o + 2], a);
                            c.bgra[o + 3] = screen_blend_u8(c.bgra[o + 3], a);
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
                        c.bgra[o] = screen_blend_u8(c.bgra[o], gray);
                        c.bgra[o + 1] = screen_blend_u8(c.bgra[o + 1], gray);
                        c.bgra[o + 2] = screen_blend_u8(c.bgra[o + 2], gray);
                        c.bgra[o + 3] = screen_blend_u8(c.bgra[o + 3], gray);
                    } else {
                        c.bgra[o] = screen_blend_u8(c.bgra[o], b_cov);
                        c.bgra[o + 1] = screen_blend_u8(c.bgra[o + 1], g_cov);
                        c.bgra[o + 2] = screen_blend_u8(c.bgra[o + 2], r_cov);
                        c.bgra[o + 3] = screen_blend_u8(c.bgra[o + 3], gray);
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
        _effect: Option<&windows::core::IUnknown>,
    ) -> windows::core::Result<()> {
        Ok(())
    }

    fn DrawStrikethrough(
        &self,
        _ctx: *const core::ffi::c_void,
        _x: f32,
        _y: f32,
        _s: *const DWRITE_STRIKETHROUGH,
        _effect: Option<&windows::core::IUnknown>,
    ) -> windows::core::Result<()> {
        Ok(())
    }

    fn DrawInlineObject(
        &self,
        _ctx: *const core::ffi::c_void,
        _x: f32,
        _y: f32,
        _obj: Option<&IDWriteInlineObject>,
        _sideways: BOOL,
        _rtl: BOOL,
        _effect: Option<&windows::core::IUnknown>,
    ) -> windows::core::Result<()> {
        Ok(())
    }
}

const MEAS_CAP: usize = 3000;
const MASK_CAP: usize = 420;
const MASK_BYTES_CAP: usize = 4 * 1024 * 1024;

thread_local! {
    static DW_MEASURED: RefCell<HashMap<(String, Font), (f32, f32)>> = Default::default();
    static DW_MASKS: RefCell<HashMap<(String, Font, bool), Option<GlyphMask>>> = Default::default();
}

pub fn clear_caches() {
    DW_MEASURED.with(|m| m.borrow_mut().clear());
    DW_MASKS.with(|m| m.borrow_mut().clear());
}

/// Measure text `(width_px, height_px)` using native DirectWrite layout metrics.
pub fn measure_px(s: &str, f: Font) -> Option<(f32, f32)> {
    if s.is_empty() {
        return Some((0.0, f.px.max(1) as f32));
    }
    let f = crate::gfx::resolve_font(s, f);
    let key = (s.to_string(), f);
    if let Some(hit) = DW_MEASURED.with(|m| m.borrow().get(&key).copied()) {
        return Some(hit);
    }
    let st = dw()?;
    let layout = create_layout(st, s, f)?;
    let mut metrics = DWRITE_TEXT_METRICS::default();
    unsafe { layout.GetMetrics(&mut metrics).ok()? };
    let out = (metrics.widthIncludingTrailingWhitespace.max(metrics.width), metrics.height.max(1.0));
    DW_MEASURED.with(|m| {
        let mut map = m.borrow_mut();
        if map.len() >= MEAS_CAP {
            map.clear();
        }
        map.insert(key, out);
    });
    Some(out)
}

/// Rasterize text or symbol glyph via native DirectWrite `CLEARTYPE_NATURAL_SYMMETRIC`.
/// When `grayscale_only` is true (e.g. Segoe Fluent Icons), all RGB channels hold 3x-oversampled
/// grayscale coverage so monochrome icons never exhibit subpixel fringing.
pub fn rasterize(s: &str, f: Font, grayscale_only: bool) -> Option<GlyphMask> {
    if s.is_empty() {
        return None;
    }
    let f = crate::gfx::resolve_font(s, f);
    let key = (s.to_string(), f, grayscale_only);
    if let Some(hit) = DW_MASKS.with(|m| m.borrow().get(&key).cloned()) {
        return hit;
    }
    let res = rasterize_uncached(s, f, grayscale_only);
    DW_MASKS.with(|m| {
        let mut map = m.borrow_mut();
        let bytes = |v: &Option<GlyphMask>| v.as_ref().map_or(0, |g| g.bgra.len());
        if bytes(&res) <= MASK_BYTES_CAP / 4 {
            let cur: usize = map.values().map(bytes).sum();
            if map.len() >= MASK_CAP || cur + bytes(&res) > MASK_BYTES_CAP {
                map.clear();
            }
            map.insert(key, res.clone());
        }
    });
    res
}

fn rasterize_uncached(s: &str, f: Font, grayscale_only: bool) -> Option<GlyphMask> {
    let st = dw()?;
    let layout = create_layout(st, s, f)?;
    let mut metrics = DWRITE_TEXT_METRICS::default();
    unsafe { layout.GetMetrics(&mut metrics).ok()? };
    let overhang = unsafe { layout.GetOverhangMetrics() }.unwrap_or_default();

    let pad_l = overhang.left.max(0.0).ceil() as i32 + 1;
    let pad_r = overhang.right.max(0.0).ceil() as i32 + 1;
    let pad_t = overhang.top.max(0.0).ceil() as i32 + 1;
    let pad_b = overhang.bottom.max(0.0).ceil() as i32 + 1;
    let pad_y = pad_t.max(pad_b).min(4);
    let pad_x_l = pad_l.min(4);
    let pad_x_r = pad_r.min(4);

    let base_w = metrics.widthIncludingTrailingWhitespace.max(metrics.width).ceil().max(1.0) as i32;
    let base_h = metrics.height.ceil().max(1.0) as i32;
    let w = (base_w + pad_x_l + pad_x_r).max(1) as usize;
    let h = (base_h + pad_y * 2).max(1) as usize;

    let canvas = Arc::new(std::sync::Mutex::new(MaskCanvas { w, h, bgra: vec![0u8; w * h * 4] }));
    let renderer: IDWriteTextRenderer = ClearTypeRenderer {
        factory: st.factory.clone(),
        grayscale_only,
        canvas: canvas.clone(),
    }
    .into();
    unsafe {
        let _ = layout.Draw(None, &renderer, pad_x_l as f32, pad_y as f32);
    }
    drop(renderer);
    let bgra = canvas.lock().unwrap().bgra.split_off(0);
    Some(GlyphMask { w: w as u32, h: h as u32, bgra: Arc::new(bgra) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dwrite_cleartype_produces_subpixel_rgb_coverage_for_cjk_and_latin() {
        let f_zh = Font { face: "Microsoft YaHei UI", px: 20, weight: 500 };
        let mask_zh = rasterize("已知网络 · 通知中心", f_zh, false).expect("CJK ClearType mask");
        assert!(mask_zh.w > 80 && mask_zh.h >= 20);
        // True ClearType 3x1 must produce distinct R/G/B subpixel coverages on glyph edges
        let has_subpixel_diff = mask_zh.bgra.chunks_exact(4).any(|p| p[0] != p[1] || p[1] != p[2]);
        assert!(has_subpixel_diff, "expected true RGB subpixel differences in ClearType mask");
        let max_alpha = mask_zh.bgra.chunks_exact(4).map(|p| p[3]).max().unwrap_or(0);
        assert!(max_alpha >= 200, "expected solid stroke cores, got max alpha {max_alpha}");

        let f_en = Font { face: "Inter", px: 20, weight: 600 };
        let mask_en = rasterize("Wi-Fi · DLUT-LingShui 88%", f_en, false).expect("Latin ClearType mask");
        assert!(mask_en.w > 100 && mask_en.h >= 20);
        assert!(mask_en.bgra.chunks_exact(4).any(|p| p[0] != p[2]));
    }

    #[test]
    fn dwrite_grayscale_mode_for_icon_glyphs_has_zero_rgb_fringing() {
        let f_ico = Font { face: crate::gfx::ICONS, px: 24, weight: 400 };
        let mask = rasterize("\u{E72E}", f_ico, true).expect("icon glyph mask");
        assert!(mask.w >= 12 && mask.h >= 16);
        assert!(mask.bgra.chunks_exact(4).all(|p| p[0] == p[1] && p[1] == p[2] && p[2] == p[3]));
        assert!(mask.bgra.chunks_exact(4).any(|p| p[3] > 180));
    }
}
