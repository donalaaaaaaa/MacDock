//! Drawing helpers: the layered-window surface, rounded rects, the wallpaper frost and GDI text masks.
//! Everything is premultiplied BGRA, the layout UpdateLayeredWindow wants, so tiny-skia renders straight
//! into the DIB with no copy. Colours are given as (b, g, r, a) for that reason.

use std::ffi::c_void;
use std::mem::size_of;
use std::ptr::null_mut;

use tiny_skia::{IntSize, Path, PathBuilder, Pixmap};
use windows::core::{Interface, PCWSTR};
use windows::Win32::Foundation::{BOOL, COLORREF, GENERIC_READ, HWND, LPARAM, RECT, SIZE};
use windows::Win32::Storage::Xps::{PrintWindow, PRINT_WINDOW_FLAGS};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
use windows::Win32::UI::WindowsAndMessaging::{
    DrawIconEx, HICON, DI_NORMAL, EnumWindows, GetClassNameW, GetWindowRect, IsWindowVisible, SystemParametersInfoW, SPI_GETDESKWALLPAPER, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
};

use crate::shell::wide;

/// A top-down 32 bpp DIB selected into a memory DC.
pub struct Surface {
    dc: HDC,
    bmp: HBITMAP,
    old: HGDIOBJ,
    bits: *mut u8,
    pub w: u32,
    pub h: u32,
}

pub use crate::anim::reveal;

impl Surface {
    pub fn new(w: u32, h: u32) -> Option<Surface> {
        if w == 0 || h == 0 || w.checked_mul(h)?.checked_mul(4)? > i32::MAX as u32 { return None; }
        unsafe {
            let dc = CreateCompatibleDC(HDC::default());
            if dc.is_invalid() { return None; }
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
            let Ok(bmp) = CreateDIBSection(dc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0) else {
                let _ = DeleteDC(dc);
                return None;
            };
            let old = SelectObject(dc, bmp);
            if old.is_invalid() || bits.is_null() {
                let _ = DeleteDC(dc);
                let _ = DeleteObject(bmp);
                return None;
            }
            Some(Surface { dc, bmp, old, bits: bits as *mut u8, w, h })
        }
    }

    pub(crate) fn dc(&self) -> HDC { self.dc }

    pub fn bytes(&mut self) -> &mut [u8] {
        let len = (self.w * self.h * 4) as usize;
        unsafe { std::slice::from_raw_parts_mut(self.bits, len) }
    }
}

/// What is on screen at (x, y, w, h) right now (screen px), opaque.
pub fn capture_screen(x: i32, y: i32, w: u32, h: u32) -> Option<Pixmap> {
    let mut sf = Surface::new(w, h)?;
    unsafe {
        let sdc = GetDC(HWND::default());
        let ok = BitBlt(sf.dc, 0, 0, w as i32, h as i32, sdc, x, y, SRCCOPY | CAPTUREBLT);
        ReleaseDC(HWND::default(), sdc);
        ok.ok()?;
    }
    let mut v = sf.bytes().to_vec();
    for p in v.chunks_exact_mut(4) {
        p[3] = 255;
    }
    Pixmap::from_vec(v, IntSize::from_wh(w, h)?)
}

impl Drop for Surface {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.old);
            let _ = DeleteObject(self.bmp);
            let _ = DeleteDC(self.dc);
        }
    }
}

pub fn rrect(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<Path> {
    let r = r.min(w / 2.0).min(h / 2.0).max(0.0);
    let k = r * 0.447_715; // r * (1 - 0.5523), cubic control offset from the corner
    let mut p = PathBuilder::new();
    p.move_to(x + r, y);
    p.line_to(x + w - r, y);
    p.cubic_to(x + w - k, y, x + w, y + k, x + w, y + r);
    p.line_to(x + w, y + h - r);
    p.cubic_to(x + w, y + h - k, x + w - k, y + h, x + w - r, y + h);
    p.line_to(x + r, y + h);
    p.cubic_to(x + k, y + h, x, y + h - k, x, y + h - r);
    p.line_to(x, y + r);
    p.cubic_to(x, y + k, x + k, y, x + r, y);
    p.close();
    p.finish()
}

pub(crate) fn has_rgb(bytes: &[u8]) -> bool {
    bytes.chunks_exact(4).any(|p| p[0] | p[1] | p[2] != 0)
}

#[test]
fn blank_capture_ignores_alpha_but_preserves_dark_detail() {
    assert!(!has_rgb(&[0, 0, 0, 255, 0, 0, 0, 0]));
    for i in 0..3 {
        let mut pixels = [0; 128];
        pixels[124 + i] = 1;
        assert!(has_rgb(&pixels));
    }
}


mod d3d;
mod font;
mod image;
mod wallpaper;

pub use d3d::{d3d, d3d_epoch, reset_d3d, try_upgrade_warp, with_d3d, with_d3d_if_same};
pub use font::{
    clear_panel_text, interface_fonts, load_fonts, measure, panel_text,
    release_idle_caches, resolve_font, set_interface_font, smooth_text_width, text_ex, ui_face, Font, ICONS,
};
pub use image::{
    adaptive_tray_icon, icon_pixmap, icon_pixmap_native, image_bytes, image_file,
    resize_area, resize_lanczos3, shrink,
};
pub(crate) use image::icon_reflection;
pub use wallpaper::{forget_desktop, wallpaper, wallpaper_band, wallpaper_probe, wallpaper_sig};

/// Soft shadow of a path: the shape filled in `rgba` (straight r, g, b, a), blurred by `radius` px.
/// Returns the shadow pixmap and its top-left in the path's coordinate space (both in pixels).
pub fn shadow(path: &Path, radius: f32, rgba: (u8, u8, u8, u8)) -> Option<(Pixmap, f32, f32)> {
    let b = path.bounds();
    let pad = (radius * 2.0).ceil() + 2.0;
    let (ox, oy) = (b.left() - pad, b.top() - pad);
    let (w, h) = ((b.width() + pad * 2.0).ceil() as u32, (b.height() + pad * 2.0).ceil() as u32);
    let mut pm = Pixmap::new(w.max(1), h.max(1))?;
    let mut paint = tiny_skia::Paint::default();
    paint.anti_alias = true;
    paint.set_color(tiny_skia::Color::from_rgba8(rgba.2, rgba.1, rgba.0, rgba.3));
    pm.fill_path(path, &paint, tiny_skia::FillRule::Winding, tiny_skia::Transform::from_translate(-ox, -oy), None);
    blur(&mut pm, radius);
    Some((pm, ox, oy))
}

/// `src` over `dst` at (x, y), premultiplied; opaque pixels are copied straight.
pub fn blit_over(dst: &mut tiny_skia::PixmapMut, src: &Pixmap, x: i32, y: i32) {
    let (dw, dh, sw, sh) = (dst.width() as i32, dst.height() as i32, src.width() as i32, src.height() as i32);
    let (x0, x1) = (x.max(0), (x + sw).min(dw));
    if x0 >= x1 {
        return;
    }
    let sd = src.data();
    let dd = dst.data_mut();
    for sy in 0..sh {
        let ty = y + sy;
        if ty < 0 || ty >= dh {
            continue;
        }
        let s = &sd[((sy * sw + (x0 - x)) * 4) as usize..((sy * sw + (x1 - x)) * 4) as usize];
        let d = &mut dd[((ty * dw + x0) * 4) as usize..((ty * dw + x1) * 4) as usize];
        over_sparse(d, s);
    }
}

/// `src` over `dst` (same size, premultiplied): fast when `src` is mostly empty, like the layer of icons over the dock glass.
pub fn over_sparse(dst: &mut [u8], src: &[u8]) {
    for (d, s) in dst.chunks_exact_mut(4).zip(src.chunks_exact(4)) {
        let a = s[3] as u32;
        if a == 0 {
            continue;
        }
        if a == 255 {
            d.copy_from_slice(s);
            continue;
        }
        let k = 255 - a;
        for i in 0..4 {
            d[i] = (s[i] as u32 + (d[i] as u32 * k + 127) / 255) as u8;
        }
    }
}

/// A box blur run three times each way (close to a gaussian of about `radius`). Outside the picture counts as
/// transparent. The vertical passes walk whole rows with one sum per byte, so they read memory in order and
/// vectorize; the sums are divided by a multiply. About 4x faster than one window per column (6 Dec 2026).
pub fn blur(pm: &mut Pixmap, radius: f32) {
    let r = ((radius / 2.0) * 0.9).round().max(1.0) as usize;
    let (w, h) = (pm.width() as usize, pm.height() as usize);
    let data = pm.data_mut();
    let mut tmp = vec![0u8; data.len()];
    for _ in 0..3 {
        box_h(data, &mut tmp, w, h, r);
        box_v(&tmp, data, w, h, r);
    }
}

/// `a / div` as `(a * inv) >> 24`, exact for every sum of at most 255 * div when div < 256 (div^2 * 255 < 2^24).
fn box_div(div: u32) -> Option<u32> {
    (div < 256).then(|| (1u32 << 24).div_ceil(div))
}

fn box_h(src: &[u8], dst: &mut [u8], w: usize, h: usize, r: usize) {
    let div = (2 * r + 1) as u32;
    let inv = box_div(div);
    let q = |a: u32| match inv {
        Some(k) => ((a * k) >> 24) as u8,
        None => (a / div) as u8,
    };
    for (row, out) in src.chunks_exact(w * 4).zip(dst.chunks_exact_mut(w * 4)).take(h) {
        let px = |i: usize| -> [u32; 4] { [row[i * 4] as u32, row[i * 4 + 1] as u32, row[i * 4 + 2] as u32, row[i * 4 + 3] as u32] };
        let mut acc = [0u32; 4];
        for i in 0..=r.min(w - 1) {
            let p = px(i);
            for c in 0..4 {
                acc[c] += p[c];
            }
        }
        for i in 0..w {
            for c in 0..4 {
                out[i * 4 + c] = q(acc[c]);
            }
            if i + r + 1 < w {
                let p = px(i + r + 1);
                for c in 0..4 {
                    acc[c] += p[c];
                }
            }
            if i >= r {
                let p = px(i - r);
                for c in 0..4 {
                    acc[c] -= p[c];
                }
            }
        }
    }
}

fn box_v(src: &[u8], dst: &mut [u8], w: usize, h: usize, r: usize) {
    let stride = w * 4;
    let div = (2 * r + 1) as u32;
    let mut acc = vec![0u32; stride];
    let add = |acc: &mut [u32], y: usize| {
        for (a, &s) in acc.iter_mut().zip(&src[y * stride..][..stride]) {
            *a += s as u32;
        }
    };
    let sub = |acc: &mut [u32], y: usize| {
        for (a, &s) in acc.iter_mut().zip(&src[y * stride..][..stride]) {
            *a -= s as u32;
        }
    };
    for y in 0..=r.min(h - 1) {
        add(&mut acc, y);
    }
    for y in 0..h {
        let out = &mut dst[y * stride..][..stride];
        match box_div(div) {
            Some(k) => {
                for (o, &a) in out.iter_mut().zip(&acc) {
                    *o = ((a * k) >> 24) as u8;
                }
            }
            None => {
                for (o, &a) in out.iter_mut().zip(&acc) {
                    *o = (a / div) as u8;
                }
            }
        }
        if y + r + 1 < h {
            add(&mut acc, y + r + 1);
        }
        if y >= r {
            sub(&mut acc, y - r);
        }
    }
}

/// Fast normalized backdrop luminance (0.0..=1.0) over `(x, y, w, h)` in BGRA `Pixmap`.
pub fn backdrop_luma(pm: &Pixmap, x: i32, y: i32, w: i32, h: i32) -> f32 {
    let (pw, ph) = (pm.width() as i32, pm.height() as i32);
    if pw <= 0 || ph <= 0 {
        return 0.0;
    }
    let x0 = x.clamp(0, pw - 1);
    let y0 = y.clamp(0, ph - 1);
    let x1 = (x + w).clamp(x0 + 1, pw);
    let y1 = (y + h).clamp(y0 + 1, ph);
    let step_x = ((x1 - x0) / 16).max(1);
    let step_y = ((y1 - y0) / 16).max(1);
    let data = pm.data();
    let (mut sum, mut count) = (0.0f32, 0u32);
    let mut sy = y0;
    while sy < y1 {
        let mut sx = x0;
        while sx < x1 {
            let o = ((sy * pw + sx) * 4) as usize;
            // BGRA byte order: B=0, G=1, R=2
            sum += 0.0722 * data[o] as f32 + 0.7152 * data[o + 1] as f32 + 0.2126 * data[o + 2] as f32;
            count += 1;
            sx += step_x;
        }
        sy += step_y;
    }
    if count == 0 {
        0.0
    } else {
        (sum / (count as f32 * 255.0)).clamp(0.0, 1.0)
    }
}

