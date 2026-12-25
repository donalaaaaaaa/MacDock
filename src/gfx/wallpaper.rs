//! Desktop wallpaper capture, solid-color fallback, and 1:1 dock/menu-bar strip cropping.

use super::*;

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
pub(super) fn solid_background(fw: u32, fh: u32) -> Option<Pixmap> {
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

