//! Font resolution, GDI measurement/fallback rasterization, and thread-local text mask caches.

use super::*;

/// Text style for [`text_ex`].
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Font {
    pub face: &'static str,
    pub px: i32,
    pub weight: i32,
}

const UI: &str = "Segoe UI Variable Text";
static INTERFACE_FACE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

pub fn interface_fonts() -> &'static [String] {
    static FAMILIES: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    FAMILIES.get_or_init(|| {
        unsafe extern "system" fn collect(font: *const LOGFONTW, _: *const TEXTMETRICW, _: u32, data: LPARAM) -> i32 {
            let face = &(*font).lfFaceName;
            let end = face.iter().position(|&c| c == 0).unwrap_or(face.len());
            let name = String::from_utf16_lossy(&face[..end]);
            if !name.is_empty() && !name.starts_with('@') {
                (*(data.0 as *mut Vec<String>)).push(name);
            }
            1
        }
        let mut fonts = Vec::<String>::new();
        unsafe {
            let dc = GetDC(HWND::default());
            if !dc.0.is_null() {
                let query = LOGFONTW { lfCharSet: DEFAULT_CHARSET, ..Default::default() };
                EnumFontFamiliesExW(dc, &query, Some(collect), LPARAM((&mut fonts as *mut Vec<String>) as isize), 0);
                ReleaseDC(HWND::default(), dc);
            }
        }
        fonts.sort_unstable();
        fonts.dedup();
        fonts.insert(0, "auto".into());
        fonts
    })
}

pub fn interface_font_index(face: &str) -> usize {
    interface_fonts().iter().position(|name| name == face).unwrap_or(0)
}

pub fn set_interface_font(face: &str) {
    let index = if face == "auto" { 0 } else { interface_font_index(face) };
    INTERFACE_FACE.store(index, std::sync::atomic::Ordering::Relaxed);
}

// Load the two OFL fonts for this process only. Keep the user's explicit
// font selection and all symbol fonts untouched.
static PRIVATE_FONTS: std::sync::OnceLock<(bool, bool)> = std::sync::OnceLock::new();

pub fn load_fonts() {
    PRIVATE_FONTS.get_or_init(|| {
        let add = |file: &str| {
            let Ok(mut path) = std::env::current_exe() else { return false };
            path.pop();
            path.push("fonts");
            path.push(file);
            let face = wide(&path.to_string_lossy());
            unsafe { AddFontResourceExW(PCWSTR(face.as_ptr()), FONT_RESOURCE_CHARACTERISTICS(FR_PRIVATE.0 | FR_NOT_ENUM.0), None) > 0 }
        };
        let base = (add("Inter.ttf"), add("SourceHanSansCN-Regular.otf"));
        base
    });
}

fn text_face(s: &str, mut f: Font) -> Font {
    if INTERFACE_FACE.load(std::sync::atomic::Ordering::Relaxed) != 0 || f.face != ui_face() { return f; }
    let has_inter = PRIVATE_FONTS.get().is_some_and(|&(latin, _)| latin) || crate::dwrite::has_inter();
    if has_inter && s.is_ascii() {
        f.face = "Inter";
    }
    f
}

/// Resolve the actual font face used for `s` (Inter for ASCII, Microsoft YaHei UI for CJK,
/// or the user's explicit interface font).
pub fn resolve_font(s: &str, f: Font) -> Font {
    text_face(s, f)
}

pub fn ui_face() -> &'static str {
    match INTERFACE_FACE.load(std::sync::atomic::Ordering::Relaxed) {
        0 if crate::i18n::lang() == crate::i18n::Lang::ZhCn => "Microsoft YaHei UI",
        0 => UI,
        i => &interface_fonts()[i],
    }
}
pub const ICONS: &str = "Segoe Fluent Icons";

/// Measure text in pixels without rasterizing it.
/// Text is drawn and measured over and over with the same strings (every frame of an animation, every
/// redraw of a panel), and each GDI round trip makes a font, a DC and a bitmap; so both are remembered.
/// Per thread, and dropped wholesale when they grow past their cap (rendered text is kept smaller: RAM matters).
const TEXT_CACHE_MAX: usize = 3000;
const TEXT_PIX_MAX: usize = 320;
pub fn clear_panel_text(){
    MEASURED.with(|m|m.borrow_mut().clear());
    RENDERED.with(|m|m.borrow_mut().clear());
    crate::dwrite::clear_caches();
}

thread_local! {
    static MEASURED: std::cell::RefCell<std::collections::HashMap<(String, Font), (i32, i32)>> = Default::default();
    static RENDERED: std::cell::RefCell<std::collections::HashMap<(String, Font, (u8, u8, u8), u8), Option<Pixmap>>> = Default::default();
}

pub fn measure(s: &str, f: Font) -> (i32, i32) {
    let f = text_face(s, f);
    let key = (s.to_string(), f);
    if let Some(v) = MEASURED.with(|m| m.borrow().get(&key).copied()) {
        return v;
    }
    let v = measure_gdi(s, f);
    MEASURED.with(|m| {
        let mut m = m.borrow_mut();
        if m.len() > TEXT_CACHE_MAX {
            let drop_n = m.len() / 2;
            let keys: Vec<_> = m.keys().take(drop_n).cloned().collect();
            for k in keys {
                m.remove(&k);
            }
        }
        m.insert(key, v);
    });
    v
}

fn measure_gdi(s: &str, f: Font) -> (i32, i32) {
    unsafe {
        let dc = CreateCompatibleDC(HDC::default());
        let font = make_font(f);
        let old = SelectObject(dc, font);
        let ws: Vec<u16> = s.encode_utf16().collect();
        let mut sz = SIZE::default();
        let _ = GetTextExtentPoint32W(dc, &ws, &mut sz);
        SelectObject(dc, old);
        let _ = DeleteObject(font);
        let _ = DeleteDC(dc);
        (sz.cx, sz.cy)
    }
}

unsafe fn make_font(f: Font) -> HFONT {
    let face = wide(f.face);
    CreateFontW(
        -f.px, 0, 0, 0, f.weight, 0, 0, 0,
        DEFAULT_CHARSET.0 as u32, OUT_DEFAULT_PRECIS.0 as u32, CLIP_DEFAULT_PRECIS.0 as u32, ANTIALIASED_QUALITY.0 as u32,
        (DEFAULT_PITCH.0 as u32) | (FF_DONTCARE.0 as u32),
        PCWSTR(face.as_ptr()),
    )
}

/// High-clarity separable Lanczos-3 resampler for premultiplied BGRA icons.
/// Produces noticeably crisper icon edges than bilinear/box mipmaps at 150% DPI.
/// Text in a colour (r, g, b) as a premultiplied BGRA pixmap, sized to the text's cell.
pub fn text_ex(s: &str, f: Font, rgb: (u8, u8, u8)) -> Option<Pixmap> {
    cached_text(s, f, rgb, 1)
}

/// Font is already measured at twice the target size. Cache the final
/// coverage mask so panel animations never resample the glyphs again.
pub fn panel_text(s:&str, doubled:Font, rgb:(u8,u8,u8))->Option<Pixmap> {
    cached_text(s,doubled,rgb,3)
}

#[cfg(test)]
pub fn smooth_text(s: &str, f: Font) -> Option<Pixmap> {
    cached_text(s, f, (255, 255, 255), 2)
}

pub fn smooth_text_width(s: &str, f: Font) -> f64 {
    f64::from(measure(s, Font { px: f.px * 2, ..f }).0) / 2.0
}

fn cached_text(s: &str, f: Font, rgb: (u8, u8, u8), smooth: u8) -> Option<Pixmap> {
    if s.is_empty() {
        return None;
    }
    let f = text_face(s, f);
    let key = (s.to_string(), f, rgb, smooth);
    if let Some(v) = RENDERED.with(|m| m.borrow().get(&key).cloned()) {
        return v;
    }
    let v = if smooth==3 {
        let mask=text_gdi(s,f,rgb)?;
        let stride=mask.width() as usize;
        let mut out=Pixmap::new(mask.width().div_ceil(2),mask.height().div_ceil(2))?;
        let pitch=out.width() as usize;
        for (i,p) in out.data_mut().chunks_exact_mut(4).enumerate(){
            let (x,y)=(2*(i%pitch),2*(i/pitch));
            let mut sum=0;
            for row in y..(y+2).min(mask.height() as usize) {
                for col in x..(x+2).min(stride) {
                    sum+=mask.data()[(row*stride+col)*4+3] as i32;
                }
            }
            let a=(sum+2)/4;
            // Steepen the coverage curve without a halo outside the glyph.
            let a=(a+(a-98)*a*(255-a)/if f.px<=34 {36000}else{64000}).clamp(0,255) as u32;
            p.copy_from_slice(&[(rgb.2 as u32*a/255) as u8,(rgb.1 as u32*a/255) as u8,(rgb.0 as u32*a/255) as u8,a as u8]);
        }
        Some(out)
    } else if smooth==2 {
        let mask = text_gdi(s, Font { px: f.px * 2, ..f }, rgb)?;
        let mut out = Pixmap::new(mask.width().div_ceil(2), mask.height().div_ceil(2))?;
        let paint = tiny_skia::PixmapPaint { quality: tiny_skia::FilterQuality::Bilinear, ..Default::default() };
        out.draw_pixmap(0, 0, mask.as_ref(), &paint, tiny_skia::Transform::from_scale(0.5, 0.5), None);
        // Restore contrast after 2x coverage filtering. Keep premultiplied
        // white edges neutral on transparent surfaces at fractional DPI.
        if rgb == (255, 255, 255) && f.px <= 24 && matches!(f.face, "Inter" | "Microsoft YaHei UI" | "Source Han Sans CN") {
            for p in out.data_mut().chunks_exact_mut(4) {
                let a = p[3] as i32;
                let sharpen = (a - 112) * a * (255 - a) / 65536;
                p.fill((a + sharpen).clamp(0, 255) as u8);
            }
        }
        Some(out)
    } else {
        text_gdi(s, f, rgb)
    };
    RENDERED.with(|m| {
        let mut m = m.borrow_mut();
        const LIMIT:usize=3*1024*1024;
        let bytes=|p:&Option<Pixmap>|p.as_ref().map_or(0,|p|p.data().len());
        if bytes(&v)>LIMIT/4 {return;}
        if m.len() >= TEXT_PIX_MAX || m.values().map(bytes).sum::<usize>()+bytes(&v)>LIMIT {
            let drop_n = (m.len() / 2).max(1);
            let keys: Vec<_> = m.keys().take(drop_n).cloned().collect();
            for k in keys {
                m.remove(&k);
            }
        }
        m.insert(key, v.clone());
    });
    v
}

fn text_gdi(s: &str, f: Font, rgb: (u8, u8, u8)) -> Option<Pixmap> {
    unsafe {
        let dc = CreateCompatibleDC(HDC::default());
        let font = make_font(f);
        let old_font = SelectObject(dc, font);
        let ws: Vec<u16> = s.encode_utf16().collect();
        let mut sz = SIZE::default();
        let _ = GetTextExtentPoint32W(dc, &ws, &mut sz);
        let (w, h) = (sz.cx.max(1) as u32 + 2, sz.cy.max(1) as u32);
        let mut result = None;
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w as i32,
                biHeight: -(h as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut c_void = null_mut();
        if let Ok(bmp) = CreateDIBSection(dc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
            let old_bmp = SelectObject(dc, bmp);
            SetTextColor(dc, COLORREF(0x00FF_FFFF));
            SetBkMode(dc, TRANSPARENT);
            let _ = TextOutW(dc, 0, 0, &ws);
            let _ = GdiFlush();
            let src = std::slice::from_raw_parts(bits as *const u8, (w * h * 4) as usize);
            let mut v = vec![0u8; src.len()];
            let (r, g, b) = (rgb.0 as u32, rgb.1 as u32, rgb.2 as u32);
            for (d, s) in v.chunks_exact_mut(4).zip(src.chunks_exact(4)) {
                let a = s[0].max(s[1]).max(s[2]) as u32;
                d.copy_from_slice(&[(b * a / 255) as u8, (g * a / 255) as u8, (r * a / 255) as u8, a as u8]);
            }
            result = Pixmap::from_vec(v, IntSize::from_wh(w, h).unwrap());
            SelectObject(dc, old_bmp);
            let _ = DeleteObject(bmp);
        }
        SelectObject(dc, old_font);
        let _ = DeleteObject(font);
        let _ = DeleteDC(dc);
        result
    }
}


/// Drop unused thread-local text caches when transient surfaces close.
pub fn release_idle_caches() {
    RENDERED.with(|slot| {
        let mut images = slot.borrow_mut();
        if images.values().flatten().map(|p| p.data().len()).sum::<usize>() > 512*1024 {
            images.clear();
        }
    });
}


#[cfg(test)]
mod smooth_text_tests {
    use super::*;

    #[test]
    fn measured_menu_width_matches_filtered_glyphs() {
        for px in [14, 18, 21, 28] {
            for label in ["编辑", "Microsoft Edge", "Ctrl+Shift+S"] {
                let font = Font { face: "Microsoft YaHei UI", px, weight: 400 };
                let img = smooth_text(label, font).unwrap();
                // The GDI bitmap includes two padding pixels before downsampling.
                assert_eq!(img.width(), smooth_text_width(label, font).ceil() as u32 + 1);
                assert!(img.data().chunks_exact(4).any(|p| p[3] > 0 && p[3] < 255));
            }
        }
    }
}
