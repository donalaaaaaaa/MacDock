//! Pure-Rust Zero-Idle-Memory Interactive Screen Region Capture (`src/snip.rs`).
//!
//! Replaces heavy WinUI3 `ms-screenclip:` / `ScreenClippingHost.exe` + `SnippingTool.exe` (~150 MB)
//! with an instant native virtual-screen capture overlay:
//! - Captures all monitors 1:1 native pixels into a single GDI DIB `Surface` (`SRCCOPY | CAPTUREBLT`).
//! - Renders via an opaque non-layered `WS_POPUP` window with dirty-rect `BitBlt` (locked 144 Hz, zero flicker).
//! - Copies 24bpp bottom-up `CF_DIB` synchronously to Windows clipboard on release + encodes lossless PNG
//!   via WIC (`IWICImagingFactory`) on a short background thread into `Pictures\Screenshots`.
//! - Releases 100% of screen buffers immediately on exit (0 bytes idle RAM).

use std::mem::size_of;
use std::path::PathBuf;

use tiny_skia::{Color, FillRule, Paint, PixmapPaint, Stroke, Transform};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{GlobalFree, GENERIC_WRITE, HANDLE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, EndPaint, GetDC, InvalidateRect, ReleaseDC, BITMAPINFOHEADER, BI_RGB, CAPTUREBLT,
    PAINTSTRUCT, SRCCOPY,
};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_ContainerFormatPng, GUID_WICPixelFormat24bppBGR, GUID_WICPixelFormat32bppBGRA,
    IWICImagingFactory, WICBitmapEncoderNoCache,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};
use windows::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows::Win32::System::Ole::CF_DIB;
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture, SetFocus};
use windows::Win32::UI::Shell::{
    FOLDERID_Pictures, FOLDERID_Screenshots, SHGetKnownFolderPath, KF_FLAG_CREATE,
};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::gfx::{self, Font, Surface};

const DIM_NUM: u32 = 136; // ~53% brightness dimmed backdrop outside the bright selection box

#[derive(Clone, Copy, Debug)]
pub enum SnipEv {
    Down(i32, i32),
    Move(i32, i32),
    Up(i32, i32),
    Key(u32),
    Cancel,
}

pub enum SnipOutcome {
    KeepOpen,
    Finished,
}

/// Normalize arbitrary drag endpoints `(ax, ay) -> (bx, by)` and clamp to `[0..vw] x [0..vh]`.
pub fn normalize_selection(ax: i32, ay: i32, bx: i32, by: i32, vw: i32, vh: i32) -> (i32, i32, i32, i32) {
    let x0 = ax.min(bx).clamp(0, vw);
    let y0 = ay.min(by).clamp(0, vh);
    let x1 = ax.max(bx).clamp(0, vw);
    let y1 = ay.max(by).clamp(0, vh);
    (x0, y0, x1, y1)
}

/// Build a 24bpp bottom-up `CF_DIB` memory block (40-byte `BITMAPINFOHEADER` + 4-byte-aligned rows)
/// from tightly packed top-down 24bpp BGR pixels (`w * h * 3` bytes).
pub fn build_cf_dib_24bpp(w: u32, h: u32, bgr_top_down: &[u8]) -> Option<Vec<u8>> {
    if w == 0 || h == 0 || bgr_top_down.len() < (w as usize * h as usize * 3) {
        return None;
    }
    let src_stride = w as usize * 3;
    let dst_stride = (src_stride + 3) & !3;
    let img_bytes = dst_stride.checked_mul(h as usize)?;
    let hdr_bytes = size_of::<BITMAPINFOHEADER>();
    let mut out = vec![0u8; hdr_bytes + img_bytes];
    let hdr = BITMAPINFOHEADER {
        biSize: hdr_bytes as u32,
        biWidth: w as i32,
        biHeight: h as i32, // positive = bottom-up DIB (universally compatible across Windows apps)
        biPlanes: 1,
        biBitCount: 24,
        biCompression: BI_RGB.0,
        biSizeImage: img_bytes as u32,
        ..Default::default()
    };
    unsafe {
        std::ptr::copy_nonoverlapping(&hdr as *const _ as *const u8, out.as_mut_ptr(), hdr_bytes);
    }
    for row in 0..h as usize {
        let src_row = (h as usize - 1 - row) * src_stride;
        let dst_row = hdr_bytes + row * dst_stride;
        out[dst_row..dst_row + src_stride].copy_from_slice(&bgr_top_down[src_row..src_row + src_stride]);
    }
    Some(out)
}

fn copy_dib_to_clipboard(dib: &[u8]) -> bool {
    unsafe {
        let mut opened = false;
        for _ in 0..3 {
            if OpenClipboard(HWND::default()).is_ok() {
                opened = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(8));
        }
        if !opened {
            return false;
        }
        let _ = EmptyClipboard();
        let ok = (|| -> bool {
            let Ok(hmem) = GlobalAlloc(GMEM_MOVEABLE, dib.len()) else { return false };
            let ptr = GlobalLock(hmem);
            if ptr.is_null() {
                let _ = GlobalFree(hmem);
                return false;
            }
            std::ptr::copy_nonoverlapping(dib.as_ptr(), ptr as *mut u8, dib.len());
            let _ = GlobalUnlock(hmem);
            if SetClipboardData(CF_DIB.0 as u32, HANDLE(hmem.0)).is_err() {
                let _ = GlobalFree(hmem);
                return false;
            }
            true
        })();
        let _ = CloseClipboard();
        ok
    }
}

fn screenshots_dir() -> PathBuf {
    unsafe {
        for folder_id in [&FOLDERID_Screenshots, &FOLDERID_Pictures] {
            if let Ok(pw) = SHGetKnownFolderPath(folder_id, KF_FLAG_CREATE, None) {
                let len = (0usize..).take_while(|&i| *pw.0.add(i) != 0).count();
                let s = String::from_utf16_lossy(std::slice::from_raw_parts(pw.0, len));
                CoTaskMemFree(Some(pw.0 as *const _));
                if !s.is_empty() {
                    let mut p = PathBuf::from(s);
                    if std::ptr::eq(folder_id, &FOLDERID_Pictures) {
                        p.push("Screenshots");
                    }
                    let _ = std::fs::create_dir_all(&p);
                    return p;
                }
            }
        }
    }
    let mut fallback = PathBuf::from(std::env::var("USERPROFILE").unwrap_or_else(|_| ".".into()));
    fallback.push("Pictures");
    fallback.push("Screenshots");
    let _ = std::fs::create_dir_all(&fallback);
    fallback
}

fn unique_png_path() -> PathBuf {
    let dir = screenshots_dir();
    let st = unsafe { GetLocalTime() };
    let stem = format!(
        "Screenshot_{:04}{:02}{:02}_{:02}{:02}{:02}",
        st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond
    );
    let first = dir.join(format!("{stem}.png"));
    if !first.exists() {
        return first;
    }
    for i in 1..100 {
        let p = dir.join(format!("{stem}_{i:02}.png"));
        if !p.exists() {
            return p;
        }
    }
    first
}

/// Encode top-down 24bpp BGR pixels to a lossless PNG file using Windows Imaging Component (WIC).
pub fn save_png_wic(path: &std::path::Path, w: u32, h: u32, bgr: &[u8]) -> bool {
    if w == 0 || h == 0 || bgr.len() < (w as usize * h as usize * 3) {
        return false;
    }
    unsafe {
        let com_ok = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
        let res = (|| -> windows::core::Result<()> {
            let factory: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
            let stream = factory.CreateStream()?;
            let wide: Vec<u16> = path.as_os_str().to_string_lossy().encode_utf16().chain(Some(0)).collect();
            stream.InitializeFromFilename(PCWSTR(wide.as_ptr()), GENERIC_WRITE.0)?;

            let encoder = factory.CreateEncoder(&GUID_ContainerFormatPng, std::ptr::null())?;
            encoder.Initialize(&stream, WICBitmapEncoderNoCache)?;

            let mut frame = None;
            let mut props = None;
            encoder.CreateNewFrame(&mut frame, &mut props)?;
            let frame = frame.ok_or_else(windows::core::Error::from_win32)?;
            frame.Initialize(props.as_ref())?;
            frame.SetSize(w, h)?;

            let mut fmt = GUID_WICPixelFormat24bppBGR;
            frame.SetPixelFormat(&mut fmt)?;
            if fmt == GUID_WICPixelFormat24bppBGR {
                frame.WritePixels(h, w * 3, bgr)?;
            } else {
                // Fallback if encoder negotiates 32bpp BGRA
                let mut fmt32 = GUID_WICPixelFormat32bppBGRA;
                frame.SetPixelFormat(&mut fmt32)?;
                let mut bgra = Vec::with_capacity(w as usize * h as usize * 4);
                for px in bgr.chunks_exact(3) {
                    bgra.extend_from_slice(&[px[0], px[1], px[2], 255]);
                }
                frame.WritePixels(h, w * 4, &bgra)?;
            }
            frame.Commit()?;
            encoder.Commit()?;
            Ok(())
        })();
        if com_ok {
            CoUninitialize();
        }
        res.is_ok()
    }
}

/// Active frame DC stored only while `SnipOverlay` is open so `WM_PAINT` does direct dirty-rect `BitBlt`.
static ACTIVE_DC: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

unsafe extern "system" fn snip_wndproc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let pt = || ((lp.0 & 0xFFFF) as i16 as i32, ((lp.0 >> 16) & 0xFFFF) as i16 as i32);
    match msg {
        WM_ERASEBKGND => return LRESULT(1),
        WM_SETCURSOR => {
            if let Ok(cur) = LoadCursorW(None, IDC_CROSS) {
                SetCursor(cur);
            }
            return LRESULT(1);
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(h, &mut ps);
            let src_dc = windows::Win32::Graphics::Gdi::HDC(ACTIVE_DC.load(std::sync::atomic::Ordering::Acquire) as _);
            if !src_dc.0.is_null() {
                let r = ps.rcPaint;
                let bw = r.right - r.left;
                let bh = r.bottom - r.top;
                if bw > 0 && bh > 0 {
                    let _ = BitBlt(hdc, r.left, r.top, bw, bh, src_dc, r.left, r.top, SRCCOPY);
                }
            }
            let _ = EndPaint(h, &ps);
            return LRESULT(0);
        }
        WM_LBUTTONDOWN => {
            let (x, y) = pt();
            crate::push(crate::Ev::Snip(SnipEv::Down(x, y)));
            return LRESULT(0);
        }
        WM_MOUSEMOVE => {
            let (x, y) = pt();
            crate::push(crate::Ev::Snip(SnipEv::Move(x, y)));
            return LRESULT(0);
        }
        WM_LBUTTONUP => {
            let (x, y) = pt();
            crate::push(crate::Ev::Snip(SnipEv::Up(x, y)));
            return LRESULT(0);
        }
        WM_RBUTTONUP => {
            crate::push(crate::Ev::Snip(SnipEv::Cancel));
            return LRESULT(0);
        }
        WM_KEYDOWN => {
            crate::push(crate::Ev::Snip(SnipEv::Key(wp.0 as u32)));
            return LRESULT(0);
        }
        WM_ACTIVATE if (wp.0 & 0xFFFF) as u32 == WA_INACTIVE => {
            crate::push(crate::Ev::Snip(SnipEv::Cancel));
        }
        WM_CANCELMODE => {
            crate::push(crate::Ev::Snip(SnipEv::Cancel));
        }
        _ => {}
    }
    DefWindowProcW(h, msg, wp, lp)
}

pub struct SnipOverlay {
    hwnd: HWND,
    vx: i32,
    vy: i32,
    vw: u32,
    vh: u32,
    raw: Surface,
    frame: Surface,
    anchor: Option<(i32, i32)>,
    current: (i32, i32),
    prev_dirty: Option<RECT>,
    hint_rect: Option<RECT>,
    prev_fg: HWND,
}

impl SnipOverlay {
    pub fn open() -> Option<Self> {
        unsafe {
            let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
            let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
            let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1) as u32;
            let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1) as u32;
            let prev_fg = GetForegroundWindow();

            let mut raw = Surface::new(vw, vh)?;
            let sdc = GetDC(HWND::default());
            if sdc.0.is_null() {
                return None;
            }
            let ok = BitBlt(raw.dc(), 0, 0, vw as i32, vh as i32, sdc, vx, vy, SRCCOPY | CAPTUREBLT).is_ok();
            let _ = ReleaseDC(HWND::default(), sdc);
            if !ok {
                return None;
            }
            // Ensure opaque alpha on raw pixels
            for px in raw.bytes().chunks_exact_mut(4) {
                px[3] = 255;
            }

            let mut frame = Surface::new(vw, vh)?;
            dim_copy(raw.bytes(), frame.bytes());

            let hinst = GetModuleHandleW(None).ok()?;
            let class = w!("MacDockSnip");
            let wc = WNDCLASSW {
                lpfnWndProc: Some(snip_wndproc),
                hInstance: hinst.into(),
                lpszClassName: class,
                hCursor: LoadCursorW(None, IDC_CROSS).unwrap_or_default(),
                ..Default::default()
            };
            RegisterClassW(&wc);
            let hwnd = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
                class,
                w!("MacDock Snip"),
                WS_POPUP,
                vx,
                vy,
                vw as i32,
                vh as i32,
                HWND::default(),
                HMENU::default(),
                hinst,
                None,
            )
            .ok()?;

            let mut overlay = Self {
                hwnd,
                vx,
                vy,
                vw,
                vh,
                raw,
                frame,
                anchor: None,
                current: (0, 0),
                prev_dirty: None,
                hint_rect: None,
                prev_fg,
            };
            overlay.draw_initial_hint();
            ACTIVE_DC.store(overlay.frame.dc().0 as isize, std::sync::atomic::Ordering::Release);
            let _ = ShowWindow(hwnd, SW_SHOW);
            crate::shell::focus_window(hwnd);
            let _ = SetFocus(hwnd);
            let _ = InvalidateRect(hwnd, None, false);
            Some(overlay)
        }
    }

    fn draw_initial_hint(&mut self) {
        let (work, scale) = crate::display::cursor_work_area();
        let s = scale as f32;
        let label = crate::i18n::t("Drag to select · Enter full screen · Esc cancel");
        let font = Font { face: gfx::ui_face(), px: (13.0 * s * 2.0).round() as i32, weight: 500 };
        let Some(txt) = gfx::panel_text(label, font, (250, 252, 255)) else { return };
        let pill_w = (txt.width() as f32 / s + 30.0).ceil();
        let pill_h = 34.0f32;
        let lx = ((work.left + work.right) / 2 - self.vx) as f32 - pill_w * s * 0.5;
        let ly = (work.top - self.vy) as f32 + 26.0 * s;
        let rect = RECT {
            left: (lx.floor() as i32 - 8).max(0),
            top: (ly.floor() as i32 - 8).max(0),
            right: ((lx + pill_w * s).ceil() as i32 + 8).min(self.vw as i32),
            bottom: ((ly + pill_h * s).ceil() as i32 + 8).min(self.vh as i32),
        };
        {
            let mut pm = self.frame.pixmap();
            if let Some(path) = gfx::rrect(lx, ly, pill_w * s, pill_h * s, pill_h * s * 0.5) {
                let mut fill = Paint::default();
                fill.anti_alias = true;
                fill.set_color(Color::from_rgba8(32, 26, 22, 212));
                pm.fill_path(&path, &fill, FillRule::Winding, Transform::identity(), None);
                let mut rim = Paint::default();
                rim.anti_alias = true;
                rim.set_color(Color::from_rgba8(255, 255, 255, 86));
                pm.stroke_path(&path, &rim, &Stroke { width: (1.0 * s).max(1.0), ..Default::default() }, Transform::identity(), None);
            }
            let tx = (lx + (pill_w * s - txt.width() as f32) * 0.5).round() as i32;
            let ty = (ly + (pill_h * s - txt.height() as f32) * 0.5).round() as i32;
            pm.draw_pixmap(tx, ty, txt.as_ref(), &PixmapPaint::default(), Transform::identity(), None);
        }
        self.hint_rect = Some(rect);
    }

    fn restore_dim_rect(&mut self, r: RECT) {
        let x0 = r.left.clamp(0, self.vw as i32) as usize;
        let y0 = r.top.clamp(0, self.vh as i32) as usize;
        let x1 = r.right.clamp(x0 as i32, self.vw as i32) as usize;
        let y1 = r.bottom.clamp(y0 as i32, self.vh as i32) as usize;
        let stride = self.vw as usize * 4;
        let src = self.raw.bytes();
        let dst = self.frame.bytes();
        for y in y0..y1 {
            let row = y * stride;
            for x in x0..x1 {
                let o = row + x * 4;
                dst[o] = ((src[o] as u32 * DIM_NUM) >> 8) as u8;
                dst[o + 1] = ((src[o + 1] as u32 * DIM_NUM) >> 8) as u8;
                dst[o + 2] = ((src[o + 2] as u32 * DIM_NUM) >> 8) as u8;
                dst[o + 3] = 255;
            }
        }
    }

    fn copy_bright_rect(&mut self, x0: i32, y0: i32, x1: i32, y1: i32) {
        let (x0, y0) = (x0.clamp(0, self.vw as i32) as usize, y0.clamp(0, self.vh as i32) as usize);
        let (x1, y1) = (x1.clamp(x0 as i32, self.vw as i32) as usize, y1.clamp(y0 as i32, self.vh as i32) as usize);
        let stride = self.vw as usize * 4;
        let span = (x1 - x0) * 4;
        if span == 0 {
            return;
        }
        let src = self.raw.bytes();
        let dst = self.frame.bytes();
        for y in y0..y1 {
            let o = y * stride + x0 * 4;
            dst[o..o + span].copy_from_slice(&src[o..o + span]);
        }
    }

    fn update_selection(&mut self, cur: (i32, i32)) {
        self.current = cur;
        let Some((ax, ay)) = self.anchor else { return };
        let (x0, y0, x1, y1) = normalize_selection(ax, ay, cur.0, cur.1, self.vw as i32, self.vh as i32);

        // Erase initial hint once user starts dragging
        let mut dirty = self.prev_dirty;
        if let Some(hr) = self.hint_rect.take() {
            self.restore_dim_rect(hr);
            dirty = Some(union_rect_opt(dirty, hr));
        }
        if let Some(prev) = self.prev_dirty {
            self.restore_dim_rect(prev);
        }

        let (sw, sh) = (x1 - x0, y1 - y0);
        let mut cur_bounds = RECT {
            left: (x0 - 4).max(0),
            top: (y0 - 4).max(0),
            right: (x1 + 4).min(self.vw as i32),
            bottom: (y1 + 4).min(self.vh as i32),
        };
        if sw >= 1 && sh >= 1 {
            self.copy_bright_rect(x0, y0, x1, y1);
            let scale = crate::display::at_point(POINT { x: self.vx + cur.0, y: self.vy + cur.1 }).scale as f32;
            // Draw crisp white selection border + subtle corner handles
            {
                let mut pm = self.frame.pixmap();
                if let Some(path) = gfx::rrect(x0 as f32, y0 as f32, sw as f32, sh as f32, 0.0) {
                    let mut border = Paint::default();
                    border.set_color(Color::from_rgba8(255, 255, 255, 245));
                    pm.stroke_path(&path, &border, &Stroke { width: (1.5 * scale).max(1.5), ..Default::default() }, Transform::identity(), None);
                }
                // Dimension badge pill (e.g. "640 × 360")
                let badge = format!("{sw} × {sh}");
                let font = Font { face: gfx::ui_face(), px: (12.0 * scale * 2.0).round() as i32, weight: 600 };
                if let Some(txt) = gfx::panel_text(&badge, font, (252, 253, 255)) {
                    let bw = (txt.width() as f32 + 18.0 * scale).ceil();
                    let bh = (24.0 * scale).ceil();
                    let bx = (x0 as f32).clamp(6.0, (self.vw as f32 - bw - 6.0).max(6.0));
                    let by = if y0 as f32 >= bh + 10.0 * scale {
                        y0 as f32 - bh - 6.0 * scale
                    } else {
                        (y0 as f32 + 8.0 * scale).min((self.vh as f32 - bh - 6.0).max(6.0))
                    };
                    if let Some(pill) = gfx::rrect(bx, by, bw, bh, bh * 0.5) {
                        let mut bg = Paint::default();
                        bg.anti_alias = true;
                        bg.set_color(Color::from_rgba8(28, 22, 18, 215));
                        pm.fill_path(&pill, &bg, FillRule::Winding, Transform::identity(), None);
                        let mut rim = Paint::default();
                        rim.anti_alias = true;
                        rim.set_color(Color::from_rgba8(255, 255, 255, 92));
                        pm.stroke_path(&pill, &rim, &Stroke { width: 1.0, ..Default::default() }, Transform::identity(), None);
                    }
                    let tx = (bx + (bw - txt.width() as f32) * 0.5).round() as i32;
                    let ty = (by + (bh - txt.height() as f32) * 0.5).round() as i32;
                    pm.draw_pixmap(tx, ty, txt.as_ref(), &PixmapPaint::default(), Transform::identity(), None);
                    let badge_rect = RECT {
                        left: (bx.floor() as i32 - 3).max(0),
                        top: (by.floor() as i32 - 3).max(0),
                        right: ((bx + bw).ceil() as i32 + 3).min(self.vw as i32),
                        bottom: ((by + bh).ceil() as i32 + 3).min(self.vh as i32),
                    };
                    cur_bounds = union_rect(cur_bounds, badge_rect);
                }
            }
        }
        self.prev_dirty = Some(cur_bounds);
        let inv = union_rect_opt(dirty, cur_bounds);
        unsafe {
            let _ = InvalidateRect(self.hwnd, Some(&inv), false);
        }
    }

    fn extract_bgr(&mut self, x0: i32, y0: i32, x1: i32, y1: i32) -> Option<(u32, u32, Vec<u8>)> {
        let w = (x1 - x0).max(0) as u32;
        let h = (y1 - y0).max(0) as u32;
        if w < 3 || h < 3 {
            return None;
        }
        let stride = self.vw as usize * 4;
        let src = self.raw.bytes();
        let mut bgr = Vec::with_capacity(w as usize * h as usize * 3);
        for y in y0 as usize..y1 as usize {
            let row = y * stride;
            for x in x0 as usize..x1 as usize {
                let o = row + x * 4;
                bgr.extend_from_slice(&[src[o], src[o + 1], src[o + 2]]);
            }
        }
        Some((w, h, bgr))
    }

    pub fn handle(&mut self, ev: SnipEv) -> (SnipOutcome, Option<(u32, u32, Vec<u8>)>) {
        match ev {
            SnipEv::Down(x, y) => {
                self.anchor = Some((x, y));
                unsafe {
                    SetCapture(self.hwnd);
                }
                self.update_selection((x, y));
                (SnipOutcome::KeepOpen, None)
            }
            SnipEv::Move(x, y) => {
                if self.anchor.is_some() {
                    self.update_selection((x, y));
                }
                (SnipOutcome::KeepOpen, None)
            }
            SnipEv::Up(x, y) => {
                unsafe {
                    let _ = ReleaseCapture();
                }
                let Some((ax, ay)) = self.anchor.take() else {
                    return (SnipOutcome::KeepOpen, None);
                };
                let (x0, y0, x1, y1) = normalize_selection(ax, ay, x, y, self.vw as i32, self.vh as i32);
                if let Some(crop) = self.extract_bgr(x0, y0, x1, y1) {
                    return (SnipOutcome::Finished, Some(crop));
                }
                // Tiny accidental click: reset selection cleanly and stay ready
                if let Some(prev) = self.prev_dirty.take() {
                    self.restore_dim_rect(prev);
                    unsafe {
                        let _ = InvalidateRect(self.hwnd, Some(&prev), false);
                    }
                }
                (SnipOutcome::KeepOpen, None)
            }
            SnipEv::Key(0x1B) | SnipEv::Cancel => (SnipOutcome::Finished, None),
            SnipEv::Key(0x0D) => {
                // Enter captures the entire monitor containing the cursor
                let mut pt = POINT::default();
                unsafe {
                    let _ = GetCursorPos(&mut pt);
                }
                let mon = crate::display::at_point(pt).rect;
                let (x0, y0, x1, y1) = normalize_selection(
                    mon.left - self.vx,
                    mon.top - self.vy,
                    mon.right - self.vx,
                    mon.bottom - self.vy,
                    self.vw as i32,
                    self.vh as i32,
                );
                let crop = self.extract_bgr(x0, y0, x1, y1);
                (SnipOutcome::Finished, crop)
            }
            SnipEv::Key(_) => (SnipOutcome::KeepOpen, None),
        }
    }

    pub fn close(mut self, crop: Option<(u32, u32, Vec<u8>)>) {
        ACTIVE_DC.store(0, std::sync::atomic::Ordering::Release);
        let hwnd = self.hwnd;
        let prev = self.prev_fg;
        self.hwnd = HWND::default();
        unsafe {
            if !hwnd.0.is_null() {
                let _ = DestroyWindow(hwnd);
            }
        }
        // Release full-screen raw + frame surfaces IMMEDIATELY (0 bytes idle RAM!)
        drop(self);
        let _ = crate::win_takeover::trim_self_working_set();
        if !prev.0.is_null() {
            unsafe {
                if IsWindow(prev).as_bool() && IsWindowVisible(prev).as_bool() && !IsIconic(prev).as_bool() {
                    let _ = SetForegroundWindow(prev);
                }
            }
        }
        if let Some((w, h, bgr)) = crop {
            let copied = build_cf_dib_24bpp(w, h, &bgr).is_some_and(|dib| copy_dib_to_clipboard(&dib));
            let _ = std::thread::Builder::new().name("snip-png-save".into()).spawn(move || {
                let path = unique_png_path();
                let _ = save_png_wic(&path, w, h, &bgr);
            });
            if copied {
                crate::osd::show_toast(crate::i18n::t("Screenshot copied to clipboard"));
            }
        }
    }
}

fn dim_copy(src: &[u8], dst: &mut [u8]) {
    for (s, d) in src.chunks_exact(4).zip(dst.chunks_exact_mut(4)) {
        d[0] = ((s[0] as u32 * DIM_NUM) >> 8) as u8;
        d[1] = ((s[1] as u32 * DIM_NUM) >> 8) as u8;
        d[2] = ((s[2] as u32 * DIM_NUM) >> 8) as u8;
        d[3] = 255;
    }
}

fn union_rect(a: RECT, b: RECT) -> RECT {
    RECT {
        left: a.left.min(b.left),
        top: a.top.min(b.top),
        right: a.right.max(b.right),
        bottom: a.bottom.max(b.bottom),
    }
}

fn union_rect_opt(a: Option<RECT>, b: RECT) -> RECT {
    match a {
        Some(r) => union_rect(r, b),
        None => b,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_normalization_and_clamp() {
        assert_eq!(normalize_selection(300, 400, 100, 150, 1920, 1080), (100, 150, 300, 400));
        assert_eq!(normalize_selection(-20, -10, 2500, 1200, 1920, 1080), (0, 0, 1920, 1080));
    }

    #[test]
    fn cf_dib_24bpp_stride_and_bottom_up_order() {
        // Test unaligned widths 1, 3, 5, 17 (every row must pad to 4-byte boundary)
        for w in [1u32, 3, 5, 17] {
            let h = 2u32;
            let mut bgr = vec![0u8; w as usize * h as usize * 3];
            // Top row = pure red (BGR 0,0,255); bottom row = pure blue (BGR 255,0,0)
            for x in 0..w as usize {
                bgr[x * 3 + 2] = 255;
                bgr[(w as usize + x) * 3] = 255;
            }
            let dib = build_cf_dib_24bpp(w, h, &bgr).unwrap();
            let stride = (w as usize * 3 + 3) & !3;
            assert_eq!(dib.len(), 40 + stride * h as usize);
            // Bottom-up: first row in DIB is original bottom row (blue)
            assert_eq!(&dib[40..43], &[255, 0, 0]);
            // Second row in DIB is original top row (red)
            assert_eq!(&dib[40 + stride..40 + stride + 3], &[0, 0, 255]);
        }
    }

    #[test]
    fn wic_png_roundtrip_preserves_dimensions_and_pixels() {
        let (w, h) = (7u32, 5u32);
        let mut bgr = Vec::with_capacity(w as usize * h as usize * 3);
        for _ in 0..(w * h) {
            bgr.extend_from_slice(&[200, 120, 40]); // BGR
        }
        let tmp = std::env::temp_dir().join(format!("macdock_snip_test_{}.png", std::process::id()));
        assert!(save_png_wic(&tmp, w, h, &bgr));
        let bytes = std::fs::read(&tmp).unwrap();
        let _ = std::fs::remove_file(&tmp);
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }
        let decoded = crate::gfx::image_bytes(&bytes, 64).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (w, h));
        assert_eq!(&decoded.data()[..4], &[200, 120, 40, 255]);
    }
}
