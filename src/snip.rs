//! Pure-Rust GPU-Accelerated Interactive Screen Region Capture (`src/snip.rs`).
//!
//! Replaces heavy WinUI3 `ms-screenclip:` / `ScreenClippingHost.exe` + `SnippingTool.exe` (~150 MB)
//! with an instant native virtual-screen capture overlay:
//! - Captures all monitors 1:1 native pixels into a single CPU `raw` DIB (`SRCCOPY | CAPTUREBLT`).
//! - Uploads `raw` once via `GpuSurface::upload_tiled_bgra(...)` (supporting multi-monitor virtual
//!   screens larger than `max_texture_dim()` via GPU tiles) onto `WS_EX_NOREDIRECTIONBITMAP`.
//! - Renders dimmed backdrop + 1:1 selection via `push_snip_quad` + white selection border +
//!   floating GPU dimension/hint pill at full display refresh rate (zero duplicate CPU `frame` DIB
//!   and zero CPU `dim_copy`/`restore_dim_rect` pixel loops).
//! - Copies 24bpp bottom-up `CF_DIB` silently to Windows clipboard on release (zero toast emitted)
//!   + encodes lossless PNG via WIC on a short background thread into `Pictures\Screenshots`.
//! - Releases 100% of CPU & GPU buffers immediately on close.

use std::mem::size_of;
use std::path::{Path, PathBuf};

use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{GlobalFree, GENERIC_WRITE, HANDLE, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{BitBlt, GetDC, ReleaseDC, ValidateRect, BITMAPINFOHEADER, BI_RGB, CAPTUREBLT, SRCCOPY};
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
use crate::gpu_ui::{self, FrameOpts, GpuDrawList, GpuSurface, SurfaceTelemetry};

const DIM_FACTOR: f32 = 136.0 / 256.0; // ~53% brightness dimmed backdrop outside the bright selection box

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
pub fn save_png_wic(path: &Path, w: u32, h: u32, bgr: &[u8]) -> bool {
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

unsafe extern "system" fn snip_wndproc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let pt = || ((lp.0 & 0xFFFF) as i16 as i32, ((lp.0 >> 16) & 0xFFFF) as i16 as i32);
    match msg {
        WM_ERASEBKGND => return LRESULT(1),
        WM_DPICHANGED => return LRESULT(0),
        WM_PAINT => {
            let _ = ValidateRect(h, None);
            return LRESULT(0);
        }
        WM_SETCURSOR => {
            if let Ok(cur) = LoadCursorW(None, IDC_CROSS) {
                SetCursor(cur);
            }
            return LRESULT(1);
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
    gpu: GpuSurface,
    last_gpu_gen: u64,
    dl: GpuDrawList,
    tiles: Vec<(u64, f32, f32, f32, f32)>,
    hint_key: Option<(u64, f32, f32)>,
    hint_scale: f32,
    show_hint: bool,
    anchor: Option<(i32, i32)>,
    current: (i32, i32),
    prev_fg: HWND,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SnipResult {
    pub copied: bool,
    pub toast_emitted: bool,
}

/// Complete screenshot capture silently: copy 24bpp `CF_DIB` to clipboard and
/// optionally spawn the background WIC PNG saver without emitting any toast notification.
pub fn finish_capture_with<F>(
    w: u32,
    h: u32,
    bgr: Vec<u8>,
    copy_fn: F,
    save_png: bool,
) -> SnipResult
where
    F: FnOnce(&[u8]) -> bool,
{
    let Some(dib) = build_cf_dib_24bpp(w, h, &bgr) else {
        return SnipResult { copied: false, toast_emitted: false };
    };
    let copied = copy_fn(&dib);
    if save_png {
        let _ = std::thread::Builder::new().name("snip-png-save".into()).spawn(move || {
            let path = unique_png_path();
            let _ = save_png_wic(&path, w, h, &bgr);
        });
    }
    SnipResult { copied, toast_emitted: false }
}

pub fn finish_capture(w: u32, h: u32, bgr: Vec<u8>) -> SnipResult {
    finish_capture_with(w, h, bgr, copy_dib_to_clipboard, true)
}

pub struct CapturedScreen {
    vx: i32,
    vy: i32,
    vw: u32,
    vh: u32,
    prev_fg: HWND,
    raw: Surface,
}

thread_local! {
    static STAGED_CAPTURE: std::cell::RefCell<Option<CapturedScreen>> = const { std::cell::RefCell::new(None) };
}

/// Capture the entire virtual desktop right now (including topmost popup menus and flyouts).
pub fn capture_virtual_screen() -> Option<CapturedScreen> {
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
        for px in raw.bytes().chunks_exact_mut(4) {
            px[3] = 255;
        }
        Some(CapturedScreen { vx, vy, vw, vh, prev_fg, raw })
    }
}

/// Snapshot the screen immediately (e.g. while a modal popup menu is still visible) for `SnipOverlay`.
pub fn stage_capture() {
    if let Some(cap) = capture_virtual_screen() {
        STAGED_CAPTURE.with(|slot| *slot.borrow_mut() = Some(cap));
    }
}

pub fn take_staged_capture() -> Option<CapturedScreen> {
    STAGED_CAPTURE.with(|slot| slot.borrow_mut().take())
}

impl SnipOverlay {
    pub fn open_captured(cap: CapturedScreen) -> Option<Self> {
        unsafe {
            let CapturedScreen { vx, vy, vw, vh, prev_fg, mut raw } = cap;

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
                WS_EX_NOREDIRECTIONBITMAP | WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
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

            let mut gpu = match GpuSurface::new(hwnd, "Snip") {
                Ok(g) => g,
                Err(_) => {
                    let _ = DestroyWindow(hwnd);
                    return None;
                }
            };
            if gpu.resize(vw, vh).is_err() {
                let _ = DestroyWindow(hwnd);
                return None;
            }
            let tile_max = gpu.max_texture_dim();
            let tiles = gpu.upload_tiled_bgra(0x5A19_0001, vw, vh, raw.bytes(), tile_max);
            if tiles.is_empty() {
                let _ = DestroyWindow(hwnd);
                return None;
            }

            let (_, init_scale) = crate::display::cursor_work_area();
            let hint_scale = init_scale as f32;
            let hint_key = Self::build_hint_key(&mut gpu, hint_scale);
            let last_gpu_gen = gpu.generation();

            let mut overlay = Self {
                hwnd,
                vx,
                vy,
                vw,
                vh,
                raw,
                gpu,
                last_gpu_gen,
                dl: GpuDrawList::new(),
                tiles,
                hint_key,
                hint_scale,
                show_hint: true,
                anchor: None,
                current: (0, 0),
                prev_fg,
            };
            overlay.render();
            let _ = ShowWindow(hwnd, SW_SHOW);
            crate::shell::focus_window(hwnd);
            let _ = SetFocus(hwnd);
            Some(overlay)
        }
    }

    fn build_hint_key(gpu: &mut GpuSurface, s: f32) -> Option<(u64, f32, f32)> {
        let label = crate::i18n::t("Drag to select · Enter full screen · Esc cancel");
        let font = Font { face: gfx::ui_face(), px: (13.0 * s).round().max(9.0) as i32, weight: 500 };
        const SNIP_HINT_SLOT: u64 = 0x5A19_1000;
        crate::dwrite::rasterize(label, font, true).and_then(|mask| {
            gpu.upsert_texture_rgba(SNIP_HINT_SLOT, mask.w, mask.h, &mask.bgra)
                .then_some((SNIP_HINT_SLOT, mask.w as f32, mask.h as f32))
        })
    }

    fn sync_gpu_gen(&mut self) {
        let gen = self.gpu.generation();
        if gen != self.last_gpu_gen {
            let tile_max = self.gpu.max_texture_dim();
            self.tiles = self.gpu.upload_tiled_bgra(0x5A19_0001, self.vw, self.vh, self.raw.bytes(), tile_max);
            self.hint_key = Self::build_hint_key(&mut self.gpu, self.hint_scale);
            self.last_gpu_gen = gen;
        }
    }

    fn build_draw_list(&mut self) -> FrameOpts {
        self.dl.clear();
        for &(key, x, y, w, h) in &self.tiles {
            self.dl.push_snip_quad(key, x, y, w, h, DIM_FACTOR);
        }

        let mut snip_rect = [0.0f32; 4];
        if let Some((ax, ay)) = self.anchor {
            let (x0, y0, x1, y1) = normalize_selection(ax, ay, self.current.0, self.current.1, self.vw as i32, self.vh as i32);
            let (sw, sh) = (x1 - x0, y1 - y0);
            if sw >= 1 && sh >= 1 {
                snip_rect = [x0 as f32, y0 as f32, x1 as f32, y1 as f32];
                let scale = crate::display::at_point(POINT {
                    x: self.vx + self.current.0,
                    y: self.vy + self.current.1,
                })
                .scale as f32;
                let border_w = (1.5 * scale).max(1.5);
                self.dl.push_outline(
                    x0 as f32,
                    y0 as f32,
                    sw as f32,
                    sh as f32,
                    0.0,
                    border_w,
                    [1.0, 1.0, 1.0, 245.0 / 255.0],
                );

                // Floating GPU dimension pill (e.g. "640 × 360") via DirectWrite + fixed slot (zero drag TexCache churn)
                let badge = format!("{sw} × {sh}");
                let font = Font { face: gfx::ui_face(), px: (12.0 * scale).round().max(8.0) as i32, weight: 600 };
                const SNIP_BADGE_SLOT: u64 = 0x5A19_2000;
                if let Some(mask) = crate::dwrite::rasterize(&badge, font, true) {
                    if self.gpu.upsert_texture_rgba(SNIP_BADGE_SLOT, mask.w, mask.h, &mask.bgra) {
                        let tw = mask.w as f32;
                        let th = mask.h as f32;
                        let bw = (tw + 18.0 * scale).ceil();
                        let bh = (24.0 * scale).ceil();
                        let bx = (x0 as f32).clamp(6.0, (self.vw as f32 - bw - 6.0).max(6.0));
                        let by = if y0 as f32 >= bh + 10.0 * scale {
                            y0 as f32 - bh - 6.0 * scale
                        } else {
                            (y0 as f32 + 8.0 * scale).min((self.vh as f32 - bh - 6.0).max(6.0))
                        };
                        self.dl.push_rrect_outlined(
                            bx,
                            by,
                            bw,
                            bh,
                            bh * 0.5,
                            [28.0 / 255.0, 22.0 / 255.0, 18.0 / 255.0, 215.0 / 255.0],
                            1.0,
                            [1.0, 1.0, 1.0, 92.0 / 255.0],
                        );
                        let tx = (bx + (bw - tw) * 0.5).round();
                        let ty = (by + (bh - th) * 0.5).round();
                        self.dl.push_dwrite_gray_text(
                            SNIP_BADGE_SLOT,
                            tx,
                            ty,
                            tw,
                            th,
                            [252.0 / 255.0, 253.0 / 255.0, 1.0, 1.0],
                        );
                    }
                }
            }
        } else if self.show_hint {
            let (work, scale) = crate::display::cursor_work_area();
            let s = scale as f32;
            if (s - self.hint_scale).abs() > 0.01 {
                self.hint_scale = s;
                self.hint_key = Self::build_hint_key(&mut self.gpu, s);
            }
            if let Some((key, tw, th)) = self.hint_key {
                let pill_w = (tw / s + 30.0).ceil() * s;
                let pill_h = 34.0 * s;
                let lx = ((work.left + work.right) / 2 - self.vx) as f32 - pill_w * 0.5;
                let ly = (work.top - self.vy) as f32 + 26.0 * s;
                self.dl.push_rrect_outlined(
                    lx,
                    ly,
                    pill_w,
                    pill_h,
                    pill_h * 0.5,
                    [32.0 / 255.0, 26.0 / 255.0, 22.0 / 255.0, 212.0 / 255.0],
                    (1.0 * s).max(1.0),
                    [1.0, 1.0, 1.0, 86.0 / 255.0],
                );
                self.dl.push_dwrite_gray_text(
                    key,
                    (lx + (pill_w - tw) * 0.5).round(),
                    (ly + (pill_h - th) * 0.5).round(),
                    tw,
                    th,
                    [250.0 / 255.0, 252.0 / 255.0, 1.0, 1.0],
                );
            }
        }

        FrameOpts {
            snip_rect,
            ..Default::default()
        }
    }

    fn render(&mut self) {
        self.sync_gpu_gen();
        let opts = self.build_draw_list();
        let _ = self.gpu.render(&mut self.dl, opts);
        if self.gpu.generation() != self.last_gpu_gen {
            self.sync_gpu_gen();
            let opts = self.build_draw_list();
            let _ = self.gpu.render(&mut self.dl, opts);
        }
    }

    fn update_selection(&mut self, cur: (i32, i32)) {
        self.current = cur;
        self.show_hint = false;
        self.render();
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
                self.render();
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
        self.gpu.release_transient();
        let hwnd = self.hwnd;
        let prev = self.prev_fg;
        self.hwnd = HWND::default();
        unsafe {
            if !hwnd.0.is_null() {
                let _ = DestroyWindow(hwnd);
            }
        }
        // Release CPU raw buffer & GPU surface IMMEDIATELY before saving/copying!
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
            let _ = finish_capture(w, h, bgr);
        }
    }
}

fn build_sample_snip_scene(gpu: &mut GpuSurface, dl: &mut GpuDrawList, w: u32, h: u32, sel: [f32; 4]) -> FrameOpts {
    let mut raw = vec![0u8; w as usize * h as usize * 4];
    for y in 0..h as usize {
        for x in 0..w as usize {
            let o = (y * w as usize + x) * 4;
            raw[o] = ((x * 200) / w.max(1) as usize + 35) as u8;
            raw[o + 1] = ((y * 170) / h.max(1) as usize + 45) as u8;
            raw[o + 2] = 160;
            raw[o + 3] = 255;
        }
    }
    let tiles = gpu.upload_tiled_bgra(0x5A19_9999, w, h, &raw, gpu.max_texture_dim());
    dl.clear();
    for (key, tx, ty, tw, th) in tiles {
        dl.push_snip_quad(key, tx, ty, tw, th, DIM_FACTOR);
    }
    let sw = (sel[2] - sel[0]).max(1.0);
    let sh = (sel[3] - sel[1]).max(1.0);
    dl.push_outline(sel[0], sel[1], sw, sh, 0.0, 2.0, [1.0, 1.0, 1.0, 0.96]);
    let badge = format!("{} × {}", sw.round() as i32, sh.round() as i32);
    let font = Font { face: gfx::ui_face(), px: 18, weight: 600 };
    const SAMPLE_BADGE_SLOT: u64 = 0x5A19_8888;
    if let Some(mask) = crate::dwrite::rasterize(&badge, font, true) {
        if gpu.upsert_texture_rgba(SAMPLE_BADGE_SLOT, mask.w, mask.h, &mask.bgra) {
            let (tw, th) = (mask.w as f32, mask.h as f32);
            let bw = tw + 24.0;
            let bh = 32.0;
            let bx = sel[0];
            let by = (sel[1] - bh - 8.0).max(8.0);
            dl.push_rrect_outlined(bx, by, bw, bh, bh * 0.5, [0.11, 0.09, 0.07, 0.85], 1.0, [1.0, 1.0, 1.0, 0.36]);
            dl.push_dwrite_gray_text(
                SAMPLE_BADGE_SLOT,
                (bx + (bw - tw) * 0.5).round(),
                (by + (bh - th) * 0.5).round(),
                tw,
                th,
                [252.0 / 255.0, 253.0 / 255.0, 1.0, 1.0],
            );
        }
    }
    FrameOpts {
        snip_rect: sel,
        ..Default::default()
    }
}

/// Render a representative Snip overlay frame offscreen via D3D11 readback for `--verify-surfaces`.
pub fn render_offscreen_sample(out_dir: &Path) -> Result<SurfaceTelemetry, String> {
    let (w, h) = (640u32, 400u32);
    let mut gpu = GpuSurface::new_offscreen("Snip", w, h)
        .map_err(|e| format!("Snip offscreen init: {e}"))?;
    let mut dl = GpuDrawList::new();
    let opts = build_sample_snip_scene(&mut gpu, &mut dl, w, h, [140.0, 90.0, 500.0, 310.0]);
    let pm = gpu
        .render_offscreen(&mut dl, opts, w, h)
        .map_err(|e| format!("Snip offscreen render: {e}"))?;
    if !GpuSurface::write_png(&pm, &out_dir.join("Snip.png")) {
        return Err("Snip write_png failed".into());
    }
    gpu_ui::snapshot_telemetry()
        .into_iter()
        .find(|t| t.name == "Snip")
        .ok_or_else(|| "Snip telemetry missing".into())
}

/// Render `frames` offscreen Snip drag frames for `--bench` (with 2 warmup frames + split timing).
pub fn bench_offscreen_frames(frames: usize) -> Result<(Vec<f64>, f64), String> {
    let (w, h) = (1280u32, 720u32);
    let mut gpu = GpuSurface::new_offscreen("Snip", w, h)
        .map_err(|e| format!("Snip bench init: {e}"))?;
    let mut raw = vec![160u8; w as usize * h as usize * 4];
    for px in raw.chunks_exact_mut(4) {
        px[3] = 255;
    }
    let tiles = gpu.upload_tiled_bgra(0x5A19_7777, w, h, &raw, gpu.max_texture_dim());
    let mut dl = GpuDrawList::new();
    for _ in 0..2 {
        dl.clear();
        for &(key, tx, ty, tw, th) in &tiles {
            dl.push_snip_quad(key, tx, ty, tw, th, DIM_FACTOR);
        }
        dl.push_outline(200.0, 120.0, 200.0, 120.0, 0.0, 2.0, [1.0, 1.0, 1.0, 0.96]);
        let opts = FrameOpts { snip_rect: [200.0, 120.0, 400.0, 240.0], ..Default::default() };
        let _ = gpu
            .render_offscreen_timed(&mut dl, opts, w, h)
            .map_err(|e| format!("Snip bench warmup: {e}"))?;
    }
    let mut times = Vec::with_capacity(frames);
    let mut rb_sum = 0.0f64;
    for i in 0..frames {
        let frac = (i as f32 / frames.max(1) as f32).clamp(0.1, 1.0);
        let x1 = 200.0 + 820.0 * frac;
        let y1 = 120.0 + 460.0 * frac;
        dl.clear();
        for &(key, tx, ty, tw, th) in &tiles {
            dl.push_snip_quad(key, tx, ty, tw, th, DIM_FACTOR);
        }
        dl.push_outline(200.0, 120.0, x1 - 200.0, y1 - 120.0, 0.0, 2.0, [1.0, 1.0, 1.0, 0.96]);
        let opts = FrameOpts {
            snip_rect: [200.0, 120.0, x1, y1],
            ..Default::default()
        };
        let (_, submit_ms, readback_ms) = gpu
            .render_offscreen_timed(&mut dl, opts, w, h)
            .map_err(|e| format!("Snip bench frame: {e}"))?;
        times.push(submit_ms);
        rb_sum += readback_ms;
    }
    Ok((times, rb_sum / frames.max(1) as f64))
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

    #[test]
    fn silent_snip_completion_copies_dib_without_toast() {
        let (w, h) = (4u32, 3u32);
        let bgr = vec![128u8; w as usize * h as usize * 3];
        let mut saw_dib = false;
        let res = finish_capture_with(
            w,
            h,
            bgr,
            |dib| {
                saw_dib = dib.len() > 40;
                true
            },
            false,
        );
        assert!(saw_dib);
        assert_eq!(res, SnipResult { copied: true, toast_emitted: false });

        // Failed clipboard copy or invalid dimensions also never emit a toast.
        let fail_copy = finish_capture_with(2, 2, vec![0u8; 12], |_| false, false);
        assert_eq!(fail_copy, SnipResult { copied: false, toast_emitted: false });

        let empty_crop = finish_capture_with(0, 0, Vec::new(), |_| true, false);
        assert_eq!(empty_crop, SnipResult { copied: false, toast_emitted: false });
    }

    #[test]
    fn snip_offscreen_gpu_render_succeeds() {
        let dir = std::env::temp_dir().join(format!("macdock_snip_gpu_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let tele = render_offscreen_sample(&dir).expect("snip render_offscreen_sample");
        assert_eq!(tele.backend, "d3d11_dcomp");
        assert!(tele.frames_presented >= 1);
        assert!(dir.join("Snip.png").is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
