//! 1:1 native desktop wallpaper strip capture + luminance evaluation for adaptive Liquid Glass.

use std::ffi::c_void;

use tiny_skia::{IntSize, Pixmap};
use windows::core::{Interface, BOOL, PCWSTR};
use windows::Win32::Foundation::{GENERIC_READ, HWND, LPARAM, RECT};
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GdiFlush, GetDC, GetSysColor, ReleaseDC,
    SelectObject, BITMAPINFO, BITMAPINFOHEADER, COLOR_BACKGROUND, DIB_RGB_COLORS, SRCCOPY,
};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_WICPixelFormat32bppPBGRA, IWICBitmapSource, IWICImagingFactory,
    WICBitmapDitherTypeNone, WICBitmapInterpolationModeHighQualityCubic, WICBitmapPaletteTypeCustom,
    WICDecodeMetadataCacheOnDemand, WICRect,
};
use windows::Win32::Storage::Xps::{PrintWindow, PRINT_WINDOW_FLAGS};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClassNameW, GetWindowRect, IsHungAppWindow, IsWindowVisible, SystemParametersInfoW,
    SPI_GETDESKWALLPAPER, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
};

const MAX_WALLPAPER_DIM: u32 = 16_384;
const MAX_WALLPAPER_PIXELS: usize = 64_000_000;

struct ComGuard(bool);

impl ComGuard {
    fn init_sta() -> Self {
        let ok = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_ok();
        Self(ok)
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe {
                CoUninitialize();
            }
        }
    }
}

pub struct WallpaperStrip {
    pub pixmap: Pixmap,
    pub origin_x: i32,
    pub origin_y: i32,
    pub avg_luma: f32,
}

impl WallpaperStrip {
    /// True if the wallpaper behind the bottom strip is dark enough that light ink looks crispest.
    pub fn is_dark(&self) -> bool {
        self.avg_luma < 0.48
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn has_rgb(data: &[u8]) -> bool {
    data.chunks_exact(4).step_by(29).any(|p| p[0] != 0 || p[1] != 0 || p[2] != 0)
}

fn average_luma(pm: &Pixmap) -> f32 {
    let data = pm.data();
    let mut sum = 0.0f64;
    let mut cnt = 0u64;
    // Pixmap stores premultiplied BGRA
    for p in data.chunks_exact(4).step_by(17) {
        let b = p[0] as f64 / 255.0;
        let g = p[1] as f64 / 255.0;
        let r = p[2] as f64 / 255.0;
        sum += 0.2126 * r + 0.7152 * g + 0.0722 * b;
        cnt += 1;
    }
    if cnt == 0 {
        0.5
    } else {
        (sum / cnt as f64) as f32
    }
}

/// Capture the bottom `band_px` of `mon` at crisp 1:1 native pixels (for both dock/tray & flyout glass).
pub fn capture_bottom_band(mon: RECT, band_px: u32) -> WallpaperStrip {
    let mw = (mon.right - mon.left).max(1) as u32;
    let mh = (mon.bottom - mon.top).max(1) as u32;
    let sh = band_px.clamp(1, mh);
    let oy = mh - sh;
    let strip_rect = RECT {
        left: mon.left,
        top: mon.top + oy as i32,
        right: mon.right,
        bottom: mon.bottom,
    };

    let pm = capture_via_progman(strip_rect)
        .or_else(|| capture_via_file(mw, mh, 0, oy as i32, mw, sh))
        .unwrap_or_else(|| solid_background(mw, sh));

    let avg_luma = average_luma(&pm);
    WallpaperStrip {
        pixmap: pm,
        origin_x: strip_rect.left,
        origin_y: strip_rect.top,
        avg_luma,
    }
}

/// Fast O(1)-per-pixel 3-pass separable box blur (approximates true Gaussian blur cleanly)
/// so sharp behind-window text refracts smoothly through Liquid Glass with zero ghosting or banding.
pub fn blur_pixmap_separable(pm: &mut Pixmap, radius: usize) {
    let w = pm.width() as usize;
    let h = pm.height() as usize;
    if radius == 0 || w < 2 || h < 2 {
        return;
    }
    let r = radius.min(w.min(h) / 2).max(1);
    let data = pm.data_mut();
    let mut tmp = vec![0u8; data.len()];
    let div = (2 * r + 1) as u32;

    for _pass in 0..3 {
        // Horizontal pass: data -> tmp
        for y in 0..h {
            let row = y * w * 4;
            let mut sb = data[row] as u32 * (r as u32 + 1);
            let mut sg = data[row + 1] as u32 * (r as u32 + 1);
            let mut sr = data[row + 2] as u32 * (r as u32 + 1);
            for k in 1..=r {
                let idx = row + k.min(w - 1) * 4;
                sb += data[idx] as u32;
                sg += data[idx + 1] as u32;
                sr += data[idx + 2] as u32;
            }
            for x in 0..w {
                let dst = row + x * 4;
                tmp[dst] = (sb / div) as u8;
                tmp[dst + 1] = (sg / div) as u8;
                tmp[dst + 2] = (sr / div) as u8;
                tmp[dst + 3] = 255;
                let add_x = (x + r + 1).min(w - 1);
                let sub_x = x.saturating_sub(r);
                let a = row + add_x * 4;
                let s = row + sub_x * 4;
                sb = sb + data[a] as u32 - data[s] as u32;
                sg = sg + data[a + 1] as u32 - data[s + 1] as u32;
                sr = sr + data[a + 2] as u32 - data[s + 2] as u32;
            }
        }

        // Vertical pass: tmp -> data
        for x in 0..w {
            let col = x * 4;
            let mut sb = tmp[col] as u32 * (r as u32 + 1);
            let mut sg = tmp[col + 1] as u32 * (r as u32 + 1);
            let mut sr = tmp[col + 2] as u32 * (r as u32 + 1);
            for k in 1..=r {
                let idx = k.min(h - 1) * w * 4 + col;
                sb += tmp[idx] as u32;
                sg += tmp[idx + 1] as u32;
                sr += tmp[idx + 2] as u32;
            }
            for y in 0..h {
                let dst = y * w * 4 + col;
                data[dst] = (sb / div) as u8;
                data[dst + 1] = (sg / div) as u8;
                data[dst + 2] = (sr / div) as u8;
                data[dst + 3] = 255;
                let add_y = (y + r + 1).min(h - 1);
                let sub_y = y.saturating_sub(r);
                let a = add_y * w * 4 + col;
                let s = sub_y * w * 4 + col;
                sb = sb + tmp[a] as u32 - tmp[s] as u32;
                sg = sg + tmp[a + 1] as u32 - tmp[s + 1] as u32;
                sr = sr + tmp[a + 2] as u32 - tmp[s + 2] as u32;
            }
        }
    }
}

/// Capture the real-time live desktop pixels under `rect` (including open app windows & text)
/// right before a Liquid Glass flyout appears, pre-smoothed with true separable Gaussian-approx blur.
pub fn capture_live_rect(rect: RECT, blur_radius: usize) -> Option<WallpaperStrip> {
    let w = (rect.right - rect.left).max(0) as u32;
    let h = (rect.bottom - rect.top).max(0) as u32;
    if w == 0 || h == 0 || w > MAX_WALLPAPER_DIM || h > MAX_WALLPAPER_DIM {
        return None;
    }
    let total_bytes = (w as usize).checked_mul(h as usize)?.checked_mul(4)?;
    unsafe {
        let sdc = GetDC(None);
        if sdc.0.is_null() {
            return None;
        }
        let dc = CreateCompatibleDC(Some(sdc));
        if dc.0.is_null() {
            ReleaseDC(None, sdc);
            return None;
        }
        let bi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w as i32,
                biHeight: -(h as i32),
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        let out = CreateDIBSection(Some(dc), &bi, DIB_RGB_COLORS, &mut bits, None, 0).ok().and_then(|bm| {
            let res = if !bits.is_null() {
                let old = SelectObject(dc, bm.into());
                let inner = if !old.is_invalid() {
                    let ok = BitBlt(dc, 0, 0, w as i32, h as i32, Some(sdc), rect.left, rect.top, SRCCOPY).is_ok();
                    let _ = GdiFlush();
                    let cap = if ok {
                        let mut v = std::slice::from_raw_parts(bits as *const u8, total_bytes).to_vec();
                        for p in v.chunks_exact_mut(4) {
                            p[3] = 255;
                        }
                        IntSize::from_wh(w, h)
                            .and_then(|sz| Pixmap::from_vec(v, sz))
                            .map(|mut pm| {
                                let avg_luma = average_luma(&pm);
                                if blur_radius > 0 {
                                    blur_pixmap_separable(&mut pm, blur_radius);
                                }
                                WallpaperStrip {
                                    pixmap: pm,
                                    origin_x: rect.left,
                                    origin_y: rect.top,
                                    avg_luma,
                                }
                            })
                    } else {
                        None
                    };
                    SelectObject(dc, old);
                    cap
                } else {
                    None
                };
                inner
            } else {
                None
            };
            let _ = DeleteObject(bm.into());
            res
        });
        let _ = DeleteDC(dc);
        ReleaseDC(None, sdc);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn separable_blur_preserves_uniform_color_and_softens_sharp_edge() {
        let mut pm = Pixmap::new(32, 32).unwrap();
        for p in pm.data_mut().chunks_exact_mut(4) {
            p.copy_from_slice(&[200, 150, 100, 255]);
        }
        blur_pixmap_separable(&mut pm, 4);
        assert_eq!(&pm.data()[0..4], &[200, 150, 100, 255]);

        // Sharp vertical black/white step should smooth smoothly without overshoot
        let mut step = Pixmap::new(32, 16).unwrap();
        for y in 0..16 {
            for x in 0..32 {
                let v = if x < 16 { 0u8 } else { 255u8 };
                let idx = (y * 32 + x) * 4;
                step.data_mut()[idx..idx + 4].copy_from_slice(&[v, v, v, 255]);
            }
        }
        blur_pixmap_separable(&mut step, 4);
        let mid_l = step.data()[(8 * 32 + 15) * 4];
        let mid_r = step.data()[(8 * 32 + 16) * 4];
        assert!(mid_l > 40 && mid_l < 215 && mid_r > 40 && mid_r < 215);
    }
}

pub fn wallpaper_fingerprint() -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    spi_wallpaper().hash(&mut h);
    unsafe { GetSysColor(COLOR_BACKGROUND) }.hash(&mut h);
    if let Some(dir) = std::env::var_os("APPDATA").map(|a| std::path::PathBuf::from(a).join(r"Microsoft\Windows\Themes")) {
        if let Ok(rd) = std::fs::read_dir(dir) {
            let mut v: Vec<_> = rd
                .flatten()
                .filter(|e| e.file_name().to_string_lossy().starts_with("Transcoded"))
                .filter_map(|e| Some((e.file_name(), e.metadata().ok()?.len(), e.metadata().ok()?.modified().ok()?)))
                .collect();
            v.sort();
            v.hash(&mut h);
        }
    }
    h.finish()
}

fn desktop_host() -> Option<(HWND, RECT)> {
    unsafe extern "system" fn each(h: HWND, l: LPARAM) -> BOOL {
        let v = &mut *(l.0 as *mut Vec<HWND>);
        let mut c = [0u16; 16];
        let n = GetClassNameW(h, &mut c) as usize;
        let name = String::from_utf16_lossy(&c[..n]);
        if (name == "Progman" || name == "WorkerW") && IsWindowVisible(h).as_bool() {
            v.push(h);
        }
        true.into()
    }
    let mut v = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(each), LPARAM(&mut v as *mut _ as isize));
    }
    v.into_iter().rev().find_map(|h| {
        let mut r = RECT::default();
        unsafe { GetWindowRect(h, &mut r).ok()? };
        (r.right - r.left > 100 && r.bottom - r.top > 100).then_some((h, r))
    })
}

fn capture_via_progman(strip: RECT) -> Option<Pixmap> {
    let (host, r) = desktop_host()?;
    if unsafe { IsHungAppWindow(host) }.as_bool() {
        return None;
    }
    let (w, h) = (r.right - r.left, r.bottom - r.top);
    if w <= 0 || h <= 0 || w as u32 > MAX_WALLPAPER_DIM || h as u32 > MAX_WALLPAPER_DIM {
        return None;
    }
    let x0 = (strip.left - r.left).clamp(0, w);
    let y0 = (strip.top - r.top).clamp(0, h);
    let x1 = (strip.right - r.left).clamp(x0, w);
    let y1 = (strip.bottom - r.top).clamp(y0, h);
    let (cw, ch) = ((x1 - x0) as u32, (y1 - y0) as u32);
    if cw == 0 || ch == 0 {
        return None;
    }
    let src_bytes = (w as usize).checked_mul(h as usize)?.checked_mul(4)?;
    let dst_bytes = (cw as usize).checked_mul(ch as usize)?.checked_mul(4)?;
    let expect_non_black = spi_wallpaper().is_some_and(|p| !p.is_empty())
        || unsafe { GetSysColor(COLOR_BACKGROUND) } != 0;
    unsafe {
        let sdc = GetDC(None);
        if sdc.0.is_null() {
            return None;
        }
        let dc = CreateCompatibleDC(Some(sdc));
        if dc.0.is_null() {
            ReleaseDC(None, sdc);
            return None;
        }
        let bi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        let out = CreateDIBSection(Some(dc), &bi, DIB_RGB_COLORS, &mut bits, None, 0).ok().and_then(|bm| {
            let res = if !bits.is_null() {
                let old = SelectObject(dc, bm.into());
                let inner = if !old.is_invalid() {
                    let ok = PrintWindow(host, dc, PRINT_WINDOW_FLAGS(2)).as_bool();
                    let _ = GdiFlush();
                    let cap = if ok {
                        let src = std::slice::from_raw_parts(bits as *const u8, src_bytes);
                        let mut v = vec![0u8; dst_bytes];
                        let src_stride = w as usize * 4;
                        let dst_stride = cw as usize * 4;
                        for row in 0..ch as usize {
                            let s_off = (y0 as usize + row) * src_stride + x0 as usize * 4;
                            let d_off = row * dst_stride;
                            v[d_off..d_off + dst_stride].copy_from_slice(&src[s_off..s_off + dst_stride]);
                        }
                        for p in v.chunks_exact_mut(4) {
                            p[3] = 255;
                        }
                        if !expect_non_black || has_rgb(&v) {
                            IntSize::from_wh(cw, ch).and_then(|sz| Pixmap::from_vec(v, sz))
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    SelectObject(dc, old);
                    cap
                } else {
                    None
                };
                inner
            } else {
                None
            };
            let _ = DeleteObject(bm.into());
            res
        });
        let _ = DeleteDC(dc);
        ReleaseDC(None, sdc);
        out
    }
}

fn spi_wallpaper() -> Option<String> {
    unsafe {
        let mut buf = [0u16; 1024];
        SystemParametersInfoW(
            SPI_GETDESKWALLPAPER,
            buf.len() as u32,
            Some(buf.as_mut_ptr() as *mut c_void),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
        .ok()?;
        let n = buf.iter().position(|&c| c == 0).unwrap_or(0);
        let s = String::from_utf16_lossy(&buf[..n]);
        if crate::shell::is_unc_path(&s) {
            return None;
        }
        Some(s)
    }
}

fn capture_via_file(mw: u32, mh: u32, sx: i32, sy: i32, sw: u32, sh: u32) -> Option<Pixmap> {
    if mw == 0 || mh == 0 || sw == 0 || sh == 0 || sw > MAX_WALLPAPER_DIM || sh > MAX_WALLPAPER_DIM {
        return None;
    }
    let out_bytes = (sw as usize).checked_mul(sh as usize)?.checked_mul(4)?;
    let out_stride = sw.checked_mul(4)?;

    let mut path = spi_wallpaper().unwrap_or_default();
    if path.is_empty() || crate::shell::is_unc_path(&path) || !std::path::Path::new(&path).is_file() {
        let fallback = format!(
            r"{}\Microsoft\Windows\Themes\TranscodedWallpaper",
            std::env::var("APPDATA").ok()?
        );
        if std::path::Path::new(&fallback).is_file() {
            path = fallback;
        } else {
            return None;
        }
    }
    let _com = ComGuard::init_sta();
    unsafe {
        let f: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
        let wp = wide(&path);
        let dec = f
            .CreateDecoderFromFilename(
                PCWSTR(wp.as_ptr()),
                None,
                GENERIC_READ,
                WICDecodeMetadataCacheOnDemand,
            )
            .ok()?;
        let frame: IWICBitmapSource = dec.GetFrame(0).ok()?.cast().ok()?;
        let (mut w, mut h) = (0u32, 0u32);
        frame.GetSize(&mut w, &mut h).ok()?;
        if w == 0 || h == 0 || w > MAX_WALLPAPER_DIM || h > MAX_WALLPAPER_DIM {
            return None;
        }
        let s = (mw as f64 / w as f64).max(mh as f64 / h as f64);
        let dw_f = (w as f64 * s).ceil();
        let dh_f = (h as f64 * s).ceil();
        if !dw_f.is_finite() || !dh_f.is_finite() || dw_f > MAX_WALLPAPER_DIM as f64 || dh_f > MAX_WALLPAPER_DIM as f64 {
            return None;
        }
        let dw = (dw_f as u32).max(mw);
        let dh = (dh_f as u32).max(mh);
        if (dw as usize).checked_mul(dh as usize).is_none_or(|px| px > MAX_WALLPAPER_PIXELS) {
            return None;
        }
        let sc = f.CreateBitmapScaler().ok()?;
        sc.Initialize(&frame, dw, dh, WICBitmapInterpolationModeHighQualityCubic).ok()?;
        let cv = f.CreateFormatConverter().ok()?;
        cv.Initialize(
            &sc,
            &GUID_WICPixelFormat32bppPBGRA,
            WICBitmapDitherTypeNone,
            None,
            0.0,
            WICBitmapPaletteTypeCustom,
        )
        .ok()?;
        let rx = (((dw - mw) / 2) as i32 + sx).clamp(0, dw.saturating_sub(sw) as i32);
        let ry = (((dh - mh) / 2) as i32 + sy).clamp(0, dh.saturating_sub(sh) as i32);
        let rc = WICRect {
            X: rx,
            Y: ry,
            Width: sw as i32,
            Height: sh as i32,
        };
        let mut v = vec![0u8; out_bytes];
        cv.CopyPixels(&rc, out_stride, &mut v).ok()?;
        Pixmap::from_vec(v, IntSize::from_wh(sw, sh)?)
    }
}

fn solid_background(w: u32, h: u32) -> Pixmap {
    let c = unsafe { GetSysColor(COLOR_BACKGROUND) };
    let cw = w.clamp(1, MAX_WALLPAPER_DIM);
    let ch = h.clamp(1, MAX_WALLPAPER_DIM);
    let mut pm = Pixmap::new(cw, ch)
        .or_else(|| Pixmap::new(1, 1))
        .expect("1x1 fallback wallpaper pixmap");
    let (r, g, b) = ((c & 0xFF) as u8, ((c >> 8) & 0xFF) as u8, ((c >> 16) & 0xFF) as u8);
    // BGRA buffer layout
    for px in pm.data_mut().chunks_exact_mut(4) {
        px[0] = b;
        px[1] = g;
        px[2] = r;
        px[3] = 255;
    }
    pm
}
