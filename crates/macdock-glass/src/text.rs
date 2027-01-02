//! Native Windows 11 DirectWrite ClearType RGB subpixel text rasterizer.
//! Produces crisp 1:1 pixel-grid-snapped glyph coverage masks `[B_cov, G_cov, R_cov, Gray_cov]`
//! consumed by D3D11 dual-source ClearType blending (`ps_text_ct`) with zero blur.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex, OnceLock};

use windows::core::{implement, PCWSTR};
use windows::Win32::Foundation::{BOOL, RECT};
use windows::Win32::Graphics::DirectWrite::{
    DWriteCreateFactory, IDWriteFactory, IDWriteInlineObject, IDWritePixelSnapping_Impl, IDWriteTextLayout,
    IDWriteTextRenderer, IDWriteTextRenderer_Impl, DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL,
    DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT, DWRITE_GLYPH_RUN, DWRITE_GLYPH_RUN_DESCRIPTION, DWRITE_MATRIX,
    DWRITE_MEASURING_MODE, DWRITE_RENDERING_MODE_CLEARTYPE_NATURAL_SYMMETRIC, DWRITE_STRIKETHROUGH,
    DWRITE_TEXTURE_ALIASED_1x1, DWRITE_TEXTURE_CLEARTYPE_3x1, DWRITE_TEXT_METRICS, DWRITE_UNDERLINE,
    DWRITE_WORD_WRAPPING_NO_WRAP,
};

const MAX_GLYPH_MASK_DIM: usize = 4096;
const MAX_GLYPH_MASK_BYTES: usize = 16 * 1024 * 1024;
const MAX_FONT_PX: u32 = 256;
const MAX_TEXT_BYTES: usize = 1024;

/// Truncate `s` to at most `max_bytes` on a valid UTF-8 char boundary without panicking.
fn truncate_utf8_safe(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    s.get(..end).unwrap_or("")
}

fn checked_rect_wh(r: RECT) -> Option<(usize, usize)> {
    let w = (r.right as i64).checked_sub(r.left as i64)?;
    let h = (r.bottom as i64).checked_sub(r.top as i64)?;
    if w <= 0 || h <= 0 || w > MAX_GLYPH_MASK_DIM as i64 || h > MAX_GLYPH_MASK_DIM as i64 {
        return None;
    }
    Some((w as usize, h as usize))
}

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
        _effect: Option<&windows::core::IUnknown>,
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
                    let Some((bw, bh)) = checked_rect_wh(r) else {
                        return Ok(());
                    };
                    let Some(buf_len) = bw.checked_mul(bh).filter(|&n| n <= MAX_GLYPH_MASK_BYTES) else {
                        return Ok(());
                    };
                    let mut buf = vec![0u8; buf_len];
                    if analysis.CreateAlphaTexture(DWRITE_TEXTURE_ALIASED_1x1, &r, &mut buf).is_err() {
                        return Ok(());
                    }
                    let mut c = self.canvas.lock().unwrap_or_else(|e| e.into_inner());
                    for py in 0..bh {
                        let dy = r.top.saturating_add(py as i32);
                        if dy < 0 || dy >= c.h as i32 {
                            continue;
                        }
                        for px in 0..bw {
                            let dx = r.left.saturating_add(px as i32);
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

            let Some((bw, bh)) = checked_rect_wh(bounds) else {
                return Ok(());
            };
            let Some(rgb_len) = bw
                .checked_mul(bh)
                .and_then(|n| n.checked_mul(3))
                .filter(|&n| n <= MAX_GLYPH_MASK_BYTES)
            else {
                return Ok(());
            };
            let mut rgb = vec![0u8; rgb_len];
            if analysis.CreateAlphaTexture(DWRITE_TEXTURE_CLEARTYPE_3x1, &bounds, &mut rgb).is_err() {
                return Ok(());
            }

            let mut c = self.canvas.lock().unwrap_or_else(|e| e.into_inner());
            let cw = c.w as i32;
            let ch = c.h as i32;
            for py in 0..bh {
                let dy = bounds.top.saturating_add(py as i32);
                if dy < 0 || dy >= ch {
                    continue;
                }
                for px in 0..bw {
                    let dx = bounds.left.saturating_add(px as i32);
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

const DEFAULT_MAX_TEXT_CACHE: usize = 96;

struct TextCacheEntry {
    face: String,
    text: String,
    px: u32,
    weight: i32,
    grayscale_only: bool,
    mask: GlyphMask,
    last_tick: u64,
}

impl TextCacheEntry {
    #[inline]
    fn matches(&self, face: &str, text: &str, px: u32, weight: i32, grayscale_only: bool) -> bool {
        self.px == px
            && self.weight == weight
            && self.grayscale_only == grayscale_only
            && self.text == text
            && self.face == face
    }
}

fn text_cache_hash(face: &str, text: &str, px: u32, weight: i32, grayscale_only: bool) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    face.hash(&mut h);
    text.hash(&mut h);
    px.hash(&mut h);
    weight.hash(&mut h);
    grayscale_only.hash(&mut h);
    h.finish()
}

pub struct DirectWriteCache {
    buckets: HashMap<u64, Vec<TextCacheEntry>>,
    count: usize,
    tick: u64,
    max_entries: usize,
}

impl Default for DirectWriteCache {
    fn default() -> Self {
        Self::with_capacity(DEFAULT_MAX_TEXT_CACHE)
    }
}

impl DirectWriteCache {
    pub fn with_capacity(max_entries: usize) -> Self {
        Self {
            buckets: HashMap::new(),
            count: 0,
            tick: 0,
            max_entries: max_entries.max(32),
        }
    }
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

    /// Evict cold entries (e.g. after closing a flyout) while keeping hot dock/tray glyphs warm.
    pub fn trim_to(&mut self, max_keep: usize) {
        if self.count <= max_keep {
            return;
        }
        if max_keep == 0 {
            self.buckets.clear();
            self.buckets.shrink_to_fit();
            self.count = 0;
            return;
        }
        let mut ages: Vec<u64> = Vec::with_capacity(self.count);
        for bucket in self.buckets.values() {
            for e in bucket {
                ages.push(e.last_tick);
            }
        }
        if ages.is_empty() {
            self.count = 0;
            return;
        }
        ages.sort_unstable();
        let cutoff = ages[ages.len().saturating_sub(max_keep)];
        let mut new_count = 0usize;
        self.buckets.retain(|_, bucket| {
            bucket.retain(|e| e.last_tick >= cutoff);
            new_count += bucket.len();
            !bucket.is_empty()
        });
        self.count = new_count;
        self.buckets.shrink_to_fit();
    }

    fn get_with_face(
        &mut self,
        face: &str,
        text: &str,
        px: u32,
        weight: i32,
        grayscale_only: bool,
    ) -> Option<GlyphMask> {
        let text = truncate_utf8_safe(text, MAX_TEXT_BYTES);
        if text.is_empty() {
            return None;
        }
        let px = px.clamp(9, MAX_FONT_PX);
        self.tick = self.tick.wrapping_add(1);
        let now_tick = self.tick;
        let hash = text_cache_hash(face, text, px, weight, grayscale_only);
        if let Some(bucket) = self.buckets.get_mut(&hash) {
            if let Some(entry) = bucket
                .iter_mut()
                .find(|e| e.matches(face, text, px, weight, grayscale_only))
            {
                entry.last_tick = now_tick;
                return Some(entry.mask.clone());
            }
        }
        if self.count >= self.max_entries {
            self.trim_to(self.max_entries / 2);
        }
        let mask = rasterize_uncached(face, text, px, weight, grayscale_only)?;
        self.buckets.entry(hash).or_default().push(TextCacheEntry {
            face: face.to_string(),
            text: text.to_string(),
            px,
            weight,
            grayscale_only,
            mask: mask.clone(),
            last_tick: now_tick,
        });
        self.count += 1;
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

    let safe_pad = |v: f32| -> i32 {
        if v.is_finite() {
            (v.clamp(0.0, 4.0).ceil() as i32).saturating_add(1).clamp(0, 4)
        } else {
            1
        }
    };
    let pad_l = safe_pad(overhang.left);
    let pad_r = safe_pad(overhang.right);
    let pad_y = safe_pad(overhang.top.max(overhang.bottom));

    let raw_w = metrics.widthIncludingTrailingWhitespace.max(metrics.width);
    let raw_h = metrics.height;
    if !raw_w.is_finite() || !raw_h.is_finite() {
        return None;
    }
    let base_w = raw_w.ceil().clamp(1.0, MAX_GLYPH_MASK_DIM as f32) as usize;
    let base_h = raw_h.ceil().clamp(1.0, MAX_GLYPH_MASK_DIM as f32) as usize;
    let w = (base_w + pad_l as usize + pad_r as usize).clamp(1, MAX_GLYPH_MASK_DIM);
    let h = (base_h + pad_y as usize * 2).clamp(1, MAX_GLYPH_MASK_DIM);
    let byte_len = w
        .checked_mul(h)?
        .checked_mul(4)
        .filter(|&n| n <= MAX_GLYPH_MASK_BYTES)?;

    let canvas = Arc::new(Mutex::new(MaskCanvas {
        w,
        h,
        bgra: vec![0u8; byte_len],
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

    let bgra = std::mem::take(&mut canvas.lock().unwrap_or_else(|e| e.into_inner()).bgra);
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
        let max_a = zh.bgra.as_chunks::<4>().0.iter().map(|p| p[3]).max().unwrap_or(0);
        assert!(max_a >= 200, "expected crisp solid core, got {max_a}");

        let clk = cache.get_or_rasterize("16:18", 19, 600).expect("clock glyph");
        assert!(clk.w >= 30 && clk.h >= 14);
        assert!(clk.bgra.as_chunks::<4>().0.iter().any(|p| p[0] != p[2]), "expected RGB subpixel coverage");
        let _ = cache.get_or_rasterize("2026/12/31", 11, 400).expect("date glyph");
        let _ = cache.get_or_rasterize("Wi-Fi", 12, 500).expect("wifi glyph");
        cache.trim_to(2);
        assert!(cache.count <= 2);
        // Regression test: trim_to(0) must clear without panicking on ages[ages.len()]
        cache.trim_to(0);
        assert_eq!(cache.count, 0);
        assert!(cache.buckets.is_empty());
    }

    #[test]
    fn checked_rect_wh_rejects_inverted_and_oversized_rects() {
        assert!(checked_rect_wh(RECT { left: 10, top: 0, right: 10, bottom: 5 }).is_none());
        assert!(checked_rect_wh(RECT { left: i32::MIN, top: 0, right: i32::MAX, bottom: 5 }).is_none());
        assert!(checked_rect_wh(RECT { left: 0, top: 0, right: MAX_GLYPH_MASK_DIM as i32 + 1, bottom: 1 }).is_none());
        assert_eq!(checked_rect_wh(RECT { left: 0, top: 0, right: 1, bottom: 1 }), Some((1, 1)));
        assert_eq!(checked_rect_wh(RECT { left: -4, top: -2, right: 12, bottom: 14 }), Some((16, 16)));
    }

    #[test]
    fn truncate_utf8_safe_handles_multibyte_chinese_emoji_and_huge_strings() {
        assert_eq!(truncate_utf8_safe("", 10), "");
        assert_eq!(truncate_utf8_safe("中文🚀测试", 0), "");
        assert_eq!(truncate_utf8_safe("中文🚀测试", 2), "");
        assert_eq!(truncate_utf8_safe("中文🚀测试", 3), "中");
        assert_eq!(truncate_utf8_safe("中文🚀测试", 9), "中文");
        assert_eq!(truncate_utf8_safe("中文🚀测试", 10), "中文🚀");
        let huge = "中🚀".repeat(500);
        let capped = truncate_utf8_safe(&huge, MAX_TEXT_BYTES);
        assert!(capped.len() <= MAX_TEXT_BYTES);
        assert!(capped.len() >= MAX_TEXT_BYTES - 4);
    }

    #[test]
    fn cache_trim_to_enforces_bounds_deterministically() {
        let mut cache = DirectWriteCache::with_capacity(40);
        for i in 0..50u64 {
            let mask = GlyphMask {
                key: i,
                w: 4,
                h: 4,
                bgra: Arc::new(vec![0u8; 64]),
            };
            cache.buckets.entry(i).or_default().push(TextCacheEntry {
                face: "Segoe UI".to_string(),
                text: format!("entry_{i}"),
                px: 12,
                weight: 400,
                grayscale_only: false,
                mask,
                last_tick: i + 1,
            });
            cache.count += 1;
        }
        cache.trim_to(10);
        assert_eq!(cache.count, 10);
        cache.trim_to(0);
        assert_eq!(cache.count, 0);
        assert!(cache.buckets.is_empty());
    }
}
