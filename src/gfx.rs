//! Drawing helpers: the layered-window surface, rounded rects, the wallpaper frost and GDI text masks.
//! Everything is premultiplied BGRA, the layout UpdateLayeredWindow wants, so tiny-skia renders straight
//! into the DIB with no copy. Colours are given as (b, g, r, a) for that reason.

use std::ffi::c_void;
use std::mem::size_of;
use std::ptr::null_mut;

use tiny_skia::{IntSize, Path, PathBuilder, Pixmap, PixmapMut};
use windows::core::{Interface, PCWSTR};
use windows::Win32::Foundation::{BOOL, COLORREF, GENERIC_READ, HWND, LPARAM, POINT, RECT, SIZE};
use windows::Win32::Storage::Xps::{PrintWindow, PRINT_WINDOW_FLAGS};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
use windows::Win32::UI::WindowsAndMessaging::{
    DrawIconEx, HICON, DI_NORMAL, EnumWindows, GetClassNameW, GetWindowRect, IsWindowVisible, SystemParametersInfoW, UpdateLayeredWindow, SPI_GETDESKWALLPAPER, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, ULW_ALPHA,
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

// Exact critically damped response. Share one decay factor across the row.
pub(crate) fn glide(value: f64, goal: f64, speed: &mut f64, step: (f64,f64,f64)) -> f64 {
    let (dt, omega, decay) = step;
    let joint = *speed + omega*(value-goal);
    let next = goal + (value-goal + joint*dt)*decay;
    *speed = (*speed - omega*joint*dt)*decay;
    if (next-goal).abs() < 0.001 && speed.abs() < 0.06 {
        *speed = 0.;
        goal
    } else { next }
}

/// Shared reveal curve. Finite duration and zero velocity at the resting end.
pub fn reveal(t: f32) -> f32 {
    let p = t.clamp(0., 1.);
    // Critically damped start, with a cubic envelope to stop at exactly t=1.
    1. - (1. - p).powi(3) * (1. + 6. * p) * (-3. * p).exp()
}

#[test]
fn reveal_settles_without_overshoot() {
    assert_eq!((reveal(-1.), reveal(2.)), (0., 1.));
    for i in 0..1000 {
        assert!(reveal(i as f32 / 1000.) <= reveal((i+1) as f32 / 1000.));
    }
    assert!(1. - reveal(0.99) < 0.00001);
}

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

    pub fn pixmap(&mut self) -> PixmapMut<'_> {
        let len = (self.w * self.h * 4) as usize;
        let bytes = unsafe { std::slice::from_raw_parts_mut(self.bits, len) };
        PixmapMut::from_bytes(bytes, self.w, self.h).unwrap()
    }

    /// Push the pixels to the layered window and move/resize it in the same call.
    pub fn present(&self, hwnd: HWND, x: i32, y: i32) {
        self.present_alpha(hwnd, x, y, 255);
    }

    /// [`present`](Self::present) with the whole window at `alpha` (fading it costs nothing this way).
    pub fn present_alpha(&self, hwnd: HWND, x: i32, y: i32, alpha: u8) {
        unsafe {
            let blend = BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, SourceConstantAlpha: alpha, AlphaFormat: AC_SRC_ALPHA as u8, ..Default::default() };
            let pos = POINT { x, y };
            let size = SIZE { cx: self.w as i32, cy: self.h as i32 };
            let src = POINT::default();
            let _ = UpdateLayeredWindow(hwnd, HDC::default(), Some(&pos), Some(&size), self.dc, Some(&src), COLORREF(0), Some(&blend), ULW_ALPHA);
        }
    }

    /// Push only part of the surface (`src` origin, `w` x `h`) and put the window at `dst` with that size,
    /// the whole layer faded by `alpha` (0..=255).
    pub fn present_part_alpha(&self, hwnd: HWND, dst: (i32, i32), src: (i32, i32), w: i32, h: i32, alpha: u8) {
        unsafe {
            let blend = BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, SourceConstantAlpha: alpha, AlphaFormat: AC_SRC_ALPHA as u8, ..Default::default() };
            let pos = POINT { x: dst.0, y: dst.1 };
            let size = SIZE { cx: w.max(1), cy: h.max(1) };
            let sp = POINT { x: src.0, y: src.1 };
            let _ = UpdateLayeredWindow(hwnd, HDC::default(), Some(&pos), Some(&size), self.dc, Some(&sp), COLORREF(0), Some(&blend), ULW_ALPHA);
        }
    }



    // Only dirty coordinates are copied. Unchanged pixels stay in the compositor.
    pub fn present_dirty(&self,hwnd:HWND,dirty:RECT)->bool {
        use windows::Win32::UI::WindowsAndMessaging::{UPDATELAYEREDWINDOWINFO,UpdateLayeredWindowIndirect};
        let size=SIZE{cx:self.w as i32,cy:self.h as i32};
        let src=POINT::default();
        let blend=BLENDFUNCTION{BlendOp:AC_SRC_OVER as u8,SourceConstantAlpha:255,AlphaFormat:AC_SRC_ALPHA as u8,..Default::default()};
        let info=UPDATELAYEREDWINDOWINFO{
            cbSize:size_of::<UPDATELAYEREDWINDOWINFO>() as u32,hdcSrc:self.dc,
            psize:&size,pptSrc:&src,pblend:&blend,dwFlags:ULW_ALPHA,prcDirty:&dirty,..Default::default()
        };
        unsafe{UpdateLayeredWindowIndirect(hwnd,&info).as_bool()}
    }

    pub(crate) fn dc(&self) -> HDC { self.dc }

    pub fn bytes(&mut self) -> &mut [u8] {
        let len = (self.w * self.h * 4) as usize;
        unsafe { std::slice::from_raw_parts_mut(self.bits, len) }
    }
}

/// Change only a layered window's overall opacity, keeping its pixels (safe from any thread).
pub fn set_alpha(hwnd: HWND, alpha: u8) {
    unsafe {
        let blend = BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, SourceConstantAlpha: alpha, AlphaFormat: AC_SRC_ALPHA as u8, ..Default::default() };
        let _ = UpdateLayeredWindow(hwnd, HDC::default(), None, None, HDC::default(), None, COLORREF(0), Some(&blend), ULW_ALPHA);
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

// Read only the immutable, already refracted background. No screen capture or
// allocation per movement. Local coordinates in pixels, distinct from the DIB.
pub fn moving_lens(dst:&mut PixmapMut,src:&Pixmap,origin:(i32,i32),focus:(f32,f32),
                   bounds:(f32,f32,f32,f32),dpi:f32,power:f32) {
    if power<=0. {return}
    let (left,top,w,h)=bounds;
    let (cx,cy)=focus;
    let (ox,oy)=origin;
    let width=dst.width() as i32;
    let height=dst.height() as i32;
    let stride=src.width() as i32;
    let rad=112.*dpi;
    let lo=((cx-rad).floor() as i32).max(0).max(ox);
    let hi=((cx+rad).ceil() as i32).min(width).min(ox+stride);
    let data=src.data();
    let out=dst.data_mut();
    for y in (top.floor() as i32).max(oy).max(0)..((top+h).ceil() as i32).min(height).min(oy+src.height() as i32) {
        let v=(y as f32+0.5-top)/h;
        let dy=y as f32+0.5-cy;
        let edge=v.min(1.-v).max(0.);
        let rim=(1.-edge*12.).max(0.).powi(2);
        for x in lo..hi {
            let dx=x as f32+0.5-cx;
            let u=dx/rad;
            let fall=(1.-u*u-(dy/rad).powi(2)).max(0.).powi(2)*power;
            if fall<0.001 {continue}
            let i=((y*width+x)*4) as usize;
            if data[(((y-oy)*stride+x-ox)*4+3) as usize]<8 {continue}
            let alpha=out[i+3] as f32;
            if alpha<8. {continue}
            let sx=(x-ox) as f32-dx*0.12*fall;
            let sy=(y-oy) as f32-dy*0.19*fall;
            let (ix,iy)=(sx.floor() as i32,sy.floor() as i32);
            if ix<0 || ix+1>=stride || iy<0 || iy+1>=src.height() as i32 {continue}
            let j=((iy*stride+ix)*4) as usize;
            let k=j+stride as usize*4;
            let (fx,fy)=(sx-ix as f32,sy-iy as f32);
            // No painted stripe through the centre. Reflect only along the
            // two lips, with a common horizontal centre at every height.
            let gleam=rim*fall*(if v<0.5 {0.31}else{0.17});
            let shade=(1.-(edge-0.085).abs()*16.).max(0.)*fall*0.055;
            let ends=((x as f32-left).min(left+w-x as f32)/(h*0.45)).clamp(0.,1.);
            for c in 0..3 {
                let mix=|a:usize|data[a+c] as f32*(1.-fx)+data[a+c+4] as f32*fx;
                let sample=mix(j)*(1.-fy)+mix(k)*fy;
                let base=out[i+c] as f32;
                let bent=(base+(sample-base)*fall*ends)*(1.-shade);
                out[i+c]=(bent+(alpha-bent)*gleam*[1.,0.93,0.81][c]).min(alpha).round() as u8;
            }
        }
    }
}

#[test]
fn flat_glass_has_no_sweeping_stripe() {
    let mut src=Pixmap::new(260,60).unwrap();
    src.fill(tiny_skia::Color::from_rgba8(36,61,87,220));
    let mut dst=src.clone();
    moving_lens(&mut dst.as_mut(),&src,(0,0),(130.,26.),(0.,0.,260.,60.),1.,1.);
    assert_eq!(&dst.data()[10*260*4..50*260*4],&src.data()[10*260*4..50*260*4]);
    assert_ne!(dst.data(),src.data());
}

#[test]
fn moving_lens_is_local_and_preserves_coverage(){
    let mut src=Pixmap::new(360,54).unwrap();
    for (i,p) in src.data_mut().chunks_exact_mut(4).enumerate(){
        p.copy_from_slice(&[(i%137) as u8,35,62,160]);
    }
    let mut dst=src.clone();
    moving_lens(&mut dst.as_mut(),&src,(0,0),(170.,27.),(0.,0.,360.,54.),1.,1.);
    assert_ne!(src.data(),dst.data());
    for (i,(a,b)) in src.data().chunks_exact(4).zip(dst.data().chunks_exact(4)).enumerate(){
        if !(58..282).contains(&(i%360)){assert_eq!(a,b);}
        assert_eq!(a[3],b[3]);
        assert!(b[..3].iter().all(|v|*v<=b[3]));
    }
}

/// Same sRGB light falloff and rim on every BGRA glass surface.
pub fn glass_light(pm:&mut PixmapMut, tf:tiny_skia::Transform, rect:(f32,f32,f32,f32),
                   r:f32, center:(f32,f32), radius:f32, color:(u8,u8,u8,u8), rim:u8) {
        use tiny_skia::{FillRule,Paint,Transform,Color};
        use tiny_skia::{GradientStop,RadialGradient,Point,SpreadMode,Stroke};
        let (x,y,w,h)=rect;
        let (mx,my)=center;
        if mx<x-radius || mx>x+w+radius || my<y-radius || my>y+h+radius {return}
        let Some(path)=rrect(x,y,w,h,r) else{return};
        let pt=Point::from_xy(mx,my);
        let (red,g,b,a)=color;
        for (edge,alpha) in [(false,a),(true,rim)] {
            if alpha==0 {continue}
            let stop=|t,k|GradientStop::new(t,Color::from_rgba8(b,g,red,k));
            let Some(shader)=RadialGradient::new(pt,pt,radius,
                vec![stop(0.,alpha),stop(0.46,alpha/2),stop(1.,0)],SpreadMode::Pad,Transform::identity()) else {continue};
            let paint=Paint{shader,anti_alias:true,..Default::default()};
            if edge {
                pm.stroke_path(&path,&paint,&Stroke{width:1.15,..Default::default()},tf,None);
            } else {
                pm.fill_path(&path,&paint,FillRule::Winding,tf,None);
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

/// Clip before conversion. Independent tiles should never each decode a monitor-sized bitmap.
pub fn widget_wallpaper((x, y): (i32, i32), w: u32, h: u32) -> Option<Pixmap> {
    if let Some((src, at)) = desktop_shot() {
        let r = RECT { left: x - at.left, top: y - at.top, right: x - at.left + w as i32, bottom: y - at.top + h as i32 };
        if let Some(p) = fill_from(&src, Some(wall_crop(r,at)), w, h).filter(|p| has_rgb(p.data())) { return Some(p); }
    }
    let mon = crate::display::at_point(windows::Win32::Foundation::POINT { x: x + 48, y: y + 48 }).rect;
    let mut out = Pixmap::new(w, h)?;
    out.fill(tiny_skia::Color::from_rgba8(0x40, 0x30, 0x28, 0xFF));
    if let Some(full) = wallpaper_on(Some(mon), (mon.right-mon.left) as u32, (mon.bottom-mon.top) as u32) {
        out.draw_pixmap(mon.left-x, mon.top-y, full.as_ref(), &tiny_skia::PixmapPaint::default(), tiny_skia::Transform::identity(), None);
    }
    Some(out)
}

/// What the desktop shows on the monitor at `mon` (screen px; None = the primary one), fitted to `fw` x `fh`.
/// The desktop window is rendered as it is on screen (PrintWindow), so every kind of background works: a picture,
/// a slideshow, Spotlight, a solid colour, a different picture per monitor, or a live wallpaper app hosted under it.
/// If that fails, the wallpaper file is read as before.
pub fn wallpaper_on(mon: Option<RECT>, fw: u32, fh: u32) -> Option<Pixmap> {
    let mon = mon.unwrap_or_else(|| crate::display::Display::primary().rect);
    if let Some(p) = desktop_shot().and_then(|(src, at)| {
        let r = RECT { left: mon.left - at.left, top: mon.top - at.top, right: mon.right - at.left, bottom: mon.bottom - at.top };
        // PrintWindow may succeed with a blank monitor. Check each crop
        // separately; the file/solid fallback can still supply real black.
        fill_from(&src, Some(wall_crop(r,at)), fw, fh).filter(|p| has_rgb(p.data()))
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
static DESKTOP_SHOT: std::sync::Mutex<Option<(std::time::Instant, SendBitmap, RECT)>> = std::sync::Mutex::new(None);

struct SendBitmap(IWICBitmap);
// WIC bitmaps are free-threaded
unsafe impl Send for SendBitmap {}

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
fn desktop_shot() -> Option<(IWICBitmapSource, RECT)> {
    let mut cache = DESKTOP_SHOT.lock().ok()?;
    if let Some((t, b, r)) = cache.as_ref() {
        if t.elapsed() < std::time::Duration::from_millis(850) {
            return Some((b.0.cast().ok()?, *r));
        }
    }
    let (bmp, r) = render_desktop()?;
    let at = std::time::Instant::now();
    *cache = Some((at, SendBitmap(bmp.clone()), r));
    if PROBE_SHOT.get().is_some() {
        PROBE_SHOT.set(Some(at));
        return Some((bmp.cast().ok()?, r));
    }
    // only the burst of asks after one wallpaper change shares it, so it need not stay (16-28 MB on a big screen)
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(900));
        let initialized = unsafe { windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED).is_ok() };
        if let Ok(mut c) = DESKTOP_SHOT.lock() {
            if c.as_ref().is_some_and(|(t, ..)| *t == at) {
                *c = None;
            }
        }
        if initialized { unsafe { windows::Win32::System::Com::CoUninitialize() }; }
    });
    Some((bmp.cast().ok()?, r))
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
fn render_desktop() -> Option<(IWICBitmap, RECT)> {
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
                // the desktop is opaque; GDI leaves alpha at 0
                let (w,h)=if half_wall(r) {
                    // Compact in place before WIC copies the DIB. Each source
                    // block is read in full before its first pixel is overwritten.
                    let stride=w as usize*4;
                    for y in 0..h as usize/2 {
                        for x in 0..w as usize/2 {
                            let src=2*y*stride+8*x;
                            let dst=y*(stride/2)+4*x;
                            for c in 0..3 {
                                let i=src+c;
                                px[dst+c]=((px[i] as u16+px[i+4] as u16+px[i+stride] as u16+px[i+stride+4] as u16+2)/4) as u8;
                            }
                            px[dst+3]=255;
                        }
                    }
                    (w/2,h/2)
                } else {
                    px.chunks_exact_mut(4).for_each(|p| p[3] = 255);
                    (w,h)
                };
                let px=&px[..(w*h*4) as usize];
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
        Some((out?, r))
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

// Optional optical sizes derived from the packaged Inter variable font.
// GDI cannot reliably select optical size on a variable font by family name.
static WIDGET_FACES: std::sync::OnceLock<(bool,bool)> = std::sync::OnceLock::new();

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
        WIDGET_FACES.get_or_init(||(add("PlateDisplay.ttf"),add("PlateText.ttf")));
        base
    });
}

#[test]
#[ignore = "requires the packaged fonts directory beside the test binary"]
fn private_faces_resolve_in_gdi() {
    load_fonts();
    assert_eq!(PRIVATE_FONTS.get(), Some(&(true, true)));
    for (s,face,weight) in [("Settings","Inter",400),("程序坞","Source Han Sans CN",400),
        ("22:58","Plate Display",300),("6°","Plate Display",250),("32%","Plate Text",600)] {
        let f = widget_type(s, Font {face: ui_face(),px:28,weight}).0;
        assert_eq!(f.face, face);
        unsafe {
            let dc = CreateCompatibleDC(HDC::default());
            let font = make_font(f);
            let old = SelectObject(dc, font);
            let mut name = [0; 64];
            let n = GetTextFaceW(dc, Some(&mut name));
            SelectObject(dc, old);
            let _ = DeleteObject(font);
            let _ = DeleteDC(dc);
            assert!(n > 0);
            let actual = String::from_utf16_lossy(&name[..n as usize]);
            let actual = actual.trim_end_matches('\0');
            assert!(actual == face || (face == "Source Han Sans CN" && actual == "思源黑体 CN"), "{actual}");
        }
        assert!(smooth_text(s, f).unwrap().data().iter().any(|b| *b != 0));
    }
}

fn text_face(s: &str, mut f: Font) -> Font {
    if INTERFACE_FACE.load(std::sync::atomic::Ordering::Relaxed) != 0 || f.face != ui_face() { return f; }
    if let Some(&(latin, han)) = PRIVATE_FONTS.get() {
        if latin && s.is_ascii() { f.face = "Inter"; }
        else if han && s.chars().any(|c| matches!(c, '。'..='ヿ' | '㐀'..='鿿' | '！'..='￯')) {
            f.face = "Source Han Sans CN";
        }
    }
    f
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

/// Text in a colour (r, g, b) as a premultiplied BGRA pixmap, sized to the text's cell.
pub fn text_ex(s: &str, f: Font, rgb: (u8, u8, u8)) -> Option<Pixmap> {
    cached_text(s, f, rgb, 1)
}

fn widget_type(s:&str, mut f:Font) -> (Font,u8) {
    if f.face==ui_face() && INTERFACE_FACE.load(std::sync::atomic::Ordering::Relaxed)==0 {
        if PRIVATE_FONTS.get().is_some_and(|p|p.0) && s.chars().all(|c| c.is_ascii() || "°–−·…".contains(c)) {
            f.face="Inter";
        } else { f=text_face(s,f); }
        // The bundled CJK face is Regular. GDI synthetic bold closes counters.
        if f.face=="Source Han Sans CN" {f.weight=400;}
        if f.face=="Inter" {
            let (display,text)=WIDGET_FACES.get().copied().unwrap_or_default();
            if display && f.weight<=400 && f.px>=20 && s.bytes().any(|c| c.is_ascii_digit()) {
                f.face="Plate Display";
                f.weight=400;
            } else if text && f.weight>=500 {
                f.face="Plate Text";
                f.weight=400;
            } else { f.weight=f.weight.clamp(350,550); }
        }
    }
    let samples=if f.px<=26 && s.len()<=256 {4} else {2};
    (f,samples)
}

pub fn widget_height(f: Font) -> f32 {
    let (f,n) = widget_type("8",f);
    measure("8",Font {px:f.px*n as i32,..f}).1 as f32/n as f32
}

pub fn widget_width(s:&str,f:Font)->f32 {
    let (f,n)=widget_type(s,f);
    measure(s,Font {px:f.px*n as i32,..f}).0 as f32/n as f32
}

pub fn widget_text(s: &str, f: Font, rgb: (u8,u8,u8)) -> Option<Pixmap> {
    let (f,n)=widget_type(s,f);
    cached_text(s, f, rgb, n)
}

/// Font is already measured at twice the target size. Cache the final
/// coverage mask so panel animations never resample the glyphs again.
pub fn panel_text(s:&str, doubled:Font, rgb:(u8,u8,u8))->Option<Pixmap> {
    cached_text(s,doubled,rgb,3)
}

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
    } else if smooth==4 {
        // Average all sixteen coverage samples. A single bilinear lookup would
        // skip twelve of them and leave stems uneven at small point sizes.
        let mask=text_gdi(s,Font {px:f.px*4,..f},rgb)?;
        let mut out=Pixmap::new(mask.width().div_ceil(4),mask.height().div_ceil(4))?;
        let width=mask.width() as usize;
        let stride=out.width() as usize;
        for (i,p) in out.data_mut().chunks_exact_mut(4).enumerate() {
            let (x,y)=(i%stride*4,i/stride*4);
            let mut sum=0u32;
            for j in y..(y+4).min(mask.height() as usize) {
                for k in x..(x+4).min(width) { sum+=mask.data()[(j*width+k)*4+3] as u32; }
            }
            let a=(sum+8)/16;
            let strength = if f.face=="Source Han Sans CN" {790} else {1050};
            let a=a+a*(255-a)/strength;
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
        if rgb == (255, 255, 255) && f.px <= 24 && matches!(f.face, "Inter" | "Source Han Sans CN") {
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

type ShadowKey = (u32, u32, u32, (u8, u8, u8, u8));
thread_local! {
    static RR_SHADOW: std::cell::RefCell<Option<(ShadowKey, Pixmap, f32, f32)>> = const { std::cell::RefCell::new(None) };
}

/// A rounded rect's soft shadow at any height, cheaply: a short one is blurred once per width and corner, and a
/// taller one is its top half, its middle row repeated, then its bottom half (rows clear of the corners and the
/// blur are all alike). Spotlight's glass grows every frame; blurring the whole shadow each time took ~20 ms.
pub fn rrect_shadow(x: f32, y: f32, w: f32, h: f32, r: f32, radius: f32, rgba: (u8, u8, u8, u8)) -> Option<(Pixmap, f32, f32)> {
    let pad = (radius * 2.0).ceil() + 2.0;
    let h0 = (2.0 * (r + pad) + 4.0).ceil();
    if h <= h0 {
        return shadow(&rrect(x, y, w, h, r)?, radius, rgba);
    }
    let key = (w.to_bits(), r.to_bits(), radius.to_bits(), rgba);
    RR_SHADOW.with(|c| {
        let mut c = c.borrow_mut();
        if c.as_ref().is_none_or(|e| e.0 != key) {
            let (pm, ox, oy) = shadow(&rrect(0.0, 0.0, w, h0, r)?, radius, rgba)?;
            *c = Some((key, pm, ox, oy));
        }
        let (_, base, ox, oy) = c.as_ref()?;
        let extra = (h - h0).round() as usize;
        let (bw, bh) = (base.width() as usize, base.height() as usize);
        let mut out = Pixmap::new(bw as u32, (bh + extra) as u32)?;
        let (src, dst) = (base.data(), out.data_mut());
        let row = bw * 4;
        let m = bh / 2;
        dst[..m * row].copy_from_slice(&src[..m * row]);
        for k in 0..extra {
            dst[(m + k) * row..(m + k + 1) * row].copy_from_slice(&src[m * row..(m + 1) * row]);
        }
        dst[(m + extra) * row..].copy_from_slice(&src[m * row..]);
        Some((out, x + ox, y + oy))
    })
}

/// Three box blurs ≈ a gaussian with sigma ≈ radius / 2. Works on premultiplied data, all four channels.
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

/// A white wash over `pm`, fading from alpha `a0` at device row `top` to `a1` at `top + h` (rows relative to
/// the pixmap), only where `pm` is already covered, so the shape's edge stays put.
pub fn white_wash(pm: &mut Pixmap, top: f32, h: f32, a0: u8, a1: u8) {
    let w = pm.width() as usize;
    for (row, line) in pm.data_mut().chunks_exact_mut(w * 4).enumerate() {
        let u = ((row as f32 + 0.5 - top) / h.max(1.0)).clamp(0.0, 1.0);
        let a = (a0 as f32 + (a1 as f32 - a0 as f32) * u).round() as u32;
        if a == 0 {
            continue;
        }
        for px in line.chunks_exact_mut(4) {
            let cov = px[3] as u32;
            if cov == 0 {
                continue;
            }
            let s = a * cov / 255; // white at alpha a, clipped to this pixel's coverage
            let k = 255 - s;
            for c in &mut px[..3] {
                *c = (s + (*c as u32 * k + 127) / 255).min(cov) as u8;
            }
        }
    }
}

/// `white_wash` with a shade laid down first (`shade` = colour and alpha), in the same single pass: a glass
/// window's tint and wash, which as two tiny-skia fills cost a few ms a frame while Spotlight grows.
pub fn shade_wash(pm: &mut Pixmap, top: f32, h: f32, shade: (u8, u8, u8, u8), a0: u8, a1: u8) {
    let w = pm.width() as usize;
    let sa = shade.3 as u32;
    for (row, line) in pm.data_mut().chunks_exact_mut(w * 4).enumerate() {
        let u = ((row as f32 + 0.5 - top) / h.max(1.0)).clamp(0.0, 1.0);
        let a = (a0 as f32 + (a1 as f32 - a0 as f32) * u).round() as u32;
        let row_shade = (sa as f32 * (0.48 + 0.52 * (u*h/2.5).min(1.))) as u32;
        for px in line.chunks_exact_mut(4) {
            let cov = px[3] as u32;
            if cov == 0 {
                continue;
            }
            let t = row_shade * cov / 255;
            let s = a * cov / 255;
            // pixels are BGRA: the shade's blue goes first
            for (c, sc) in px[..3].iter_mut().zip([shade.2, shade.1, shade.0]) {
                let v = (sc as u32 * t + *c as u32 * (255 - t) + 127) / 255;
                *c = (s + (v * (255 - s) + 127) / 255).min(cov) as u8;
            }
        }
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

/// A light blur (about 1 px): two [1 2 1] passes each way, in integers. Cheap enough to run on every
/// frame of video behind the dock.
pub fn soften(pm: &mut Pixmap) {
    let (w, h) = (pm.width() as usize, pm.height() as usize);
    if w < 3 || h < 3 {
        return;
    }
    let data = pm.data_mut();
    let mut tmp = vec![0u8; data.len()];
    let row = w * 4;
    for _ in 0..2 {
        // horizontal: data -> tmp
        for y in 0..h {
            let (s, d) = (&data[y * row..][..row], &mut tmp[y * row..][..row]);
            d[..4].copy_from_slice(&s[..4]);
            d[row - 4..].copy_from_slice(&s[row - 4..]);
            for i in 4..row - 4 {
                d[i] = ((s[i - 4] as u16 + 2 * s[i] as u16 + s[i + 4] as u16 + 2) >> 2) as u8;
            }
        }
        // vertical: tmp -> data
        data[..row].copy_from_slice(&tmp[..row]);
        data[(h - 1) * row..].copy_from_slice(&tmp[(h - 1) * row..]);
        for y in 1..h - 1 {
            let (a, b, c) = (&tmp[(y - 1) * row..][..row], &tmp[y * row..][..row], &tmp[(y + 1) * row..][..row]);
            let d = &mut data[y * row..][..row];
            for i in 0..row {
                d[i] = ((a[i] as u16 + 2 * b[i] as u16 + c[i] as u16 + 2) >> 2) as u8;
            }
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

/// Integrate the original premultiplied pixels over the destination grid.
/// Each source texel spans at most two columns and two rows. No per-frame
/// allocations or intermediate rounding; outside the artwork is transparent.
pub(crate) fn sample_icon(src:&Pixmap, dst:&mut Pixmap, x:f32, y:f32, side:f32) {
    let n=src.width() as usize;
    let stride=dst.width() as usize;
    debug_assert!(n<=192 && src.height()==src.width() && side<=n as f32);
    debug_assert!(stride >= (x+side).ceil() as usize && dst.height() >= (y+side).ceil() as u32);
    let scale=side/n as f32;
    let split=|start:f32,i:usize| {
        let pos=start+i as f32*scale;
        let j=pos.floor() as usize;
        let end=start+(i+1) as f32*scale;
        let edge=j as f32+1.;
        (j,end.min(edge)-pos,(end-edge).max(0.))
    };
    let mut cols=[(0usize,0f32,0f32);192];
    for (i,col) in cols[..n].iter_mut().enumerate() {*col=split(x,i);}
    let mut line=[[0f32;4];193];
    let mut sum=[[0f32;4];193];
    let out=dst.data_mut();
    out.fill(0);
    let count=(x+side).ceil() as usize;
    let emit=|out:&mut [u8],row:usize,buf:&[[f32;4]]| {
        for (p,v) in out[row*stride*4..].chunks_exact_mut(4).zip(&buf[..count]) {
            for k in 0..4 {p[k]=(v[k]+0.5) as u8;}
        }
    };
    let mut row=0;
    for (i,pixels) in src.data().chunks_exact(n*4).enumerate() {
        line[..count].fill([0.;4]);
        for (p,&(j,a,b)) in pixels.chunks_exact(4).zip(&cols[..n]) {
            for k in 0..4 {
                line[j][k]+=p[k] as f32*a;
                line[j+1][k]+=p[k] as f32*b;
            }
        }
        let (j,a,b)=split(y,i);
        if row!=j {
            emit(out,row,&sum);
            sum[..count].fill([0.;4]);
            row=j;
        }
        for t in 0..count {
            for k in 0..4 {sum[t][k]+=line[t][k]*a;}
        }
        if b>0. {
            emit(out,row,&sum);
            row+=1;
            for t in 0..count {
                for k in 0..4 {sum[t][k]=line[t][k]*b;}
            }
        }
    }
    emit(out,row,&sum);
}

#[test]
fn tight_icon_cache_matches_full_sample() {
    let mut src=Pixmap::new(128,128).unwrap();
    for (i,p) in src.data_mut().chunks_exact_mut(4).enumerate() {
        p.copy_from_slice(&[i as u8,(i/128) as u8,120,255]);
    }
    for size in [32.,46.75,63.,79.5,96.,127.75] {
        let mut full=Pixmap::new(129,129).unwrap();
        let n=(size as f32).ceil() as u32+1;
        let mut small=Pixmap::new(n,n).unwrap();
        for x in [0.,0.125,0.984375] {
            sample_icon(&src,&mut full,x,x,size);
            sample_icon(&src,&mut small,x,x,size);
            for (a,b) in full.data().chunks_exact(129*4).zip(small.data().chunks_exact(n as usize*4)) {
                assert_eq!(&a[..b.len()],b);
                assert!(a[b.len()..].iter().all(|&p|p==0));
            }
        }
    }
}

#[test]
fn icon_returns_to_rest_without_pixel_snap() {
    let mut src=Pixmap::new(59,59).unwrap();
    src.fill(tiny_skia::Color::from_rgba8(35,200,90,255));
    let mut dst=Pixmap::new(60,60).unwrap();
    for i in 0..=64 {
        let x=i as f32/64.;
        let side=38.+(x-0.5).abs()*0.125;
        sample_icon(&src,&mut dst,x,0.25,side);
        let (mut mass,mut moment)=(0f64,0f64);
        for (j,p) in dst.data().chunks_exact(4).enumerate() {
            assert!(p[..3].iter().all(|v|*v<=p[3]));
            mass+=p[3] as f64;
            moment+=p[3] as f64*((j%60) as f64+0.5);
        }
        assert!((mass/255.-(side*side) as f64).abs()<0.5);
        assert!((moment/mass-(x+side*0.5) as f64).abs()<0.01);
    }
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

/// `src` drawn through `t` like `draw_pixmap`, but with anti-aliased edges: tiny-skia's draw_pixmap fills its
/// rectangle without anti-aliasing, which leaves a turned picture with stair-stepped sides.
pub fn draw_pixmap_aa(dst: &mut PixmapMut, src: &Pixmap, opacity: f32, quality: tiny_skia::FilterQuality, t: tiny_skia::Transform) {
    let Some(rect) = tiny_skia::Rect::from_xywh(0.0, 0.0, src.width() as f32, src.height() as f32) else { return };
    let shader = tiny_skia::Pattern::new(src.as_ref(), tiny_skia::SpreadMode::Pad, quality, opacity, tiny_skia::Transform::identity());
    let paint = tiny_skia::Paint { shader, anti_alias: true, ..Default::default() };
    dst.fill_rect(rect, &paint, t, None);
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

/// An HICON as premultiplied BGRA: drawn on black and on white, alpha from the difference (works for 32-bit
/// icons and for old masked ones alike).
pub fn icon_pixmap(h: HICON, px: u32) -> Option<Pixmap> {
    if h.0.is_null() || px == 0 {
        return None;
    }
    let draw = |bg: u8| -> Option<Vec<u8>> {
        unsafe {
            let dc = CreateCompatibleDC(HDC::default());
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32, biWidth: px as i32, biHeight: -(px as i32), biPlanes: 1,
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
            std::ptr::write_bytes(bits as *mut u8, bg, (px * px * 4) as usize);
            let ok = DrawIconEx(dc, 0, 0, h, px as i32, px as i32, 0, HBRUSH::default(), DI_NORMAL).is_ok();
            let _ = GdiFlush();
            let v = std::slice::from_raw_parts(bits as *const u8, (px * px * 4) as usize).to_vec();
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
    Pixmap::from_vec(out, IntSize::from_wh(px, px)?)
}

/// Write opaque BGRA pixels as a PNG with WIC. Callable from any thread (initializes COM for it).
pub fn save_png(path: &str, w: u32, h: u32, bgra: &[u8]) -> bool {
    unsafe {
        let initialized = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED).is_ok();
        let run = || -> windows::core::Result<()> {
            let f: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
            let stream = f.CreateStream()?;
            let wp = wide(path);
            stream.InitializeFromFilename(PCWSTR(wp.as_ptr()), windows::Win32::Foundation::GENERIC_WRITE.0)?;
            let enc = f.CreateEncoder(&GUID_ContainerFormatPng, std::ptr::null())?;
            enc.Initialize(&stream, WICBitmapEncoderNoCache)?;
            let mut frame = None;
            enc.CreateNewFrame(&mut frame, std::ptr::null_mut())?;
            let frame = frame.ok_or_else(windows::core::Error::empty)?;
            frame.Initialize(None)?;
            frame.SetSize(w, h)?;
            // PNG has no 32bppBGR: asking for it makes the encoder pick 24 bpp, and our 4-byte pixels would
            // then be read as 3-byte ones (colour stripes). BGRA it takes as is; the encoder may still change
            // the format, so check what it settled on.
            let mut fmt = GUID_WICPixelFormat32bppBGRA;
            frame.SetPixelFormat(&mut fmt)?;
            if fmt != GUID_WICPixelFormat32bppBGRA {
                return Err(windows::core::Error::empty());
            }
            frame.WritePixels(h, w * 4, bgra)?;
            frame.Commit()?;
            enc.Commit()?;
            Ok(())
        };
        let saved = run().is_ok();
        if initialized { windows::Win32::System::Com::CoUninitialize(); }
        saved
    }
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

    /// A snapshot written to disk must come back with the same pixels (it used to come back striped).
    #[test]
    fn png_roundtrip() {
        let (w, h) = (37u32, 11u32);
        let mut px = vec![0u8; (w * h * 4) as usize];
        for (i, p) in px.chunks_mut(4).enumerate() {
            p.copy_from_slice(&[(i * 7) as u8, (i * 3) as u8, (i * 11) as u8, 255]);
        }
        let path = format!(r"{}\target\png_roundtrip.png", env!("CARGO_MANIFEST_DIR"));
        assert!(super::save_png(&path, w, h, &px));
        let back = super::image_file(&path, 4096).expect("decode");
        let _ = std::fs::remove_file(&path);
        assert_eq!((back.width(), back.height()), (w, h));
        assert_eq!(back.data(), &px[..]);
    }
}

/// macOS 26 "Liquid Glass" body for a rounded rect at device px (`x`, `y`, `w`, `h`, corner `r`): the wallpaper
/// (`src`, in screen px with its top-left at screen px `src_at`) seen through it, almost sharp, bent inward
/// within `band` px of the rim like a lens, with a light specular edge brightest along the top.
/// `origin` is the screen position of device (0, 0). Returns the layer and where it goes.
pub fn panel_sheen(pm:&mut PixmapMut,gx:f32,gy:f32,gw:f32,gh:f32,r:f32) {
    use tiny_skia::{GradientStop,LinearGradient,Point,SpreadMode,Transform,Paint};
    use crate::flyout::rgba;
        if let Some(path)=rrect(gx,gy,gw,gh,r) {
            if let Some(shader)=LinearGradient::new(Point::from_xy(gx,gy),Point::from_xy(gx+gw,gy+gh),
                vec![GradientStop::new(0.,rgba((221,239,255,61))),
                     GradientStop::new(0.38,rgba((128,172,239,3))),
                     GradientStop::new(0.77,rgba((12,17,34,16))),
                     GradientStop::new(1.,rgba((202,195,255,18)))],SpreadMode::Pad,Transform::identity()) {
                pm.fill_path(&path,&Paint{shader,anti_alias:true,..Default::default()},tiny_skia::FillRule::Winding,Transform::identity(),None);
            }
        }
}

pub fn panel_glass(src:&Pixmap,x:f32,y:f32,w:f32,h:f32,r:f32,band:f32)->Option<(Pixmap,i32,i32)> {
    let (mut p,px,py)=dock_glass(src,x,y,w,h,r,band,(0.,0.),(0.,0.))?;
    // Compress bright areas continuously across the rim too. A hard inset
    // leaves a visible rectangle over white windows.
    for c in p.data_mut().chunks_exact_mut(4) {
        let l=(c[0] as u32+6*c[1] as u32+3*c[2] as u32)/10;
        // Keep chroma through the midtones while limiting white behind text.
        let gain=256*112/(100+l);
        let a=c[3] as u32;
        for (ch,tint) in c[..3].iter_mut().zip([12,8,7]) {
            let vivid=((*ch as i32*13-l as i32*3)/10).max(0) as u32;
            *ch=((vivid*gain/256+tint*a/255).min(a)) as u8;
        }
    }
    Some((p,px,py))
}

#[test]
fn panel_limits_bright_wallpaper_without_an_inset_seam() {
    let mut bg=Pixmap::new(200,150).unwrap();
    bg.fill(tiny_skia::Color::WHITE);
    let (p,_,_)=panel_glass(&bg,0.,0.,200.,150.,22.,12.).unwrap();
    let k=4*(75*200+100);
    assert!(p.data()[k+1]<90);
    assert_eq!(p.data()[k+3],255);
    assert!(p.data().chunks_exact(4).all(|v|v[..3].iter().all(|ch|*ch<=v[3])));
}

pub fn liquid_glass(
    src: &Pixmap, x: f32, y: f32, w: f32, h: f32, r: f32, band: f32, origin: (f32, f32), src_at: (f32, f32),
) -> Option<(Pixmap, i32, i32)> {
    let (mut panel, px, py) = dock_glass(src,x,y,w,h,r,band,origin,src_at)?;
    // Read the transmitted background, not the shadow or the surrounding monitor.
    // Fixed grid, independent of panel resolution. Protect white labels on snow/light walls.
    let mut light = 0u32;
    let mut count = 0;
    for j in 0..8 {
        for i in 0..12 {
            let row = panel.height()*(2*j+1)/16;
            let col = panel.width()*(2*i+1)/24;
            let at = ((row*panel.width()+col)*4) as usize;
            let p = &panel.data()[at..at+4];
            if p[3] < 240 { continue; }
            light += (p[0] as u32 + 6*p[1] as u32 + 3*p[2] as u32)/10;
            count += 1;
        }
    }
    let l = light / count.max(1);
    // Keep dark areas transparent and guard labels against isolated bright patches.
    let shade = (29 + l.saturating_sub(54)*3/4).min(163) as u8;
    shade_wash(&mut panel, y-py as f32, h, (20,21,27,shade), 18, 6);
    let stride = panel.width() as usize;
    let inset = band.ceil().max(2.) as usize;
    let rows = panel.height() as usize;
    if stride>2*inset && rows>2*inset {
        for row in panel.data_mut().chunks_exact_mut(stride*4).skip(inset).take(rows-2*inset) {
            for px in row[4*inset..4*(stride-inset)].chunks_exact_mut(4) {
                let lum=(px[0] as u32+6*px[1] as u32+3*px[2] as u32)/10;
                if lum>107 {
                    let gain=256*(107+(lum-107)*12/(lum-95))/lum;
                    for c in &mut px[..3] { *c=(*c as u32*gain/256) as u8; }
                }
            }
        }
    }
    Some((panel,px,py))
}

/// Glancing highlights run along the long axis. The curved ends catch
/// stronger light than the centre. Draw once into the cached foreground.
pub(crate) fn dock_edge(pm:&mut PixmapMut,base:tiny_skia::Transform,
                        rect:(f32,f32,f32,f32),radius:f32,dpi:f32) {
    plate_edge(pm,base,rect,radius,dpi,1.)
}

pub(crate) fn plate_edge(pm:&mut PixmapMut,base:tiny_skia::Transform,
                        (x,y,w,h):(f32,f32,f32,f32),radius:f32,dpi:f32,opacity:f32) {
    use tiny_skia::{Color,GradientStop,LinearGradient,Paint,Point,SpreadMode,Stroke,Transform};
    let inset=0.58/dpi;
    let Some(path)=rrect(x+inset,y+inset,w-2.*inset,h-2.*inset,radius-inset) else {return;};
    let (dx,dy)=if w>=h {(w,0.)} else {(0.,h)};
    // Cards have a reflective perimeter on all sides; avoid an opaque
    // outline on the short edges. A long Dock keeps the full glints.
    let intensity=if opacity<0.5 {opacity} else {opacity*(0.48+0.52*((w.max(h)/w.min(h)-2.)/3.).clamp(0.,1.))};
    let p=|t,b,g,r,a:u8|GradientStop::new(t,Color::from_rgba8(b,g,r,(a as f32*intensity).round() as u8));
    let cap=(radius/w.max(h)).min(0.10);
    // Balance highlights around the rounded ends.
    let stops=if opacity<0.5 {
        vec![p(0.,255,242,225,30),p(cap*0.83,255,254,251,246),
            p(cap*1.7,255,242,230,58),p(0.23,255,251,246,4),
            p(0.45,255,246,229,48),p(0.62,255,249,243,8),
            p(0.79,236,245,255,37),p(1.-cap*1.6,255,248,241,24),
            p(1.-cap*0.72,251,255,255,225),p(1.,255,251,249,18)]
    }else{
        vec![p(0.,255,211,177,80),p(cap*0.68,233,249,255,238),
             p(cap*1.6,255,218,179,73),p(0.21,255,189,150,22),
             p(0.37,255,227,192,123),p(0.48,255,218,184,49),
             p(0.54,255,244,221,181),p(0.68,255,170,170,35),
             p(0.80,255,181,239,125),p(1.-cap*1.6,255,183,194,44),
             p(1.-cap*0.68,220,247,255,230),p(1.,255,157,206,120)]
    };
    let skew=0.;
    let Some(shader)=LinearGradient::new(Point::from_xy(x,y),Point::from_xy(x+dx,y+dy+skew),
        stops,SpreadMode::Pad,Transform::identity()) else {return;};
    let paint=Paint{anti_alias:true,shader,..Default::default()};
    pm.stroke_path(&path,&paint,&Stroke{width:1.06/dpi,..Default::default()},base,None);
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

/// Two soft lobes provide a contact shadow and the tint of the icon
/// reflected in the lower glass. No masks, temporary bitmaps or blur passes.
pub(crate) fn icon_contact(pm:&mut tiny_skia::PixmapMut,center:(f32,f32),size:f32,
                           rgb:[u8;3],opacity:f32) {
    if size<5. || opacity<=0. {return;}
    let (x,y)=center;
    let (rx,ry)=(size*0.60,size*0.193);
    let saturation=(rgb[0].max(rgb[1]).max(rgb[2])-rgb[0].min(rgb[1]).min(rgb[2])) as f32/255.;
    let w=pm.width() as usize;
    let h=pm.height() as usize;
    let d=pm.data_mut();
    for j in (y-ry) as usize..((y+ry*1.7).ceil() as usize).min(h) {
        let v=(j as f32+0.5-y)/ry;
        let shade=(1.-v*v).max(0.)*0.23;
        let light=(1.-(v-0.79).powi(2)).max(0.)*(0.075+0.16*saturation)
            +(1.-((v-1.37)*3.6).powi(2)).max(0.)*0.26*saturation;
        for i in (x-rx) as usize..((x+rx).ceil() as usize).min(w) {
            let u=(i as f32+0.5-x)/rx;
            let weight=(1.-u*u).max(0.).powi(2)*opacity;
            let a=((shade+light)*weight*255.) as u16;
            if a==0 {continue;}
            let p=&mut d[(j*w+i)*4..][..4];
            for k in 0..3 {
                let glow=((rgb[k] as f32*light*weight).round() as u16).min(a);
                p[k]=((glow+(p[k] as u16*(255-a)+127)/255).min(255)) as u8;
            }
            p[3]=(a+(p[3] as u16*(255-a)+127)/255) as u8;
        }
    }
}

/// Add directional sky and floor reflections to the bevel. Work on
/// the cached glass only; no second surface and no reads from the icon layer.
pub fn dock_band(height:f32)->f32 {(height*0.17).clamp(5.,12.)}

pub fn finish_dock(pm:&mut Pixmap,top:f32,h:f32) {
    let w=pm.width() as usize;
    let rows=pm.height() as usize;
    if w<4 || rows<4 {return;}
    // Read the undistorted middle scanline before icons are composited.
    // This also leaves a clear transmission band without allocating a copy.
    let mid=rows/2;
    let (upper,tail)=pm.data_mut().split_at_mut(mid*w*4);
    let (scene,lower)=tail.split_at_mut(w*4);
    let band=h.min(w as f32).max(1.);
    let offset=(band*0.32).round() as usize;
    let inv=1./w as f32;
    let u0=0.16;
    let u1=0.81;
    // Two broad grazing lobes depend only on horizontal coordinate; compute once per width.
    let horiz: Vec<(f32, f32)> = (0..w).map(|i| {
        let u=(i as f32+0.5)*inv;
        let key=(1.-((u-u0)*3.8).powi(2)).max(0.).powi(2);
        let fill=(1.-((u-u1)*4.5).powi(2)).max(0.).powi(2);
        (key, fill)
    }).collect();
    for (j,row) in upper.chunks_exact_mut(w*4).enumerate()
        .chain(lower.chunks_exact_mut(w*4).enumerate().map(|(j,r)|(j+mid+1,r))) {
        let v=((j as f32+0.5-top)/h.max(1.)).clamp(0.,1.);
        if (0.24..=0.76).contains(&v) {continue;}
        let sky=(1.-v/0.24).max(0.);
        let floor=((v-0.76)/0.24).max(0.).powi(2);
        let grazing=sky+floor;
        let reach=(offset as f32*grazing).round() as usize;
        for (i,px) in row.chunks_exact_mut(4).enumerate() {
            let a=px[3] as i32;
            if a==0 {continue;}
            let (key, fill) = horiz[i];
            let near=if v<0.5 {i.saturating_sub(reach)} else {(i+reach).min(w-1)};
            let env=&scene[near*4..][..4];
            let luma=(env[0] as f32+2.*env[1] as f32+env[2] as f32)/1020.;
            let focus=(1.-((v-0.957+0.009*fill)*28.).powi(2)).max(0.);
            // A broad, slightly bowed sky reflection and a narrower lower
            // return give even flat wallpaper a visible change of curvature.
            let ridge=(1.-((v-0.126-0.032*key+0.016*fill)*8.).powi(2)).max(0.).powi(2);
            let caustic=(1.-((v-0.929-0.022*fill+0.018*key)*43.).powi(2)).max(0.).powi(2);
            let spec=sky*(6.+42.*key+13.*fill)+floor*(3.+7.*fill)
                +focus*(15.+25.*fill+16.*key)+ridge*(1.+3.*key)
                +caustic*(3.+46.*fill+19.*key);
            let light=(spec*(1.06-0.64*luma)).round() as i32;
            let shade=((floor*39.*(1.-0.85*focus)+sky*8.+ridge*5.)*(0.42+1.32*luma)).round() as i32;
            let reflect=(grazing*54.+focus*59.).round() as i32;
            for k in 0..3 {
                let c=px[k] as i32;
                let reflected=(env[k] as i32*a-c*env[3] as i32)/255;
                px[k]=(c+((a-c)*light-c*shade+reflected*reflect)/256).clamp(0,a) as u8;
            }
        }
    }
}

#[test]
fn contact_clips_to_surface_and_preserves_alpha() {
    let mut p=Pixmap::new(40,38).unwrap();
    for x in [-20.,0.,12.,45.,82.] {
        icon_contact(&mut p.as_mut(),(x,35.),48.,[255,100,35],0.9);
    }
    assert!(p.data().iter().any(|&v|v>0));
    assert!(p.data().chunks_exact(4).all(|p|p[..3].iter().all(|&v|v<=p[3])));
}

#[test]
fn dock_bevel_tracks_local_scene_and_direction() {
    let mut p=Pixmap::new(400,60).unwrap();
    p.fill(tiny_skia::Color::from_rgba8(35,35,35,255));
    for x in 170..190 {
        let i=4*(30*400+x);
        p.data_mut()[i]=220;
    }
    finish_dock(&mut p,0.,60.);
    let at=|x:usize,y:usize| &p.data()[4*(y*400+x)..][..3];
    // Compare the neutral channel so the red reflection cannot mask the light gradient.
    assert!(at(65,2)[1]>at(200,2)[1]+20);
    assert!(at(200,1)[0]>at(200,1)[1]);
    assert_eq!(at(175,30), &[220,35,35]);
}

#[test]
fn dock_finish_leaves_the_optical_center_clear() {
    let mut p=Pixmap::new(100,60).unwrap();
    p.fill(tiny_skia::Color::from_rgba8(48,98,155,255));
    finish_dock(&mut p,0.,60.);
    assert_eq!(&p.data()[12000..12004], &[48,98,155,255]);
    assert!(p.data()[0] > 48 && p.data()[56*400] > 48);
}

#[test]
fn dock_finish_preserves_transparency() {
    let mut p=Pixmap::new(67,43).unwrap();
    for (i,c) in p.data_mut().chunks_exact_mut(4).enumerate() {
        c.copy_from_slice(&[(i%256) as u8,0,0,(i%256) as u8]);
    }
    finish_dock(&mut p,1.,41.);
    for (i,c) in p.data().chunks_exact(4).enumerate() {
        assert_eq!(c[3],(i%256) as u8);
        assert!(c[..3].iter().all(|v| *v<=c[3]));
    }
}

pub fn dock_glass(
    src: &Pixmap, x: f32, y: f32, w: f32, h: f32, r: f32, band: f32, origin: (f32, f32), src_at: (f32, f32),
) -> Option<(Pixmap, i32, i32)> {
    lens(src, x, y, w, h, r.min(w.min(h) * 0.5), band, origin, src_at)
}

// Match the straight spans to the curved ends. Blend toward white so highlights
// retain detail. A narrow shadow on the inside remains visible on pale backgrounds.
fn dispersion(e:f32, band:f32)->f32 {
    let t=e.clamp(0.,1.);
    (band*0.022).min(0.36)*t*t*(3.-2.*t)
}

#[test]
fn chromatic_rim_keeps_neutral_center() {
    let mut src=Pixmap::new(144,80).unwrap();
    for (i,p) in src.data_mut().chunks_exact_mut(4).enumerate(){
        let v=((i/144)*3) as u8;
        p.copy_from_slice(&[v,v,v,255]);
    }
    let (p,_,_)=dock_glass(&src,0.,0.,144.,80.,18.,12.,(0.,0.),(0.,0.)).unwrap();
    let center=4*(40*144+72);
    assert_eq!(&p.data()[center..center+4],&[120,120,120,255]);
    assert!((0..10).any(|j| {let i=4*(j*144+72);p.data()[i]!=p.data()[i+2]}));
}

fn lens_pull(band: f32, e: f32) -> f32 {
    // A slope below one across the rim avoids folded reflections.
    band * e * e * (0.98 - 0.325 * e)
}

#[test]
fn dock_refraction_preserves_sample_order() {
    for i in 0..100 {
        let e = i as f32 / 100.;
        assert!((0.0..1.0).contains(&(lens_pull(100., e + 0.01) - lens_pull(100., e))));
    }
}

// Preserve highlights on dark glass and give near-white wallpaper a visible
// inner edge. Identical arithmetic on the fast spans and the rounded ends.
#[inline]
fn bevel(value: f32, gain: f32, spec: f32, coverage: f32) -> u8 {
    let v = value * gain + spec;
    let shoulder = (value - 180.).max(0.) * (1. - gain).max(0.) * 0.27;
    ((v - shoulder).clamp(0.,255.) * coverage) as u8
}

#[test]
fn bevel_keeps_highlight_headroom() {
    assert!(bevel(255.,0.5,127.5,1.) < 255);
    assert_eq!(bevel(255.,1.,0.,1.),255);
    assert_eq!(bevel(0.,0.5,88.,1.),88);
}

fn rim_light(depth: f32, band: f32, lit: f32) -> (f32, f32) {
    // The rolled edge uses the same signed distance on the straight runs
    // and around the corners. Separate the glint from the inner return.
    let t=(depth/band).clamp(0.,1.);
    let crown=(1.-t*4.1).max(0.).powi(2);
    let trough=(1.-((t-0.27)*4.4).powi(2)).max(0.).powi(2);
    let lip=(1.-((t-0.14)*7.1).powi(2)).max(0.).powi(2);
    let roll=(1.-((t-0.49)*2.15).powi(2)).max(0.).powi(2);
    let shine=crown*(0.065+0.51*lit);
    let return_light=lip*0.26*(1.-lit)+roll*(0.015+0.055*lit);
    let extinction=trough*(0.25-0.09*lit)+crown*0.15*(1.-lit);
    (1.-shine-return_light-extinction,shine*255.+return_light*242.)
}

#[cfg(test)]
mod dock_lens_tests {
    use super::*;

    #[test]
    fn flat_backdrops_show_depth_at_normal_dock_size() {
        let mut src=Pixmap::new(480,61).unwrap();
        for gray in [40,132,225] {
            src.fill(tiny_skia::Color::from_rgba8(gray,gray,gray,255));
            let (mut p,_,_)=dock_glass(&src,0.,0.,480.,61.,20.,17.,(0.,0.),(0.,0.)).unwrap();
            finish_dock(&mut p,0.,61.);
            let at=|x:usize,y:usize|p.data()[4*(480*y+x)];
            assert_eq!(at(240,30),gray);
            // Compare the inner return and the shadow on both light and dark surfaces.
            assert!(at(240,58)>at(240,55)+24);
            assert!(at(240,0)>at(240,4)+16);
            assert!(at(0,30)>at(5,30)+12);
        }
    }

    #[test]
    fn rim_keeps_contrast_and_preserves_the_center() {
        let mut src = Pixmap::new(240, 100).unwrap();
        src.fill(tiny_skia::Color::from_rgba8(225, 185, 150, 255));
        let (img, _, _) = dock_glass(&src, 0., 0., 220., 64., 24., 12., (0., 0.), (0., 0.)).unwrap();
        let at = |x: usize, y: usize| img.data()[(y * 220 + x) * 4];
        assert_eq!(at(110, 32), 225);
        assert!((226..255).contains(&at(110, 0)));
        assert!(at(110, 3) < 225);
        // Adjacent pixel centers on the arc and straight edge have slightly different coverage.
        assert!(at(23, 0).abs_diff(at(24, 0)) <= 2);
        assert_eq!(at(24, 0), at(110, 0));
        assert_eq!(img.data()[3], 0);
    }

    #[test]
    fn panel_adapts_without_clipping_or_losing_the_rim() {
        let mut src = Pixmap::new(180,100).unwrap();
        for v in [0,42,128,230,255] {
            src.fill(tiny_skia::Color::from_rgba8(v,v,v,255));
            let (p,_,_) = liquid_glass(&src,0.,0.,180.,100.,22.,12.,(0.,0.),(0.,0.)).unwrap();
            let center = p.data()[(50*180+90)*4];
            assert!((6..=140).contains(&center));
            assert!(p.data()[90*4] > center);
            assert!(p.data().chunks_exact(4).all(|px| px[..3].iter().all(|&c|c<=px[3])));
        }
    }

    #[test]
    fn clipped_plate_remains_premultiplied() {
        let src = Pixmap::new(1, 1).unwrap();
        for scale in [1., 1.25, 1.5, 2.] {
            let (p, _, _) = dock_glass(&src, -5.2, 0.4, 36.*scale, 210.*scale, 24.*scale,
                12.*scale, (-1920., 0.), (0., 0.)).unwrap();
            assert!(p.data().chunks_exact(4).all(|c| c[..3].iter().all(|&v| v <= c[3])));
        }
    }
}

fn lens(
    src: &Pixmap, x: f32, y: f32, w: f32, h: f32, r: f32, band: f32, origin: (f32, f32), src_at: (f32, f32),
) -> Option<(Pixmap, i32, i32)> {
    let (x0, y0) = (x.floor() as i32, y.floor() as i32);
    let (pw, ph) = ((x + w).ceil() as i32 - x0, (y + h).ceil() as i32 - y0);
    if pw <= 0 || ph <= 0 {
        return None;
    }
    let mut out = Pixmap::new(pw as u32, ph as u32)?;
    let (sw, sh) = (src.width() as i32, src.height() as i32);
    let sd = src.data();
    let (cx, cy, hx, hy) = (x + w / 2.0, y + h / 2.0, w / 2.0 - r, h / 2.0 - r);
    let od = out.data_mut();
    let px_at = |sx: i32, sy: i32| -> [f32; 4] {
        let i = ((sy.clamp(0, sh - 1) * sw + sx.clamp(0, sw - 1)) * 4) as usize;
        [sd[i] as f32, sd[i + 1] as f32, sd[i + 2] as f32, sd[i + 3] as f32]
    };
    // well inside the rim the lens does nothing: those spans are a straight copy of the source
    let inner = band.max(r);
    let (ix0, ix1) = (((x + inner) - x0 as f32).ceil().max(0.0) as i32, ((x + w - inner) - x0 as f32).floor().min(pw as f32) as i32);
    let (iy0, iy1) = ((y + band - y0 as f32).ceil() as i32, (y + h - band - y0 as f32).floor() as i32);
    let (offx, offy) = ((origin.0 - src_at.0).round() as i32 + x0, (origin.1 - src_at.1).round() as i32 + y0);
    for j in 0..ph {
        let copy_row = j >= iy0 && j < iy1 && ix1 > ix0;
        if copy_row {
            let (sy, sx0) = (offy + j, offx + ix0);
            if sy >= 0 && sy < sh && sx0 >= 0 && sx0 + (ix1 - ix0) <= sw {
                let s = ((sy * sw + sx0) * 4) as usize;
                let d = ((j * pw + ix0) * 4) as usize;
                let n = ((ix1 - ix0) * 4) as usize;
                od[d..d + n].copy_from_slice(&sd[s..s + n]);
            } else {
                for i in ix0..ix1 {
                    let p = px_at(offx + i, sy);
                    let d = ((j * pw + i) * 4) as usize;
                    for k in 0..4 {
                        od[d + k] = p[k] as u8;
                    }
                }
            }
        }
        // straight top and bottom edges: the lens only moves rows, the same for the whole span, so blend two source rows
        let band_row = !copy_row && ix1 > ix0 && (j < iy0 || j >= iy1);
        if band_row {
            let py = y0 as f32 + j as f32 + 0.5;
            let top = py - y < y + h - py;
            let depth = if top { py - y } else { y + h - py };
            let cov = (0.5 + depth).clamp(0.0, 1.0);
            if cov > 0.0 {
                let ny: f32 = if top { -1.0 } else { 1.0 };
                let e = (1.0 - depth / band).max(0.0);
                let pull = lens_pull(band, e);
                let scy = origin.1 + py - ny * pull - src_at.1 - 0.5;
                let split = dispersion(e,band);
                // A shifted channel can cross a texel boundary. Interpolate
                // its own neighbours instead of extrapolating the green pair.
                let rows = [scy-ny*split,scy,scy+ny*split].map(|v| {
                    let f=v.floor();
                    let row=|y:i32| (y.clamp(0,sh-1)*sw) as usize*4;
                    (row(f as i32),row(f as i32+1),v-f)
                });
                let lit = (0.35 + 0.65 * (-ny * 0.85).max(0.0)).min(1.0);
                let (gain, spec) = rim_light(depth, band, lit);

                for i in ix0..ix1 {
                    let sx = (offx + i).clamp(0, sw - 1) as usize * 4;
                    let o = ((j * pw + i) * 4) as usize;
                    for k in 0..3 {
                        let (r0,r1,weight)=rows[k];
                        let (a, b) = (sd[r0 + sx + k] as f32, sd[r1 + sx + k] as f32);
                        od[o + k] = bevel(a + (b - a) * weight, gain, spec, cov);
                    }
                    od[o + 3] = (255.0 * cov) as u8;
                }
            }
        }
        for i in 0..pw {
            if (copy_row || band_row) && i >= ix0 && i < ix1 {
                continue;
            }
            let (px, py) = (x0 as f32 + i as f32 + 0.5, y0 as f32 + j as f32 + 0.5);
            // signed distance to the rounded rect, and the outward normal
            let (dx, dy) = (px - cx, py - cy);
            let (qx, qy) = (dx.abs() - hx, dy.abs() - hy);
            let (mx, my) = (qx.max(0.0), qy.max(0.0));
            let outer = (mx * mx + my * my).sqrt();
            let d = outer + qx.max(qy).min(0.0) - r;
            if d > 0.5 {
                continue;
            }
            let (mut nx, mut ny) = if outer > 0.0 { (mx / outer, my / outer) } else if qx > qy { (1.0, 0.0) } else { (0.0, 1.0) };
            nx *= dx.signum();
            ny *= dy.signum();
            let depth = -d; // px inside the rim
            // lens: near the rim, look further in (the wallpaper is pulled toward the edge and stretched)
            let e = (1.0 - depth / band).max(0.0);
            let pull = lens_pull(band, e);
            let (scx, scy) = (origin.0 + px - nx * pull - src_at.0 - 0.5, origin.1 + py - ny * pull - src_at.1 - 0.5);
            let (fx, fy) = (scx.floor(), scy.floor());
            let (tx, ty) = (scx - fx, scy - fy);
            let (ix, iy) = (fx as i32, fy as i32);
            let (a, b, c, dd) = (px_at(ix, iy), px_at(ix + 1, iy), px_at(ix, iy + 1), px_at(ix + 1, iy + 1));
            let mut col = [0f32; 4];
            let split = dispersion(e,band);
            for k in 0..3 {
                let delta = (k as f32-1.)*split;
                let (tx,ty)=(tx+nx*delta,ty+ny*delta);
                let (a,b,c,d,tx,ty) = if (0.0..=1.0).contains(&tx) && (0.0..=1.0).contains(&ty) {
                    (a[k],b[k],c[k],dd[k],tx,ty)
                } else {
                    let (dx,dy)=(tx.floor(),ty.floor());
                    let (x,y)=(ix+dx as i32,iy+dy as i32);
                    (px_at(x,y)[k],px_at(x+1,y)[k],px_at(x,y+1)[k],px_at(x+1,y+1)[k],tx-dx,ty-dy)
                };
                col[k] = (a+(b-a)*tx)*(1.-ty)+(c+(d-c)*tx)*ty;
            }
            // specular rim: light from above, a little from the left
            let key=(-ny*0.85-nx*0.15).max(0.);
            let glint=(2.*nx*ny).max(0.).powi(4);
            let lit=(0.35+0.65*key+0.57*glint).min(1.);
            let (gain, spec) = rim_light(depth, band, lit);
            let cov = (0.5 - d).clamp(0.0, 1.0); // anti-aliased edge
            let o = ((j * pw + i) * 4) as usize;
            for k in 0..3 {
                od[o + k] = bevel(col[k], gain, spec, cov);
            }
            od[o + 3] = (255.0 * cov) as u8;
        }
    }
    Some((out, x0, y0))
}

thread_local! {
    static D3D: std::cell::RefCell<Option<(windows::Win32::Graphics::Direct3D11::ID3D11Device, windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext)>> =
        const { std::cell::RefCell::new(None) };
}

/// The UI thread's D3D11 device (GPU genie). Each device costs the Intel iGPU driver ~50 MB and ~50 worker
/// threads; live glass capture used to share this one, until a capture stuck holding its lock froze the dock
/// (4 Dec 2026), so capture has its own (backdrop::capture_device). Recreated after a device loss.
pub fn release_idle_caches() {
    RR_SHADOW.with(|slot| { slot.borrow_mut().take(); });
    RENDERED.with(|slot| {
        let mut images = slot.borrow_mut();
        if images.values().flatten().map(|p| p.data().len()).sum::<usize>() > 512*1024 {
            images.clear();
        }
    });
}

pub fn release_idle_device() {
    D3D.with(|slot| { slot.borrow_mut().take(); });
}

pub fn d3d() -> Option<(windows::Win32::Graphics::Direct3D11::ID3D11Device, windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext)> {
    D3D.with(|c| {
        let mut c = c.borrow_mut();
        if let Some((dev, _)) = c.as_ref() {
            if unsafe { dev.GetDeviceRemovedReason() }.is_err() {
                *c = None;
            }
        }
        if c.is_none() {
            *c = Some(new_d3d()?);
        }
        c.clone()
    })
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

/// A new D3D11 device with BGRA support and multithread protection on, for whoever must not share `d3d()`.
pub fn new_d3d() -> Option<(windows::Win32::Graphics::Direct3D11::ID3D11Device, windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext)> {
    use windows::core::Interface;
    use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_10_1, D3D_FEATURE_LEVEL_11_0};
    use windows::Win32::Graphics::Direct3D11::*;
    let (mut dev, mut ctx) = (None, None);
    unsafe {
        D3D11CreateDevice(
            None, D3D_DRIVER_TYPE_HARDWARE, windows::Win32::Foundation::HMODULE::default(), D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&[D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_10_1]), D3D11_SDK_VERSION, Some(&mut dev), None, Some(&mut ctx),
        )
        .ok()?;
    }
    let (dev, ctx): (ID3D11Device, ID3D11DeviceContext) = (dev?, ctx?);
    if let Ok(mt) = ctx.cast::<ID3D11Multithread>() {
        let _ = unsafe { mt.SetMultithreadProtected(true) };
    }
    Some((dev, ctx))
}
