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

/// What the primary screen's desktop shows, "fill" fitted and shrunk hard to `fw` x `fh` (the shrink is the blur).
pub fn wallpaper(fw: u32, fh: u32) -> Option<Pixmap> {
    wallpaper_on(None, fw, fh)
}

/// Crisp 1:1 native-pixel wallpaper strip behind a dock edge, plus `(sx, sy, ox, oy)` where `sx = sy = 1.0`
/// and `(ox, oy)` is the strip's top-left offset in physical pixels inside `mon`.
pub fn wallpaper_band(mon: RECT, edge: crate::config::DockEdge, band_px: u32) -> Option<(Pixmap, (f32, f32, f32, f32))> {
    let mw = (mon.right - mon.left).max(1) as u32;
    let mh = (mon.bottom - mon.top).max(1) as u32;
    let (ox, oy, sw, sh) = dock_strip_rect(mw, mh, edge, band_px);
    let screen_strip = RECT {
        left: mon.left + ox as i32,
        top: mon.top + oy as i32,
        right: mon.left + (ox + sw) as i32,
        bottom: mon.top + (oy + sh) as i32,
    };
    let pm = wallpaper_strip_pixels(mon, screen_strip, ox, oy, sw, sh)?;
    Some((pm, (1.0, 1.0, ox as f32, oy as f32)))
}

fn dock_strip_rect(mw: u32, mh: u32, edge: crate::config::DockEdge, band_px: u32) -> (u32, u32, u32, u32) {
    match edge {
        crate::config::DockEdge::Bottom => {
            let sh = band_px.clamp(1, mh);
            (0, mh - sh, mw, sh)
        }
        crate::config::DockEdge::Left => {
            let sw = band_px.clamp(1, mw);
            (0, 0, sw, mh)
        }
        crate::config::DockEdge::Right => {
            let sw = band_px.clamp(1, mw);
            (mw - sw, 0, sw, mh)
        }
    }
}

fn wallpaper_strip_pixels(mon: RECT, screen_strip: RECT, ox: u32, oy: u32, sw: u32, sh: u32) -> Option<Pixmap> {
    if let Some(p) = render_desktop_strip(screen_strip) {
        return Some(p);
    }
    let path = spi_wallpaper()?;
    if path.is_empty() {
        return solid_background(sw, sh);
    }
    let path = if std::path::Path::new(&path).is_file() {
        path
    } else {
        format!("{}\\Microsoft\\Windows\\Themes\\TranscodedWallpaper", std::env::var("APPDATA").ok()?)
    };
    let mw = (mon.right - mon.left).max(1) as u32;
    let mh = (mon.bottom - mon.top).max(1) as u32;
    unsafe {
        let f: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
        let wp = wide(&path);
        let dec = f.CreateDecoderFromFilename(PCWSTR(wp.as_ptr()), None, GENERIC_READ, WICDecodeMetadataCacheOnDemand).ok()?;
        let frame = dec.GetFrame(0).ok()?;
        fill_strip_from(&frame.cast().ok()?, mw, mh, ox as i32, oy as i32, sw, sh)
    }
}

#[test]
fn dock_strip_rect_stays_aligned_to_each_edge() {
    assert_eq!(dock_strip_rect(2560, 1600, crate::config::DockEdge::Bottom, 220), (0, 1380, 2560, 220));
    assert_eq!(dock_strip_rect(2560, 1600, crate::config::DockEdge::Left, 220), (0, 0, 220, 1600));
    assert_eq!(dock_strip_rect(2560, 1600, crate::config::DockEdge::Right, 220), (2340, 0, 220, 1600));
}

/// What the desktop shows on the monitor at `mon` (screen px; None = the primary one), fitted to `fw` x `fh`.
/// The desktop window is rendered as it is on screen (PrintWindow), so every kind of background works: a picture,
/// a slideshow, Spotlight, a solid colour, a different picture per monitor, or a live wallpaper app hosted under it.
/// If that fails, the wallpaper file is read as before.
pub fn wallpaper_on(mon: Option<RECT>, fw: u32, fh: u32) -> Option<Pixmap> {
    let mon = mon.unwrap_or_else(|| crate::display::Display::primary().rect);
    if let Some(p) = desktop_shot().and_then(|(src, at, full_res)| {
        let r = RECT { left: mon.left - at.left, top: mon.top - at.top, right: mon.right - at.left, bottom: mon.bottom - at.top };
        let crop = if full_res { r } else { wall_crop(r, at) };
        // PrintWindow may succeed with a blank monitor. Check each crop
        // separately; the file/solid fallback can still supply real black.
        fill_from(&src, Some(crop), fw, fh).filter(|p| has_rgb(p.data()))
    }) {
        return Some(p);
    }
    let path = spi_wallpaper()?;
    if path.is_empty() {
        return solid_background(fw, fh);
    }
    let path = if std::path::Path::new(&path).is_file() {
        path
    } else {
        // a slideshow or Spotlight picture that is gone: Windows keeps its own copy of what it shows
        format!("{}\\Microsoft\\Windows\\Themes\\TranscodedWallpaper", std::env::var("APPDATA").ok()?)
    };
    unsafe {
        let f: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
        let wp = wide(&path);
        let dec = f.CreateDecoderFromFilename(PCWSTR(wp.as_ptr()), None, GENERIC_READ, WICDecodeMetadataCacheOnDemand).ok()?;
        let frame = dec.GetFrame(0).ok()?;
        fill_from(&frame.cast().ok()?, None, fw, fh)
    }
}

/// A cheap fingerprint of what the desktop shows: the wallpaper setting, the background colour, and the size and
/// time of Windows' own copies of the pictures on screen (Themes\Transcoded*, rewritten on every slideshow or
/// Spotlight change, one per monitor). Rendering the desktop to compare takes ~40 ms; this takes well under 1 ms.
pub fn wallpaper_sig() -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    spi_wallpaper().hash(&mut h);
    unsafe { GetSysColor(COLOR_BACKGROUND) }.hash(&mut h);
    if let Some(dir) = std::env::var_os("APPDATA").map(|a| std::path::PathBuf::from(a).join("Microsoft\\Windows\\Themes")) {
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

/// The last desktop render, reused for a moment: one wallpaper change sends several windows asking at once
/// (dock, menu bar, widgets, each in two sizes), and a render of a big screen takes ~40 ms.
/// Stored as `(captured_at, bitmap, screen_rect, full_res)` so `render_desktop_strip` can crop 1:1 native
/// pixels directly from the MenuBar's cold-start capture with zero second `PrintWindow`.
static DESKTOP_SHOT: std::sync::Mutex<Option<(std::time::Instant, SendBitmap, RECT, bool)>> = std::sync::Mutex::new(None);

struct SendBitmap(IWICBitmap);
// WIC bitmaps are free-threaded
unsafe impl Send for SendBitmap {}

/// Single persistent lazy cleanup worker for `DESKTOP_SHOT` (zero per-capture OS thread churn).
fn schedule_desktop_shot_expiry(at: std::time::Instant) {
    static TX: std::sync::OnceLock<std::sync::mpsc::Sender<std::time::Instant>> = std::sync::OnceLock::new();
    let tx = TX.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<std::time::Instant>();
        let _ = std::thread::Builder::new().name("desktop-shot-gc".into()).spawn(move || {
            let initialized = unsafe {
                windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED).is_ok()
            };
            while let Ok(mut target) = rx.recv() {
                loop {
                    let wait = std::time::Duration::from_millis(900).saturating_sub(target.elapsed());
                    if wait.is_zero() {
                        break;
                    }
                    match rx.recv_timeout(wait) {
                        Ok(newer) => target = newer,
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => break,
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                            if initialized {
                                unsafe { windows::Win32::System::Com::CoUninitialize() };
                            }
                            return;
                        }
                    }
                }
                if let Ok(mut c) = DESKTOP_SHOT.lock() {
                    if c.as_ref().is_some_and(|(t, ..)| *t == target) {
                        *c = None;
                    }
                }
            }
            if initialized {
                unsafe { windows::Win32::System::Com::CoUninitialize() };
            }
        });
        tx
    });
    let _ = tx.send(at);
}

/// Drop the shared render: the desktop is changing (a new wallpaper fades in over about a second).
pub fn forget_desktop() {
    if let Ok(mut c) = DESKTOP_SHOT.lock() {
        *c = None;
    }
}

// Scheduled checks visit every display in one UI turn. Only retain their
// large WIC bitmap for this burst; leave unrelated wallpaper loads alone.
thread_local! {
    static PROBE_SHOT: std::cell::Cell<Option<std::time::Instant>> = const { std::cell::Cell::new(None) };
}
pub fn wallpaper_probe(run: impl FnOnce()) {
    struct Probe;
    impl Drop for Probe {
        fn drop(&mut self) {
            if let Some(at) = PROBE_SHOT.take() {
                if let Ok(mut c) = DESKTOP_SHOT.lock() {
                    if c.as_ref().is_some_and(|v| v.0 == at) { *c=None; }
                }
            }
        }
    }
    if PROBE_SHOT.get().is_some() { return run(); }
    PROBE_SHOT.set(Some(std::time::Instant::now()));
    let _probe=Probe;
    run();
}

/// The desktop window (the wallpaper and anything drawn on it) as WIC pixels, and where it sits on screen.
fn desktop_shot() -> Option<(IWICBitmapSource, RECT, bool)> {
    let mut cache = DESKTOP_SHOT.lock().ok()?;
    if let Some((t, b, r, full_res)) = cache.as_ref() {
        if t.elapsed() < std::time::Duration::from_millis(850) {
            return Some((b.0.cast().ok()?, *r, *full_res));
        }
    }
    let (bmp, r, full_res) = render_desktop()?;
    let at = std::time::Instant::now();
    *cache = Some((at, SendBitmap(bmp.clone()), r, full_res));
    drop(cache);
    if PROBE_SHOT.get().is_some() {
        PROBE_SHOT.set(Some(at));
        return Some((bmp.cast().ok()?, r, full_res));
    }
    schedule_desktop_shot_expiry(at);
    Some((bmp.cast().ok()?, r, full_res))
}

/// The window the wallpaper is drawn in: Progman, or with an older live-wallpaper layout the bottom-most
/// visible WorkerW (Progman is hidden then).
fn desktop_host() -> Option<(HWND, RECT)> {
    unsafe extern "system" fn each(h: HWND, l: LPARAM) -> BOOL {
        let v = &mut *(l.0 as *mut Vec<HWND>);
        let mut c = [0u16; 16];
        let n = GetClassNameW(h, &mut c) as usize;
        let c = String::from_utf16_lossy(&c[..n]);
        if (c == "Progman" || c == "WorkerW") && IsWindowVisible(h).as_bool() {
            v.push(h);
        }
        true.into()
    }
    let mut v: Vec<HWND> = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(each), LPARAM(&mut v as *mut _ as isize));
    }
    // top to bottom: the wallpaper is under everything else
    v.into_iter().rev().find_map(|h| {
        let mut r = RECT::default();
        unsafe { GetWindowRect(h, &mut r).ok()? };
        (r.right - r.left > 100 && r.bottom - r.top > 100).then_some((h, r))
    })
}

// This cache feeds blurred glass only. Keep physical screen coordinates at
// the API boundary, including negative monitor origins.
fn half_wall(at:RECT)->bool {
    let (w,h)=(at.right-at.left,at.bottom-at.top);
    w%2==0 && h%2==0 && w as i64*h as i64>3_000_000
}
fn wall_crop(r:RECT,at:RECT)->RECT {
    if !half_wall(at){return r;}
    RECT{left:r.left.div_euclid(2),top:r.top.div_euclid(2),
        right:(r.right+1).div_euclid(2),bottom:(r.bottom+1).div_euclid(2)}
}
#[test]
fn wall_crop_preserves_bounds(){
    let at=RECT{left:-1600,top:0,right:1920,bottom:2560};
    let crop=wall_crop(RECT{left:1601,top:5,right:3520,bottom:1079},at);
    assert_eq!((crop.left,crop.top,crop.right,crop.bottom),(800,2,1760,540));
    assert!(!half_wall(RECT{right:1919,..at}));
}
/// Render the desktop window and copy only `strip` (screen px) at full 1:1 native resolution.
/// Reuses the shared `DESKTOP_SHOT` burst capture first so cold start runs `PrintWindow(Progman)` only once.
fn render_desktop_strip(strip: RECT) -> Option<Pixmap> {
    if let Some((src, r, true)) = desktop_shot() {
        let (w, h) = (r.right - r.left, r.bottom - r.top);
        let x0 = (strip.left - r.left).clamp(0, w);
        let y0 = (strip.top - r.top).clamp(0, h);
        let x1 = (strip.right - r.left).clamp(x0, w);
        let y1 = (strip.bottom - r.top).clamp(y0, h);
        let (cw, ch) = ((x1 - x0) as u32, (y1 - y0) as u32);
        if cw > 0 && ch > 0 {
            let mut v = vec![0u8; (cw * ch * 4) as usize];
            let rc = WICRect { X: x0, Y: y0, Width: cw as i32, Height: ch as i32 };
            if unsafe { src.CopyPixels(&rc, cw * 4, &mut v) }.is_ok() && has_rgb(&v) {
                return Pixmap::from_vec(v, IntSize::from_wh(cw, ch)?);
            }
        }
    }
    let (host, r) = desktop_host()?;
    if unsafe { windows::Win32::UI::WindowsAndMessaging::IsHungAppWindow(host) }.as_bool() {
        return None;
    }
    let (w, h) = (r.right - r.left, r.bottom - r.top);
    let x0 = (strip.left - r.left).clamp(0, w);
    let y0 = (strip.top - r.top).clamp(0, h);
    let x1 = (strip.right - r.left).clamp(x0, w);
    let y1 = (strip.bottom - r.top).clamp(y0, h);
    let (cw, ch) = ((x1 - x0) as u32, (y1 - y0) as u32);
    if cw == 0 || ch == 0 {
        return None;
    }
    unsafe {
        let sdc = GetDC(None);
        let dc = CreateCompatibleDC(sdc);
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
        let out = CreateDIBSection(dc, &bi, DIB_RGB_COLORS, &mut bits, None, 0).ok().and_then(|bm| {
            let old = SelectObject(dc, bm);
            let ok = PrintWindow(host, dc, PRINT_WINDOW_FLAGS(2)).as_bool();
            let _ = GdiFlush();
            let res = if ok {
                let src = std::slice::from_raw_parts(bits as *const u8, (w * h * 4) as usize);
                let mut v = vec![0u8; (cw * ch * 4) as usize];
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
                has_rgb(&v).then(|| Pixmap::from_vec(v, IntSize::from_wh(cw, ch)?)).flatten()
            } else {
                None
            };
            SelectObject(dc, old);
            let _ = DeleteObject(bm);
            res
        });
        let _ = DeleteDC(dc);
        let _ = GdiFlush();
        ReleaseDC(None, sdc);
        out
    }
}

/// Cover-fit `src` to monitor `(mw, mh)` and pull only the exact 1:1 sub-rect `(sx, sy, sw, sh)` via WIC.
fn fill_strip_from(src: &IWICBitmapSource, mw: u32, mh: u32, sx: i32, sy: i32, sw: u32, sh: u32) -> Option<Pixmap> {
    unsafe {
        let f: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
        let (mut w, mut h) = (0u32, 0u32);
        src.GetSize(&mut w, &mut h).ok()?;
        if w == 0 || h == 0 || sw == 0 || sh == 0 {
            return None;
        }
        let s = (mw as f64 / w as f64).max(mh as f64 / h as f64);
        let dw = ((w as f64 * s).ceil() as u32).max(mw);
        let dh = ((h as f64 * s).ceil() as u32).max(mh);
        let sc = f.CreateBitmapScaler().ok()?;
        sc.Initialize(src, dw, dh, WICBitmapInterpolationModeHighQualityCubic).ok()?;
        let cv = f.CreateFormatConverter().ok()?;
        cv.Initialize(&sc, &GUID_WICPixelFormat32bppPBGRA, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeCustom).ok()?;
        let rx = (((dw - mw) / 2) as i32 + sx).clamp(0, (dw.saturating_sub(sw)) as i32);
        let ry = (((dh - mh) / 2) as i32 + sy).clamp(0, (dh.saturating_sub(sh)) as i32);
        let rc = WICRect { X: rx, Y: ry, Width: sw as i32, Height: sh as i32 };
        let mut v = vec![0u8; (sw * sh * 4) as usize];
        cv.CopyPixels(&rc, sw * 4, &mut v).ok()?;
        Pixmap::from_vec(v, IntSize::from_wh(sw, sh)?)
    }
}

fn render_desktop() -> Option<(IWICBitmap, RECT, bool)> {
    let (host, r) = desktop_host()?;
    // PrintWindow waits for Explorer to paint; when it is hung the callers fall back to the wallpaper file
    if unsafe { windows::Win32::UI::WindowsAndMessaging::IsHungAppWindow(host) }.as_bool() {
        return None;
    }
    let (w, h) = (r.right - r.left, r.bottom - r.top);
    unsafe {
        let sdc = GetDC(None);
        let dc = CreateCompatibleDC(sdc);
        let bi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER { biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32, biWidth: w, biHeight: -h, biPlanes: 1, biBitCount: 32, ..Default::default() },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        let out = CreateDIBSection(dc, &bi, DIB_RGB_COLORS, &mut bits, None, 0).ok().and_then(|bm| {
            let old = SelectObject(dc, bm);
            // PW_RENDERFULLCONTENT: what DWM shows, DirectComposition content and child windows included
            let ok = PrintWindow(host, dc, PRINT_WINDOW_FLAGS(2)).as_bool();
            let _ = GdiFlush();
            let px = std::slice::from_raw_parts_mut(bits as *mut u8, (w * h * 4) as usize);
            let res = ok.then(|| {
                // Keep full 1:1 native resolution in the short-lived 850ms burst cache so both MenuBar
                // (blurred shrink) and Dock (1:1 crisp strip) share a single PrintWindow(Progman) call.
                px.chunks_exact_mut(4).for_each(|p| p[3] = 255);
                let f: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
                f.CreateBitmapFromMemory(w as u32, h as u32, &GUID_WICPixelFormat32bppBGRA, (w * 4) as u32, px).ok()
            }).flatten();
            SelectObject(dc, old);
            let _ = DeleteObject(bm);
            res
        });
        let _ = DeleteDC(dc);
        let _ = GdiFlush();
        ReleaseDC(None, sdc);
        Some((out?, r, true))
    }
}

/// The desktop's background colour, as a pixmap.
fn solid_background(fw: u32, fh: u32) -> Option<Pixmap> {
    let c = unsafe { GetSysColor(COLOR_BACKGROUND) };
    let mut p = Pixmap::new(fw.max(1), fh.max(1))?;
    p.fill(tiny_skia::Color::from_rgba8((c & 0xFF) as u8, (c >> 8 & 0xFF) as u8, (c >> 16 & 0xFF) as u8, 255));
    Some(p)
}

fn spi_wallpaper() -> Option<String> {
    unsafe {
        let mut buf = [0u16; 520];
        SystemParametersInfoW(SPI_GETDESKWALLPAPER, buf.len() as u32, Some(buf.as_mut_ptr() as *mut c_void), SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0)).ok()?;
        let n = buf.iter().position(|&c| c == 0).unwrap_or(0);
        Some(String::from_utf16_lossy(&buf[..n]))
    }
}

/// `src` (cut to `crop` first, if given), "fill" fitted (scaled to cover, centre cut) to `fw` x `fh` with WIC's
/// Fant filter, which averages every source pixel: a smooth blur when shrinking hard.
fn fill_from(src: &IWICBitmapSource, crop: Option<RECT>, fw: u32, fh: u32) -> Option<Pixmap> {
    unsafe {
        let f: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
        let src: IWICBitmapSource = match crop {
            Some(c) => {
                let (mut sw, mut sh) = (0u32, 0u32);
                src.GetSize(&mut sw, &mut sh).ok()?;
                let x = c.left.clamp(0, sw as i32);
                let y = c.top.clamp(0, sh as i32);
                let r = WICRect { X: x, Y: y, Width: c.right.clamp(x, sw as i32) - x, Height: c.bottom.clamp(y, sh as i32) - y };
                if r.Width < 1 || r.Height < 1 {
                    return None;
                }
                let cl = f.CreateBitmapClipper().ok()?;
                cl.Initialize(src, &r).ok()?;
                cl.cast().ok()?
            }
            None => src.clone(),
        };
        let (mut w, mut h) = (0u32, 0u32);
        src.GetSize(&mut w, &mut h).ok()?;
        let s = (fw as f64 / w as f64).max(fh as f64 / h as f64);
        let dw = ((w as f64 * s).ceil() as u32).max(fw);
        let dh = ((h as f64 * s).ceil() as u32).max(fh);
        let sc = f.CreateBitmapScaler().ok()?;
        sc.Initialize(&src, dw, dh, WICBitmapInterpolationModeFant).ok()?;
        let cv = f.CreateFormatConverter().ok()?;
        cv.Initialize(&sc, &GUID_WICPixelFormat32bppPBGRA, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeCustom).ok()?;
        let rc = WICRect { X: ((dw - fw) / 2) as i32, Y: ((dh - fh) / 2) as i32, Width: fw as i32, Height: fh as i32 };
        let mut v = vec![0u8; (fw * fh * 4) as usize];
        cv.CopyPixels(&rc, fw * 4, &mut v).ok()?;
        Pixmap::from_vec(v, IntSize::from_wh(fw, fh)?)
    }
}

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
            m.clear();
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
pub fn resize_lanczos3(src: &Pixmap, dst_w: u32, dst_h: u32) -> Option<Pixmap> {
    let (sw, sh) = (src.width() as usize, src.height() as usize);
    let (dw, dh) = (dst_w as usize, dst_h as usize);
    if sw == 0 || sh == 0 || dw == 0 || dh == 0 {
        return None;
    }
    if sw == dw && sh == dh {
        return Some(src.clone());
    }
    const A: f32 = 3.0;
    let lanczos = |x: f32| -> f32 {
        let ax = x.abs();
        if ax < 1e-6 {
            1.0
        } else if ax >= A {
            0.0
        } else {
            let px = std::f32::consts::PI * ax;
            (px.sin() / px) * ((px / A).sin() / (px / A))
        }
    };
    let build_taps = |src_n: usize, dst_n: usize| -> Vec<(usize, Vec<f32>)> {
        let scale = src_n as f32 / dst_n as f32;
        let support = (A * scale.max(1.0)).ceil();
        let inv_scale = 1.0 / scale.max(1.0);
        (0..dst_n)
            .map(|i| {
                let center = (i as f32 + 0.5) * scale - 0.5;
                let left = (center - support).floor().max(0.0) as usize;
                let right = (center + support).ceil().min((src_n - 1) as f32) as usize;
                let mut w = Vec::with_capacity(right - left + 1);
                let mut sum = 0.0f32;
                for s in left..=right {
                    let v = lanczos((s as f32 - center) * inv_scale);
                    w.push(v);
                    sum += v;
                }
                let norm = if sum.abs() > 1e-6 { 1.0 / sum } else { 1.0 };
                for v in &mut w {
                    *v *= norm;
                }
                (left, w)
            })
            .collect()
    };

    let x_taps = build_taps(sw, dw);
    let y_taps = build_taps(sh, dh);
    let sdata = src.data();

    // Horizontal pass into f32 premultiplied BGRA buffer
    let mut tmp = vec![0.0f32; sh * dw * 4];
    for y in 0..sh {
        let srow = y * sw * 4;
        let trow = y * dw * 4;
        for (x, (left, weights)) in x_taps.iter().enumerate() {
            let (mut b, mut g, mut r, mut a) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
            for (k, &w) in weights.iter().enumerate() {
                let o = srow + (*left + k) * 4;
                b += sdata[o] as f32 * w;
                g += sdata[o + 1] as f32 * w;
                r += sdata[o + 2] as f32 * w;
                a += sdata[o + 3] as f32 * w;
            }
            let o = trow + x * 4;
            tmp[o] = b;
            tmp[o + 1] = g;
            tmp[o + 2] = r;
            tmp[o + 3] = a;
        }
    }

    // Vertical pass into valid premultiplied u8 BGRA output
    let mut out = vec![0u8; dh * dw * 4];
    for (y, (top, weights)) in y_taps.iter().enumerate() {
        let orow = y * dw * 4;
        for x in 0..dw {
            let (mut b, mut g, mut r, mut a) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
            for (k, &w) in weights.iter().enumerate() {
                let o = ((*top + k) * dw + x) * 4;
                b += tmp[o] * w;
                g += tmp[o + 1] * w;
                r += tmp[o + 2] * w;
                a += tmp[o + 3] * w;
            }
            let au = a.round().clamp(0.0, 255.0) as u8;
            let max_c = au as f32;
            let o = orow + x * 4;
            out[o] = b.round().clamp(0.0, max_c) as u8;
            out[o + 1] = g.round().clamp(0.0, max_c) as u8;
            out[o + 2] = r.round().clamp(0.0, max_c) as u8;
            out[o + 3] = au;
        }
    }
    Pixmap::from_vec(out, IntSize::from_wh(dst_w, dst_h)?)
}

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
            m.clear();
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

/// Halve a picture with a box filter while it is at least 2w px wide, so it ends between w and 2w (a last
/// bicubic step after it does not skip pixels and shimmer).
pub fn shrink(mut img: Pixmap, w: u32) -> Pixmap {
    while img.width() >= w * 2 && img.height() >= 4 {
        let (sw, nw, nh) = (img.width() as usize, img.width() / 2, img.height() / 2);
        let Some(mut out) = Pixmap::new(nw, nh) else { break };
        let (src, dst) = (img.data(), out.data_mut());
        for y in 0..nh as usize {
            for x in 0..nw as usize {
                let i = |dx: usize, dy: usize| ((2 * y + dy) * sw + 2 * x + dx) * 4;
                for c in 0..4 {
                    let s = src[i(0, 0) + c] as u32 + src[i(1, 0) + c] as u32 + src[i(0, 1) + c] as u32 + src[i(1, 1) + c] as u32;
                    dst[(y * nw as usize + x) * 4 + c] = ((s + 2) / 4) as u8;
                }
            }
        }
        img = out;
    }
    img
}

/// `img` resized to `w` x `h` by area averaging: every output pixel is the weighted mean of the source pixels it
/// covers. For shrinking, where Bilinear / Bicubic sample only a few source pixels each and small text breaks up
/// into jagged dots. Separable, premultiplied, all four channels.
pub fn resize_area(img: &Pixmap, w: u32, h: u32) -> Option<Pixmap> {
    let (sw, sh) = (img.width() as usize, img.height() as usize);
    let (w, h) = (w.max(1) as usize, h.max(1) as usize);
    // for each output index, the source indices it covers with their weights (summing to 1)
    fn spans(src: usize, dst: usize) -> Vec<Vec<(usize, f32)>> {
        let k = src as f32 / dst as f32;
        (0..dst)
            .map(|o| {
                let (a, b) = (o as f32 * k, (o as f32 + 1.0) * k);
                let mut v = Vec::new();
                let mut i = a.floor() as usize;
                while (i as f32) < b && i < src {
                    let cover = (b.min(i as f32 + 1.0) - a.max(i as f32)).max(0.0);
                    if cover > 0.0 {
                        v.push((i, cover / k));
                    }
                    i += 1;
                }
                if v.is_empty() {
                    v.push(((a as usize).min(src - 1), 1.0));
                }
                v
            })
            .collect()
    }
    let (xs, ys) = (spans(sw, w), spans(sh, h));
    let src = img.data();
    // rows first: sh x w, as f32
    let mut mid = vec![0f32; sh * w * 4];
    for y in 0..sh {
        let row = &src[y * sw * 4..(y + 1) * sw * 4];
        for (ox, sp) in xs.iter().enumerate() {
            let mut acc = [0f32; 4];
            for &(i, wt) in sp {
                for c in 0..4 {
                    acc[c] += row[i * 4 + c] as f32 * wt;
                }
            }
            mid[(y * w + ox) * 4..(y * w + ox) * 4 + 4].copy_from_slice(&acc);
        }
    }
    let mut out = Pixmap::new(w as u32, h as u32)?;
    let dst = out.data_mut();
    for (oy, sp) in ys.iter().enumerate() {
        for x in 0..w {
            let mut acc = [0f32; 4];
            for &(j, wt) in sp {
                for c in 0..4 {
                    acc[c] += mid[(j * w + x) * 4 + c] * wt;
                }
            }
            let a = acc[3].round().clamp(0.0, 255.0);
            for c in 0..4 {
                // premultiplied: a colour can never exceed its alpha
                dst[(oy * w + x) * 4 + c] = acc[c].round().clamp(0.0, a) as u8;
            }
        }
    }
    Some(out)
}

/// Decode an image file (PNG etc.) with WIC into premultiplied BGRA, shrunk to fit `max_px` if larger.
pub fn image_file(path: &str, max_px: u32) -> Option<Pixmap> {
    unsafe {
        let f: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
        let wp = wide(path);
        let dec = f.CreateDecoderFromFilename(PCWSTR(wp.as_ptr()), None, GENERIC_READ, WICDecodeMetadataCacheOnDemand).ok()?;
        decode(&f, &dec, max_px)
    }
}

/// Decode an encoded image held in memory (album art).
pub fn image_bytes(bytes: &[u8], max_px: u32) -> Option<Pixmap> {
    unsafe {
        let f: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
        let st = f.CreateStream().ok()?;
        st.InitializeFromMemory(bytes).ok()?;
        let dec = f.CreateDecoderFromStream(&st, std::ptr::null(), WICDecodeMetadataCacheOnDemand).ok()?;
        decode(&f, &dec, max_px)
    }
}

unsafe fn decode(f: &IWICImagingFactory, dec: &IWICBitmapDecoder, max_px: u32) -> Option<Pixmap> {
    {
        let mut frame = dec.GetFrame(0).ok()?;
        if dec.GetContainerFormat().ok() == Some(GUID_ContainerFormatIco) {
            // ICO frames are alternative sizes; other multi-frame images keep their first frame.
            let rank = |edge: u32| (edge < max_px, edge.abs_diff(max_px));
            let mut best = None;
            for i in 0..dec.GetFrameCount().unwrap_or(0) {
                let Ok(candidate) = dec.GetFrame(i) else { continue };
                let (mut w, mut h) = (0, 0);
                if candidate.GetSize(&mut w, &mut h).is_err() || w == 0 || h == 0 { continue; }
                let score = rank(w.max(h));
                if best.is_none_or(|old| score < old) {
                    best = Some(score);
                    frame = candidate;
                }
            }
        }
        let (mut w, mut h) = (0u32, 0u32);
        frame.GetSize(&mut w, &mut h).ok()?;
        if w == 0 || h == 0 {
            return None;
        }
        let s = (max_px as f64 / w.max(h) as f64).min(1.0);
        let (dw, dh) = (((w as f64 * s).round() as u32).max(1), ((h as f64 * s).round() as u32).max(1));
        let sc = f.CreateBitmapScaler().ok()?;
        sc.Initialize(&frame, dw, dh, WICBitmapInterpolationModeHighQualityCubic).ok()?;
        let cv = f.CreateFormatConverter().ok()?;
        cv.Initialize(&sc, &GUID_WICPixelFormat32bppPBGRA, WICBitmapDitherTypeNone, None, 0.0, WICBitmapPaletteTypeCustom).ok()?;
        let mut v = vec![0u8; (dw * dh * 4) as usize];
        cv.CopyPixels(std::ptr::null(), dw * 4, &mut v).ok()?;
        Pixmap::from_vec(v, IntSize::from_wh(dw, dh)?)
    }
}

#[cfg(test)]
#[test]
fn ico_selects_the_smallest_sufficient_frame_or_the_largest_available() {
    unsafe { let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED); }
    // Each frame has a distinct colour so simply resizing the first frame cannot pass.
    let ico = include_bytes!("../tests/fixtures/icon-sizes.ico");
    for (request, size, bgra) in [
        (16, 16, [0, 0, 255, 255]), (48, 48, [0, 128, 0, 255]),
        (91, 91, [255, 0, 0, 255]), (256, 128, [255, 0, 0, 255]),
    ] {
        let pm = image_bytes(ico, request).unwrap();
        assert_eq!((pm.width(), pm.height()), (size, size));
        assert_eq!(&pm.data()[..4], &bgra);
    }
}

/// Native pixel dimensions of an `HICON`'s underlying bitmap (always frees temporary GDI bitmaps).
pub fn icon_native_size(h: HICON) -> Option<(u32, u32)> {
    if h.0.is_null() {
        return None;
    }
    unsafe {
        let mut ii = windows::Win32::UI::WindowsAndMessaging::ICONINFO::default();
        windows::Win32::UI::WindowsAndMessaging::GetIconInfo(h, &mut ii).ok()?;
        let mut res = None;
        if !ii.hbmColor.is_invalid() {
            let mut bm = BITMAP::default();
            if GetObjectW(ii.hbmColor, size_of::<BITMAP>() as i32, Some(&mut bm as *mut _ as *mut c_void)) != 0
                && bm.bmWidth > 0
                && bm.bmHeight != 0
            {
                res = Some((bm.bmWidth as u32, bm.bmHeight.unsigned_abs()));
            }
        } else if !ii.hbmMask.is_invalid() {
            let mut bm = BITMAP::default();
            if GetObjectW(ii.hbmMask, size_of::<BITMAP>() as i32, Some(&mut bm as *mut _ as *mut c_void)) != 0
                && bm.bmWidth > 0
                && bm.bmHeight != 0
            {
                res = Some((bm.bmWidth as u32, (bm.bmHeight.unsigned_abs() / 2).max(1)));
            }
        }
        if !ii.hbmColor.is_invalid() {
            let _ = DeleteObject(ii.hbmColor);
        }
        if !ii.hbmMask.is_invalid() {
            let _ = DeleteObject(ii.hbmMask);
        }
        res
    }
}

/// Extract an `HICON` at its exact native pixel dimensions (never stretching small tray icons via GDI).
pub fn icon_pixmap_native(h: HICON, fallback_px: u32) -> Option<Pixmap> {
    let (w, ht) = icon_native_size(h)
        .map(|(w, ht)| (w.clamp(1, 256), ht.clamp(1, 256)))
        .unwrap_or((fallback_px.clamp(1, 256), fallback_px.clamp(1, 256)));
    icon_pixmap_wh(h, w, ht)
}

/// An HICON as premultiplied BGRA: drawn on black and on white, alpha from the difference (works for 32-bit
/// icons and for old masked ones alike).
pub fn icon_pixmap(h: HICON, px: u32) -> Option<Pixmap> {
    icon_pixmap_wh(h, px, px)
}

fn icon_pixmap_wh(h: HICON, w: u32, ht: u32) -> Option<Pixmap> {
    if h.0.is_null() || w == 0 || ht == 0 {
        return None;
    }
    let draw = |bg: u8| -> Option<Vec<u8>> {
        unsafe {
            let dc = CreateCompatibleDC(HDC::default());
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32, biWidth: w as i32, biHeight: -(ht as i32), biPlanes: 1,
                    biBitCount: 32, biCompression: BI_RGB.0, ..Default::default()
                },
                ..Default::default()
            };
            let mut bits = std::ptr::null_mut();
            if dc.0.is_null() { return None; }
            let Ok(bmp) = CreateDIBSection(dc, &bmi, DIB_RGB_COLORS, &mut bits, None, 0) else {
                let _ = DeleteDC(dc);
                return None;
            };
            let old = SelectObject(dc, bmp);
            std::ptr::write_bytes(bits as *mut u8, bg, (w * ht * 4) as usize);
            let ok = DrawIconEx(dc, 0, 0, h, w as i32, ht as i32, 0, HBRUSH::default(), DI_NORMAL).is_ok();
            let _ = GdiFlush();
            let v = std::slice::from_raw_parts(bits as *const u8, (w * ht * 4) as usize).to_vec();
            SelectObject(dc, old);
            let _ = DeleteObject(bmp);
            let _ = DeleteDC(dc);
            ok.then_some(v)
        }
    };
    let (b, wh) = (draw(0)?, draw(255)?);
    let mut out = vec![0u8; b.len()];
    for i in (0..b.len()).step_by(4) {
        // on black: c·a ; on white: c·a + (1 - a)·255  →  a = 255 - (white - black)
        let d = (0..3).map(|k| wh[i + k] as i32 - b[i + k] as i32).max().unwrap_or(0);
        let a = (255 - d).clamp(0, 255) as u8;
        for k in 0..3 {
            out[i + k] = b[i + k].min(a);
        }
        out[i + 3] = a;
    }
    Pixmap::from_vec(out, IntSize::from_wh(w, ht)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The first blur, one window per column, kept to check the faster one against.
    fn blur_reference(pm: &mut Pixmap, radius: f32) {
        let r = ((radius / 2.0) * 0.9).round().max(1.0) as usize;
        let (w, h) = (pm.width() as usize, pm.height() as usize);
        let data = pm.data_mut();
        let mut tmp = vec![0u8; data.len()];
        for _ in 0..3 {
            box_pass(data, &mut tmp, w, h, r, true);
            box_pass(&tmp, data, w, h, r, false);
        }
    }

    fn box_pass(src: &[u8], dst: &mut [u8], w: usize, h: usize, r: usize, horizontal: bool) {
        let (n, lines) = if horizontal { (w, h) } else { (h, w) };
        let idx = |line: usize, i: usize| if horizontal { (line * w + i) * 4 } else { (i * w + line) * 4 };
        let div = (2 * r + 1) as u32;
        for line in 0..lines {
            let mut acc = [0u32; 4];
            // window [-r, r] around 0, clamped (outside counts as transparent)
            for i in 0..=r.min(n - 1) {
                let p = idx(line, i);
                for c in 0..4 {
                    acc[c] += src[p + c] as u32;
                }
            }
            for i in 0..n {
                let p = idx(line, i);
                for c in 0..4 {
                    dst[p + c] = (acc[c] / div) as u8;
                }
                let add = i + r + 1;
                if add < n {
                    let q = idx(line, add);
                    for c in 0..4 {
                        acc[c] += src[q + c] as u32;
                    }
                }
                if i >= r {
                    let q = idx(line, i - r);
                    for c in 0..4 {
                        acc[c] -= src[q + c] as u32;
                    }
                }
            }
        }
    }


    #[test]
    fn blur_gives_the_same_pixels_as_the_simple_box_blur() {
        let mut seed = 12345u32;
        for &(w, h, radius) in &[(1, 1, 9.0), (3, 7, 30.0), (64, 33, 9.0), (200, 120, 45.0), (17, 300, 2.0), (40, 40, 600.0)] {
            let mut a = Pixmap::new(w, h).unwrap();
            for b in a.data_mut() {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                *b = (seed >> 16) as u8;
            }
            let mut b = a.clone();
            blur(&mut a, radius);
            blur_reference(&mut b, radius);
            assert!(a.data() == b.data(), "{w}x{h} radius {radius}");
        }
    }
    #[test]
    fn solid_background_is_the_desktop_colour() {
        let c = unsafe { windows::Win32::Graphics::Gdi::GetSysColor(windows::Win32::Graphics::Gdi::COLOR_BACKGROUND) };
        let p = super::solid_background(4, 2).unwrap();
        let px = p.pixel(3, 1).unwrap();
        assert_eq!((px.red(), px.green(), px.blue(), px.alpha()), ((c & 0xFF) as u8, (c >> 8 & 0xFF) as u8, (c >> 16 & 0xFF) as u8, 255));
    }

    #[test]
    fn wallpaper_loads_here() {
        unsafe { let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_APARTMENTTHREADED); }
        assert!(super::wallpaper(64, 36).is_some());
    }
}

/// Auto-adapt pure monochrome template tray icons (e.g. white Windows Speaker/Battery on light glass,
/// or black monochrome glyphs on dark glass) while leaving colored and boxed icons untouched.
pub fn adaptive_tray_icon(img: &Pixmap, light_glass: bool) -> Option<Pixmap> {
    let data = img.data();
    let (mut total, mut light_mono, mut dark_mono) = (0u32, 0u32, 0u32);
    for c in data.chunks_exact(4) {
        let a = c[3] as u32;
        if a < 64 {
            continue;
        }
        total += 1;
        let b = (c[0] as u32 * 255 / a).min(255);
        let g = (c[1] as u32 * 255 / a).min(255);
        let r = (c[2] as u32 * 255 / a).min(255);
        let hi = r.max(g).max(b);
        let lo = r.min(g).min(b);
        if hi - lo <= 26 {
            let avg = (r + g + b) / 3;
            if avg >= 195 {
                light_mono += 1;
            } else if avg <= 52 {
                dark_mono += 1;
            }
        }
    }
    if total == 0 {
        return None;
    }
    let target_bgra: [u32; 3] = if light_glass && light_mono * 100 >= total * 88 {
        [44, 30, 22] // crisp dark slate rgb(22, 30, 44) in BGRA
    } else if !light_glass && dark_mono * 100 >= total * 88 {
        [252, 248, 244] // crisp luminous white rgb(244, 248, 252) in BGRA
    } else {
        return None;
    };
    let mut out = Pixmap::new(img.width(), img.height())?;
    for (dst, src) in out.data_mut().chunks_exact_mut(4).zip(data.chunks_exact(4)) {
        let a = src[3] as u32;
        dst[0] = ((target_bgra[0] * a + 127) / 255) as u8;
        dst[1] = ((target_bgra[1] * a + 127) / 255) as u8;
        dst[2] = ((target_bgra[2] * a + 127) / 255) as u8;
        dst[3] = src[3];
    }
    Some(out)
}

#[test]
fn adaptive_tray_icon_inverts_monochrome_templates_only() {
    // Pure white template icon (Speaker / Battery) -> dark slate on light glass, untouched on dark glass
    let mut white_ico = Pixmap::new(16, 16).unwrap();
    white_ico.fill(tiny_skia::Color::from_rgba8(255, 255, 255, 255));
    let dark_tint = adaptive_tray_icon(&white_ico, true).expect("white template tinted for light glass");
    assert!(dark_tint.data()[2] < 50 && dark_tint.data()[3] == 255);
    assert!(adaptive_tray_icon(&white_ico, false).is_none());

    // Pure black template icon (3x3 grid / OpenAI) -> white on dark glass, untouched on light glass
    let mut black_ico = Pixmap::new(16, 16).unwrap();
    black_ico.fill(tiny_skia::Color::from_rgba8(18, 18, 18, 255));
    let light_tint = adaptive_tray_icon(&black_ico, false).expect("black template tinted for dark glass");
    assert!(light_tint.data()[2] > 220 && light_tint.data()[3] == 255);
    assert!(adaptive_tray_icon(&black_ico, true).is_none());

    // Colored icon (Red G) -> untouched in both modes
    let mut red_ico = Pixmap::new(16, 16).unwrap();
    red_ico.fill(tiny_skia::Color::from_rgba8(30, 40, 230, 255));
    assert!(adaptive_tray_icon(&red_ico, true).is_none());
    assert!(adaptive_tray_icon(&red_ico, false).is_none());
}

/// Weight coloured glyphs above their neutral tiles. The fixed sample
/// count keeps work independent of DPI and source icon resolution.
pub(crate) fn icon_reflection(icon:&Pixmap)->[u8;3] {
    let mut sum=[0u32;3];
    let mut weight=0;
    for j in 1..=5 {
        for i in 1..=5 {
            let index=((icon.height()*j/6)*icon.width()+icon.width()*i/6) as usize*4;
            let p=&icon.data()[index..index+4];
            if p[3]<160 {continue;}
            let chroma=p[0].max(p[1]).max(p[2])-p[0].min(p[1]).min(p[2]);
            let w=1+(chroma as u32/20).pow(2);
            for k in 0..3 {sum[k]+=p[k] as u32*w;}
            weight+=w;
        }
    }
    sum.map(|v|(v/weight.max(1)) as u8)
}

#[test]
fn icon_glow_favours_the_mark() {
    let mut i=Pixmap::new(6,6).unwrap();
    assert_eq!(icon_reflection(&i),[0;3]);
    i.data_mut().fill(255);
    for p in i.data_mut().chunks_exact_mut(4).skip(14).take(3) {
        p.copy_from_slice(&[255,64,12,255]);
    }
    let c=icon_reflection(&i);
    assert!(c[0]==255 && c[2]<50);
}

type SharedD3dEntry = (
    windows::Win32::Graphics::Direct3D11::ID3D11Device,
    windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext,
    bool, // is_warp
    u64,  // epoch
);

static D3D_DEV: std::sync::LazyLock<std::sync::Mutex<Option<SharedD3dEntry>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(None));

static D3D_CTX_LOCK: std::sync::LazyLock<std::sync::Mutex<()>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(()));

static D3D_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
static LAST_WARP_PROBE_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn d3d_now_ms() -> u64 {
    static T0: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    T0.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64 + 1
}

/// Monotonically increasing generation counter of the shared process-wide D3D11 device.
pub fn d3d_epoch() -> u64 {
    D3D_EPOCH.load(std::sync::atomic::Ordering::Acquire)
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

/// Process-wide shared D3D11 device + immediate context for all UI and live-capture surfaces
/// (`DockGpu`, `Genie`, `GpuSurface`, `Picker`, `Switcher`, `backdrop`).
/// Automatically recovers after device loss and periodically probes hardware upgrade if temporarily on WARP.
pub fn d3d() -> Option<(windows::Win32::Graphics::Direct3D11::ID3D11Device, windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext)> {
    let mut slot = D3D_DEV.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((dev, _, is_warp, _)) = slot.as_ref() {
        if unsafe { dev.GetDeviceRemovedReason() }.is_err() {
            *slot = None;
            D3D_EPOCH.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        } else if *is_warp {
            let now = d3d_now_ms();
            let prev = LAST_WARP_PROBE_MS.load(std::sync::atomic::Ordering::Relaxed);
            if now.saturating_sub(prev) >= 5_000 {
                LAST_WARP_PROBE_MS.store(now, std::sync::atomic::Ordering::Relaxed);
                if let Some((hw_dev, hw_ctx)) = try_new_hardware_d3d() {
                    let epoch = D3D_EPOCH.fetch_add(1, std::sync::atomic::Ordering::AcqRel) + 1;
                    *slot = Some((hw_dev, hw_ctx, false, epoch));
                }
            }
        }
    }
    if slot.is_none() {
        let (dev, ctx, is_warp) = new_d3d_with_kind()?;
        if is_warp {
            LAST_WARP_PROBE_MS.store(d3d_now_ms(), std::sync::atomic::Ordering::Relaxed);
        }
        let epoch = D3D_EPOCH.load(std::sync::atomic::Ordering::Acquire);
        *slot = Some((dev, ctx, is_warp, epoch));
    }
    slot.as_ref().map(|(dev, ctx, _, _)| (dev.clone(), ctx.clone()))
}

/// Immediately attempt to upgrade from a temporary WARP software device to hardware D3D11
/// (e.g. after `WM_DISPLAYCHANGE` or driver hot-reload). Returns true if upgraded.
pub fn try_upgrade_warp() -> bool {
    let _ctx_guard = D3D_CTX_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut slot = D3D_DEV.lock().unwrap_or_else(|e| e.into_inner());
    let on_warp = slot.as_ref().is_some_and(|(_, _, is_warp, _)| *is_warp);
    if !on_warp {
        return false;
    }
    LAST_WARP_PROBE_MS.store(d3d_now_ms(), std::sync::atomic::Ordering::Relaxed);
    if let Some((hw_dev, hw_ctx)) = try_new_hardware_d3d() {
        let epoch = D3D_EPOCH.fetch_add(1, std::sync::atomic::Ordering::AcqRel) + 1;
        *slot = Some((hw_dev, hw_ctx, false, epoch));
        return true;
    }
    false
}

/// Convenience accessor for the process-wide shared `ID3D11Device`.
#[allow(dead_code)]
pub fn d3d_device() -> Option<windows::Win32::Graphics::Direct3D11::ID3D11Device> {
    d3d().map(|(dev, _)| dev)
}

/// Clear the cached process-wide D3D11 device after `DXGI_ERROR_DEVICE_REMOVED` / `DXGI_ERROR_DEVICE_RESET`
/// so the next `d3d()` or `with_d3d()` call recreates it cleanly.
pub fn reset_d3d() {
    let mut slot = D3D_DEV.lock().unwrap_or_else(|e| e.into_inner());
    *slot = None;
    D3D_EPOCH.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
}

/// Execute a closure with serialized access to the process-wide D3D11 device and immediate context.
/// Prevents multi-thread immediate-context pipeline interleaving between main UI, `Picker`, `Switcher`, and `backdrop`.
pub fn with_d3d<R>(
    f: impl FnOnce(
        &windows::Win32::Graphics::Direct3D11::ID3D11Device,
        &windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext,
    ) -> R,
) -> Option<R> {
    let _ctx_guard = D3D_CTX_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (dev, ctx) = d3d()?;
    Some(f(&dev, &ctx))
}

/// Execute a closure with serialized access to the shared immediate context ONLY if `expected` is still
/// the active shared `ID3D11Device`. Returns `None` cleanly if `reset_d3d()` replaced the device.
pub fn with_d3d_if_same<R>(
    expected: &windows::Win32::Graphics::Direct3D11::ID3D11Device,
    f: impl FnOnce(&windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext) -> R,
) -> Option<R> {
    let _ctx_guard = D3D_CTX_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let ctx = {
        let slot = D3D_DEV.lock().unwrap_or_else(|e| e.into_inner());
        let (dev, ctx, _, _) = slot.as_ref()?;
        if dev.as_raw() != expected.as_raw() {
            return None;
        }
        ctx.clone()
    };
    Some(f(&ctx))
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

fn try_new_hardware_d3d() -> Option<(windows::Win32::Graphics::Direct3D11::ID3D11Device, windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext)> {
    use windows::core::Interface;
    use windows::Win32::Graphics::Direct3D::{
        D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_10_1, D3D_FEATURE_LEVEL_11_0,
    };
    use windows::Win32::Graphics::Direct3D11::*;
    let (mut dev, mut ctx) = (None, None);
    let levels = [D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_10_1];
    let ok = unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            windows::Win32::Foundation::HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&levels),
            D3D11_SDK_VERSION,
            Some(&mut dev),
            None,
            Some(&mut ctx),
        )
        .is_ok()
    };
    if !ok {
        return None;
    }
    let (dev, ctx): (ID3D11Device, ID3D11DeviceContext) = (dev?, ctx?);
    if let Ok(mt) = ctx.cast::<ID3D11Multithread>() {
        let _ = unsafe { mt.SetMultithreadProtected(true) };
    }
    Some((dev, ctx))
}

fn new_d3d_with_kind() -> Option<(windows::Win32::Graphics::Direct3D11::ID3D11Device, windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext, bool)> {
    if let Some((dev, ctx)) = try_new_hardware_d3d() {
        return Some((dev, ctx, false));
    }
    use windows::core::Interface;
    use windows::Win32::Graphics::Direct3D::{
        D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL_10_1, D3D_FEATURE_LEVEL_11_0,
    };
    use windows::Win32::Graphics::Direct3D11::*;
    let (mut dev, mut ctx) = (None, None);
    let levels = [D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_10_1];
    let ok = unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_WARP,
            windows::Win32::Foundation::HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&levels),
            D3D11_SDK_VERSION,
            Some(&mut dev),
            None,
            Some(&mut ctx),
        )
        .is_ok()
    };
    if !ok {
        return None;
    }
    let (dev, ctx): (ID3D11Device, ID3D11DeviceContext) = (dev?, ctx?);
    if let Ok(mt) = ctx.cast::<ID3D11Multithread>() {
        let _ = unsafe { mt.SetMultithreadProtected(true) };
    }
    Some((dev, ctx, true))
}

#[cfg(test)]
mod d3d_shared_tests {
    use super::*;
    use windows::core::Interface;

    #[test]
    fn shared_d3d_returns_single_device_across_threads() {
        let (dev_main, _) = d3d().expect("D3D11 device");
        let main_ptr = dev_main.as_raw() as usize;
        let worker_ptr = std::thread::spawn(|| {
            with_d3d(|dev, _ctx| dev.as_raw() as usize).expect("with_d3d on worker thread")
        })
        .join()
        .unwrap();
        assert_eq!(main_ptr, worker_ptr);
        assert!(with_d3d_if_same(&dev_main, |_| true).unwrap_or(false));
    }
}
