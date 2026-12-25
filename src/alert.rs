//! Pure-Rust Apple macOS 26 Tahoe Clear Liquid Glass Alert Modal (`src/alert.rs`).
//!
//! Renders on `WS_EX_NOREDIRECTIONBITMAP` via `gpu_ui::GpuSurface` (`"Alert"`) with GPU
//! separable backdrop blur, analytical Clear Liquid Glass card refraction, GPU reveal zoom/opacity
//! at full display refresh rate, `HTTRANSPARENT` outside card bounds, and zero idle VRAM on close.

use std::cell::Cell;
use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::{AtomicIsize, AtomicU32, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::Instant;

use tiny_skia::{Color, FillRule, LineCap, Paint, PathBuilder, Pixmap, PixmapMut, Stroke, Transform};
use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::ValidateRect;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    ReleaseCapture, SetCapture, SetFocus, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT,
};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::gfx::{self, Font};
use crate::gpu_ui::{self, FrameOpts, GpuDrawList, GpuSurface, PlateSpec, PlateStyle, SurfaceTelemetry};

pub const WM_ALERT_WAKE: u32 = WM_APP + 78;

const CARD_W: f32 = 304.0;
const CARD_R: f32 = 26.0;
const MARGIN: f32 = 28.0;
const BTN_H: f32 = 34.0;
const BTN_GAP: f32 = 10.0;
const IN_MS: f32 = 155.0;

const WM_MOUSELEAVE: u32 = 0x02A3;

thread_local! {
    static ACTIVE_CARD_SCREEN: Cell<Option<(i32, i32, i32, i32)>> = const { Cell::new(None) };
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AlertIcon {
    Lock,
    Power,
    Quit,
    Warning,
    Trash,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AlertTone {
    Primary,
    Destructive,
}

pub struct AlertReq {
    pub icon: AlertIcon,
    pub title: String,
    pub body: String,
    pub confirm_label: String,
    pub cancel_label: Option<String>,
    pub tone: AlertTone,
    pub default_confirm: bool,
    pub on_confirm: Option<Box<dyn FnOnce() + Send>>,
}

#[derive(Clone, Copy, Debug)]
pub enum AlertEv {
    Move(i32, i32),
    Leave,
    Down(i32, i32),
    Up(i32, i32),
    Key(u32),
    Deactivated,
}

static MAIN_TID: AtomicU32 = AtomicU32::new(0);
static MAIN_HWND: AtomicIsize = AtomicIsize::new(0);
static PENDING: LazyLock<Mutex<VecDeque<AlertReq>>> = LazyLock::new(|| Mutex::new(VecDeque::new()));

pub fn init_main_thread() {
    MAIN_TID.store(unsafe { GetCurrentThreadId() }, Ordering::Relaxed);
}

/// Bind the resident main UI HWND so cross-thread alerts are delivered via `PostMessageW`
/// (which survives modal menu/drag loops, unlike `PostThreadMessageW`).
pub fn init_main_hwnd(hwnd: HWND) {
    MAIN_HWND.store(hwnd.0 as isize, Ordering::Release);
}

/// Queue a Clear Liquid Glass alert from any thread (UI thread or switcher background thread).
pub fn post(req: AlertReq) {
    if let Ok(mut q) = PENDING.lock() {
        q.push_back(req);
    }
    let main_tid = MAIN_TID.load(Ordering::Relaxed);
    let cur_tid = unsafe { GetCurrentThreadId() };
    if main_tid == 0 || cur_tid == main_tid {
        crate::push(crate::Ev::AlertWake);
    } else {
        let hwnd = MAIN_HWND.load(Ordering::Acquire);
        unsafe {
            if hwnd != 0 {
                let _ = PostMessageW(HWND(hwnd as *mut _), WM_ALERT_WAKE, WPARAM(0), LPARAM(0));
            } else {
                let _ = PostThreadMessageW(main_tid, WM_ALERT_WAKE, WPARAM(0), LPARAM(0));
            }
        }
    }
}

pub fn pop_pending() -> Option<AlertReq> {
    PENDING.lock().ok()?.pop_front()
}

pub fn has_pending() -> bool {
    PENDING.lock().is_ok_and(|q| !q.is_empty())
}

/// One-button Clear Liquid Glass warning/notice modal.
pub fn warn(title: impl Into<String>, body: impl Into<String>) {
    post(AlertReq {
        icon: AlertIcon::Warning,
        title: title.into(),
        body: body.into(),
        confirm_label: crate::i18n::t("OK").into(),
        cancel_label: None,
        tone: AlertTone::Primary,
        default_confirm: true,
        on_confirm: None,
    });
}

/// Lock Screen confirmation modal (replaces Win32 `MessageBoxW` from bottom wing & Control Center).
pub fn confirm_lock() {
    post(AlertReq {
        icon: AlertIcon::Lock,
        title: crate::i18n::t("Lock Screen").into(),
        body: crate::i18n::t("Lock this PC now?").into(),
        confirm_label: crate::i18n::t("Lock").into(),
        cancel_label: Some(crate::i18n::t("Cancel").into()),
        tone: AlertTone::Primary,
        default_confirm: false,
        on_confirm: Some(Box::new(|| unsafe {
            let _ = windows::Win32::System::Shutdown::LockWorkStation();
        })),
    });
}

/// Quit MacDock confirmation modal (restores Windows taskbar cleanly on confirm).
pub fn confirm_quit_dock() {
    post(AlertReq {
        icon: AlertIcon::Quit,
        title: crate::i18n::t("Quit Dock").trim_end_matches('…').to_string(),
        body: crate::i18n::t("Quit Dock and restore the Windows taskbar?").into(),
        confirm_label: crate::i18n::t("Quit").into(),
        cancel_label: Some(crate::i18n::t("Cancel").into()),
        tone: AlertTone::Destructive,
        default_confirm: false,
        on_confirm: Some(Box::new(|| crate::push(crate::Ev::Quit))),
    });
}

/// Quit an app by closing all of its windows after Liquid Glass confirmation (thread-safe for Switcher too).
pub fn confirm_close_all(app: &str, targets: Vec<(isize, u32)>) {
    let n = targets.len();
    let title = crate::i18n::fill("Quit {}", app);
    let body = if n <= 1 {
        crate::i18n::fill("Quit {}…", app).trim_end_matches('…').to_string()
    } else {
        crate::i18n::t("Close all {n} windows of {app}?")
            .replace("{n}", &n.to_string())
            .replace("{app}", app)
    };
    post(AlertReq {
        icon: AlertIcon::Quit,
        title,
        body,
        confirm_label: crate::i18n::t("Quit").into(),
        cancel_label: Some(crate::i18n::t("Cancel").into()),
        tone: AlertTone::Destructive,
        default_confirm: false,
        on_confirm: Some(Box::new(move || {
            let mut failed = false;
            for (h_raw, pid) in targets {
                let h = HWND(h_raw as *mut _);
                if pid != 0 && unsafe { IsWindow(h) }.as_bool() && crate::shell::window_pid(h) == pid {
                    if unsafe { PostMessageW(h, WM_SYSCOMMAND, WPARAM(SC_CLOSE as usize), LPARAM(0)) }.is_err() {
                        failed = true;
                    }
                }
            }
            if failed {
                warn(
                    crate::i18n::t("Dock"),
                    crate::i18n::t("Windows could not deliver the close request. Quit from the app instead."),
                );
            }
        })),
    });
}

/// Empty Recycle Bin confirmation modal + silent background `SHEmptyRecycleBinW` (zero Windows shell dialogs).
pub fn confirm_empty_trash() {
    post(AlertReq {
        icon: AlertIcon::Trash,
        title: crate::i18n::t("Empty Recycle Bin").into(),
        body: crate::i18n::t("Permanently erase all items in the Recycle Bin?").into(),
        confirm_label: crate::i18n::t("Empty Recycle Bin").into(),
        cancel_label: Some(crate::i18n::t("Cancel").into()),
        tone: AlertTone::Destructive,
        default_confirm: false,
        on_confirm: Some(Box::new(|| {
            let _ = std::thread::Builder::new().name("empty-trash".into()).spawn(|| {
                use windows::core::PCWSTR;
                use windows::Win32::UI::Shell::{
                    SHEmptyRecycleBinW, SHERB_NOCONFIRMATION, SHERB_NOPROGRESSUI, SHERB_NOSOUND,
                };
                unsafe {
                    let _ = SHEmptyRecycleBinW(
                        HWND::default(),
                        PCWSTR::null(),
                        SHERB_NOCONFIRMATION | SHERB_NOPROGRESSUI | SHERB_NOSOUND,
                    );
                }
                crate::dock::shell_tiles_stale();
            });
        })),
    });
}

#[inline]
fn rgba(r: u8, g: u8, b: u8, a: u8) -> [f32; 4] {
    [r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0, a as f32 / 255.0]
}

/// Premultiplied BGRA helper (`tiny_skia` stores BGRA bytes in this Windows DIB codebase).
#[inline]
fn bgra(r: u8, g: u8, b: u8, a: u8) -> Color {
    Color::from_rgba8(b, g, r, a)
}

fn measure_px_i32(text: &str, font: Font) -> i32 {
    crate::dwrite::measure_px(text, font)
        .map(|(w, _)| w.ceil() as i32)
        .unwrap_or_else(|| gfx::measure(text, font).0)
}

fn wrap_lines(text: &str, font: Font, max_px: i32) -> Vec<String> {
    let mut lines = Vec::new();
    for para in text.lines() {
        let trimmed = para.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut cur = String::new();
        for word in trimmed.split_whitespace() {
            let next = if cur.is_empty() { word.to_string() } else { format!("{cur} {word}") };
            if measure_px_i32(&next, font) <= max_px {
                cur = next;
                continue;
            }
            if !cur.is_empty() {
                lines.push(std::mem::take(&mut cur));
            }
            for ch in word.chars() {
                let prev = cur.len();
                cur.push(ch);
                if prev > 0 && measure_px_i32(&cur, font) > max_px {
                    cur.truncate(prev);
                    lines.push(std::mem::take(&mut cur));
                    cur.push(ch);
                }
            }
        }
        if !cur.is_empty() {
            lines.push(cur);
        }
    }
    if lines.len() > 6 {
        lines.truncate(6);
    }
    lines
}

unsafe extern "system" fn alert_wndproc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let pt = || ((lp.0 & 0xFFFF) as i16 as i32, ((lp.0 >> 16) & 0xFFFF) as i16 as i32);
    match msg {
        WM_ERASEBKGND => return LRESULT(1),
        WM_PAINT => {
            let _ = ValidateRect(h, None);
            return LRESULT(0);
        }
        WM_NCHITTEST => {
            let (sx, sy) = pt();
            let inside = ACTIVE_CARD_SCREEN.with(|c| {
                c.get().is_some_and(|(l, t, r, b)| sx >= l && sx < r && sy >= t && sy < b)
            });
            return LRESULT(if inside { HTCLIENT as isize } else { HTTRANSPARENT as isize });
        }
        WM_MOUSEMOVE => {
            let (x, y) = pt();
            crate::push(crate::Ev::Alert(AlertEv::Move(x, y)));
            return LRESULT(0);
        }
        WM_MOUSELEAVE => {
            crate::push(crate::Ev::Alert(AlertEv::Leave));
            return LRESULT(0);
        }
        WM_LBUTTONDOWN => {
            let (x, y) = pt();
            crate::push(crate::Ev::Alert(AlertEv::Down(x, y)));
            return LRESULT(0);
        }
        WM_LBUTTONUP => {
            let (x, y) = pt();
            crate::push(crate::Ev::Alert(AlertEv::Up(x, y)));
            return LRESULT(0);
        }
        WM_KEYDOWN => {
            crate::push(crate::Ev::Alert(AlertEv::Key(wp.0 as u32)));
            return LRESULT(0);
        }
        WM_ACTIVATE if (wp.0 & 0xFFFF) as u32 == WA_INACTIVE => {
            crate::push(crate::Ev::Alert(AlertEv::Deactivated));
        }
        WM_CANCELMODE => {
            crate::push(crate::Ev::Alert(AlertEv::Deactivated));
        }
        _ => {}
    }
    DefWindowProcW(h, msg, wp, lp)
}

fn create_window() -> Option<HWND> {
    unsafe {
        let hinst = GetModuleHandleW(None).ok()?;
        let class = w!("MacDockAlert");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(alert_wndproc),
            hInstance: hinst.into(),
            lpszClassName: class,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            ..Default::default()
        };
        RegisterClassW(&wc);
        CreateWindowExW(
            WS_EX_NOREDIRECTIONBITMAP | WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
            class,
            w!("MacDock Alert"),
            WS_POPUP,
            0,
            0,
            1,
            1,
            HWND::default(),
            HMENU::default(),
            hinst,
            None,
        )
        .ok()
    }
}

pub enum AlertOutcome {
    KeepOpen,
    Cancel,
    Confirm,
}

#[derive(Clone, Copy)]
struct TexRef {
    key: u64,
    w: f32,
    h: f32,
    rgba: [f32; 4],
}

struct CachedLabels {
    icon: Option<TexRef>,
    title: Option<TexRef>,
    body: Vec<Option<TexRef>>,
    cancel: Option<TexRef>,
    confirm: Option<TexRef>,
}

pub struct Alert {
    pub hwnd: HWND,
    req: AlertReq,
    dpi: f32,
    size_px: (u32, u32),
    card_h: f32,
    light: bool,
    under: Pixmap,
    body_lines: Vec<String>,
    gpu: GpuSurface,
    last_gpu_gen: u64,
    dl: GpuDrawList,
    labels: CachedLabels,
    /// Button DIP rectangles inside the window: index 0 = cancel (if dual), index 1 = confirm.
    btn_rects: [(f32, f32, f32, f32); 2],
    focused: usize, // 0 = cancel, 1 = confirm
    kb_nav: bool,
    hover: Option<usize>,
    pressed: Option<usize>,
    prev_fg: HWND,
    born: Instant,
    tracking: bool,
    motion: bool,
}

fn cache_text_tex(gpu: &mut GpuSurface, text: &str, font: Font, rgb: (u8, u8, u8), salt: u64) -> Option<TexRef> {
    if text.is_empty() {
        return None;
    }
    let rf = gfx::resolve_font(text, font);
    let key = gpu_ui::text_tex_key(text, rf.face, rf.px, rf.weight, (255, 255, 255)) ^ salt ^ 0x4457_0000;
    let mask = crate::dwrite::rasterize(text, font, true)?;
    let (w, h) = (mask.w as f32, mask.h as f32);
    if gpu.ensure_texture_rgba(key, mask.w, mask.h, &mask.bgra, false) {
        Some(TexRef {
            key,
            w,
            h,
            rgba: [rgb.0 as f32 / 255.0, rgb.1 as f32 / 255.0, rgb.2 as f32 / 255.0, 1.0],
        })
    } else {
        None
    }
}

fn build_labels(gpu: &mut GpuSurface, req: &AlertReq, body_lines: &[String], s: f32, light: bool) -> CachedLabels {
    let icon_sz = (46.0 * s).ceil().max(32.0) as u32;
    let glyph_rgb = match req.icon {
        AlertIcon::Lock => if light { (0, 108, 224) } else { (130, 200, 255) },
        AlertIcon::Power | AlertIcon::Quit | AlertIcon::Trash => if light { (218, 38, 30) } else { (255, 128, 120) },
        AlertIcon::Warning => if light { (194, 110, 0) } else { (255, 206, 104) },
    };
    let icon_key = 0xA1E7_0000_0000_0000u64
        | ((req.icon as u64) << 24)
        | ((light as u64) << 20)
        | ((s * 100.0).round() as u64);
    let icon = Pixmap::new(icon_sz, icon_sz).and_then(|mut pm| {
        let half = icon_sz as f32 * 0.5 / s;
        draw_alert_icon(&mut pm.as_mut(), half, half, req.icon, bgra(glyph_rgb.0, glyph_rgb.1, glyph_rgb.2, 250), s);
        gpu.ensure_texture(icon_key, &pm, false).then_some(TexRef {
            key: icon_key,
            w: icon_sz as f32,
            h: icon_sz as f32,
            rgba: [1.0; 4],
        })
    });

    let pri_rgb = if light { (18, 23, 33) } else { (250, 252, 255) };
    let sec_rgb = if light { (56, 66, 84) } else { (220, 230, 246) };
    let title_font = Font { face: gfx::ui_face(), px: (15.5 * s).round().max(10.0) as i32, weight: 700 };
    let body_font = Font { face: gfx::ui_face(), px: (12.5 * s).round().max(9.0) as i32, weight: 400 };
    let btn_font = Font { face: gfx::ui_face(), px: (13.0 * s).round().max(9.0) as i32, weight: 600 };

    let title = cache_text_tex(gpu, &req.title, title_font, pri_rgb, 0xA1E7_0001);
    let body = body_lines
        .iter()
        .enumerate()
        .map(|(i, line)| cache_text_tex(gpu, line, body_font, sec_rgb, 0xA1E7_0100 + i as u64))
        .collect();
    let cancel = req
        .cancel_label
        .as_deref()
        .and_then(|lbl| cache_text_tex(gpu, lbl, btn_font, pri_rgb, 0xA1E7_0002));
    let confirm = cache_text_tex(gpu, &req.confirm_label, btn_font, (255, 255, 255), 0xA1E7_0003);
    CachedLabels { icon, title, body, cancel, confirm }
}

impl Alert {
    pub fn open(req: AlertReq, motion: bool) -> Option<Self> {
        let (work, scale) = crate::display::cursor_work_area();
        let s = scale as f32;
        let prev_fg = unsafe { GetForegroundWindow() };

        let body_font = Font { face: gfx::ui_face(), px: (12.5 * s).round().max(9.0) as i32, weight: 400 };
        let body_lines = wrap_lines(&req.body, body_font, ((CARD_W - 44.0) * s) as i32);
        let body_line_h = 18.0f32;
        let body_block_h = if body_lines.is_empty() { 0.0 } else { body_lines.len() as f32 * body_line_h + 6.0 };

        // Top pad 20 + badge 46 + gap 14 + title 22 + gap 6 + body + gap 18 + btn 34 + bottom pad 20
        let card_h = (20.0 + 46.0 + 14.0 + 22.0 + 6.0 + body_block_h + 18.0 + BTN_H + 20.0).ceil();
        let pw = ((CARD_W + 2.0 * MARGIN) * s).ceil() as u32;
        let ph = ((card_h + 2.0 * MARGIN) * s).ceil() as u32;

        let win_x = work.left + ((work.right - work.left) - pw as i32) / 2;
        let win_y = work.top + (((work.bottom - work.top) as f32 * 0.45) as i32 - ph as i32 / 2).max(16);

        let under = gfx::capture_screen(win_x, win_y, pw, ph).unwrap_or_else(|| {
            let mut p = Pixmap::new(pw, ph).unwrap();
            p.fill(Color::from_rgba8(44, 44, 48, 255));
            p
        });
        let pad_px = (MARGIN * s).round() as i32;
        let luma = gfx::backdrop_luma(
            &under,
            pad_px,
            pad_px,
            (pw as i32 - 2 * pad_px).max(1),
            (ph as i32 - 2 * pad_px).max(1),
        );
        let light = luma > 0.54;

        let hwnd = create_window()?;
        let mut gpu = match GpuSurface::new(hwnd, "Alert") {
            Ok(g) => g,
            Err(_) => {
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
                return None;
            }
        };
        if gpu.resize(pw, ph).is_err() {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            return None;
        }
        let _ = gpu.upload_backdrop(1, &under);
        let _ = gpu.blur_backdrop(8.5 * s, true);

        let labels = build_labels(&mut gpu, &req, &body_lines, s, light);
        let last_gpu_gen = gpu.generation();

        let btn_y = MARGIN + card_h - 20.0 - BTN_H;
        let inner_w = CARD_W - 40.0;
        let btn_rects = if req.cancel_label.is_some() {
            let bw = (inner_w - BTN_GAP) * 0.5;
            [
                (MARGIN + 20.0, btn_y, bw, BTN_H),
                (MARGIN + 20.0 + bw + BTN_GAP, btn_y, bw, BTN_H),
            ]
        } else {
            [(0.0, 0.0, 0.0, 0.0), (MARGIN + 20.0, btn_y, inner_w, BTN_H)]
        };

        ACTIVE_CARD_SCREEN.with(|c| {
            c.set(Some((
                win_x + (MARGIN * s).floor() as i32,
                win_y + (MARGIN * s).floor() as i32,
                win_x + ((MARGIN + CARD_W) * s).ceil() as i32,
                win_y + ((MARGIN + card_h) * s).ceil() as i32,
            )));
        });

        let focused = if req.cancel_label.is_some() && !req.default_confirm { 0 } else { 1 };
        let mut alert = Self {
            hwnd,
            req,
            dpi: s,
            size_px: (pw, ph),
            card_h,
            light,
            under,
            body_lines,
            gpu,
            last_gpu_gen,
            dl: GpuDrawList::new(),
            labels,
            btn_rects,
            focused,
            kb_nav: false,
            hover: None,
            pressed: None,
            prev_fg,
            born: Instant::now(),
            tracking: false,
            motion,
        };
        unsafe {
            let _ = SetWindowPos(hwnd, HWND_TOPMOST, win_x, win_y, pw as i32, ph as i32, SWP_NOACTIVATE);
        }
        alert.render();
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOW);
            crate::shell::focus_window(hwnd);
            let _ = SetFocus(hwnd);
        }
        Some(alert)
    }

    pub fn animating(&self) -> bool {
        self.motion && self.born.elapsed().as_secs_f32() * 1000.0 < IN_MS + 25.0
    }

    pub fn anim_tick(&mut self) {
        self.render();
    }

    fn hit_btn(&self, x_px: i32, y_px: i32) -> Option<usize> {
        let (x, y) = (x_px as f32 / self.dpi, y_px as f32 / self.dpi);
        let start = if self.req.cancel_label.is_some() { 0 } else { 1 };
        for i in start..2 {
            let (bx, by, bw, bh) = self.btn_rects[i];
            if x >= bx && x < bx + bw && y >= by && y < by + bh {
                return Some(i);
            }
        }
        None
    }

    fn inside_card(&self, x_px: i32, y_px: i32) -> bool {
        let (x, y) = (x_px as f32 / self.dpi, y_px as f32 / self.dpi);
        x >= MARGIN && x <= MARGIN + CARD_W && y >= MARGIN && y <= MARGIN + self.card_h
    }

    pub fn handle(&mut self, ev: AlertEv) -> AlertOutcome {
        match ev {
            AlertEv::Move(x, y) => {
                if !self.tracking {
                    let mut t = TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: self.hwnd,
                        dwHoverTime: 0,
                    };
                    unsafe {
                        let _ = TrackMouseEvent(&mut t);
                    }
                    self.tracking = true;
                }
                let next = self.hit_btn(x, y);
                if next != self.hover {
                    self.hover = next;
                    self.render();
                }
                AlertOutcome::KeepOpen
            }
            AlertEv::Leave => {
                self.tracking = false;
                if self.hover.take().is_some() {
                    self.render();
                }
                AlertOutcome::KeepOpen
            }
            AlertEv::Down(x, y) => {
                if !self.inside_card(x, y) {
                    return AlertOutcome::Cancel;
                }
                self.pressed = self.hit_btn(x, y);
                if let Some(i) = self.pressed {
                    self.focused = i;
                    unsafe {
                        SetCapture(self.hwnd);
                    }
                    self.render();
                }
                AlertOutcome::KeepOpen
            }
            AlertEv::Up(x, y) => {
                unsafe {
                    let _ = ReleaseCapture();
                }
                let Some(down) = self.pressed.take() else {
                    return AlertOutcome::KeepOpen;
                };
                self.render();
                if self.hit_btn(x, y) == Some(down) {
                    return if down == 1 { AlertOutcome::Confirm } else { AlertOutcome::Cancel };
                }
                AlertOutcome::KeepOpen
            }
            AlertEv::Key(vk) => {
                let dual = self.req.cancel_label.is_some();
                match step_key(vk, dual, &mut self.focused) {
                    KeyStep::Redraw => {
                        self.kb_nav = true;
                        self.render();
                        AlertOutcome::KeepOpen
                    }
                    KeyStep::Cancel => AlertOutcome::Cancel,
                    KeyStep::Confirm => AlertOutcome::Confirm,
                    KeyStep::None => AlertOutcome::KeepOpen,
                }
            }
            AlertEv::Deactivated => AlertOutcome::Cancel,
        }
    }

    pub fn close(mut self, execute: bool) {
        ACTIVE_CARD_SCREEN.with(|c| c.set(None));
        self.gpu.release_transient();
        let on_confirm = if execute { self.req.on_confirm.take() } else { None };
        let prev = self.prev_fg;
        let hwnd = self.hwnd;
        self.hwnd = HWND::default();
        unsafe {
            if !hwnd.0.is_null() {
                let _ = DestroyWindow(hwnd);
            }
        }
        drop(self);
        let _ = crate::win_takeover::trim_self_working_set();
        if !execute && !prev.0.is_null() {
            unsafe {
                if IsWindow(prev).as_bool() && IsWindowVisible(prev).as_bool() && !IsIconic(prev).as_bool() {
                    let _ = SetForegroundWindow(prev);
                }
            }
        }
        if let Some(cb) = on_confirm {
            cb();
        }
    }

    fn sync_gpu_gen(&mut self) {
        let gen = self.gpu.generation();
        if gen != self.last_gpu_gen {
            let _ = self.gpu.upload_backdrop(1, &self.under);
            let _ = self.gpu.blur_backdrop(8.5 * self.dpi, true);
            self.labels = build_labels(&mut self.gpu, &self.req, &self.body_lines, self.dpi, self.light);
            self.last_gpu_gen = gen;
        }
    }

    fn build_draw_list(&mut self) {
        build_alert_draw_list(
            &mut self.dl,
            self.dpi,
            self.card_h,
            self.light,
            self.req.icon,
            self.req.tone,
            self.req.cancel_label.is_some(),
            self.btn_rects,
            self.hover,
            self.pressed,
            self.kb_nav,
            self.focused,
            &self.labels,
        );
    }

    fn render(&mut self) {
        self.sync_gpu_gen();
        self.build_draw_list();
        let t = if self.motion {
            (self.born.elapsed().as_secs_f32() * 1000.0 / IN_MS).min(1.0)
        } else {
            1.0
        };
        let (pw, ph) = self.size_px;
        let opts = if t >= 1.0 {
            FrameOpts::default()
        } else {
            let e = gfx::reveal(t);
            FrameOpts {
                anchor: [pw as f32 * 0.5, ph as f32 * 0.5],
                scale: 0.94 + 0.06 * e,
                opacity: e,
                ..Default::default()
            }
        };
        let _ = self.gpu.render(&mut self.dl, opts);
        if self.gpu.generation() != self.last_gpu_gen {
            self.sync_gpu_gen();
            self.build_draw_list();
            let _ = self.gpu.render(&mut self.dl, opts);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn build_alert_draw_list(
    dl: &mut GpuDrawList,
    s: f32,
    card_h: f32,
    light: bool,
    icon: AlertIcon,
    tone: AlertTone,
    has_cancel: bool,
    btn_rects: [(f32, f32, f32, f32); 2],
    hover: Option<usize>,
    pressed: Option<usize>,
    kb_nav: bool,
    focused: usize,
    labels: &CachedLabels,
) {
    let (gx, gy, gw, gh, r) = (MARGIN * s, MARGIN * s, CARD_W * s, card_h * s, CARD_R * s);
    let band = (gw.min(gh) * 0.14).clamp(7.0 * s, 11.5 * s);

    dl.clear();
    dl.push_plate(PlateSpec {
        rect: [gx, gy, gw, gh],
        radius: r,
        dpi: s,
        style: if light { PlateStyle::ClearLight } else { PlateStyle::ClearDark },
        bevel_band: band,
        shadow_alpha: if light { 0.21 } else { 0.50 },
        shadow_radius: 15.0 * s,
        shadow_drop: 7.0 * s,
        rim_alpha: 1.0,
        ..Default::default()
    });

    let cx = (MARGIN + CARD_W * 0.5) * s;

    // 1. Centered translucent circular icon badge
    let badge_cy = (MARGIN + 20.0 + 23.0) * s;
    let badge_r = 23.0 * s;
    let badge_fill = match icon {
        AlertIcon::Lock => rgba(10, 132, 255, if light { 34 } else { 76 }),
        AlertIcon::Power | AlertIcon::Quit | AlertIcon::Trash => rgba(255, 59, 48, if light { 32 } else { 72 }),
        AlertIcon::Warning => rgba(255, 159, 10, if light { 36 } else { 72 }),
    };
    let badge_rim = if light { rgba(15, 23, 42, 24) } else { rgba(255, 255, 255, 48) };
    dl.push_rrect_outlined(
        cx - badge_r,
        badge_cy - badge_r,
        badge_r * 2.0,
        badge_r * 2.0,
        badge_r,
        badge_fill,
        0.9,
        badge_rim,
    );
    if let Some(ic) = labels.icon {
        dl.push_textured_quad(ic.key, cx - ic.w * 0.5, badge_cy - ic.h * 0.5, ic.w, ic.h, [1.0; 4], 0.0);
    }

    // 2. Centered bold title
    let title_y = (MARGIN + 20.0 + 46.0 + 14.0) * s;
    if let Some(t) = labels.title {
        dl.push_dwrite_gray_text(t.key, (cx - t.w * 0.5).round(), title_y.round(), t.w, t.h, t.rgba);
    }

    // 3. Centered wrapped body
    let body_top = title_y + 26.0 * s;
    for (idx, line_tex) in labels.body.iter().enumerate() {
        if let Some(t) = line_tex {
            let tx = (cx - t.w * 0.5).round();
            let ty = (body_top + idx as f32 * 18.0 * s).round();
            dl.push_dwrite_gray_text(t.key, tx, ty, t.w, t.h, [t.rgba[0], t.rgba[1], t.rgba[2], 0.94]);
        }
    }

    // 4. Pill action buttons (Cancel + Confirm)
    if has_cancel {
        let (bx, by, bw, bh) = btn_rects[0];
        let (bx, by, bw, bh) = (bx * s, by * s, bw * s, bh * s);
        let hot = hover == Some(0);
        let down = pressed == Some(0);
        let fill = match (light, down, hot) {
            (true, true, _) => rgba(15, 23, 42, 42),
            (true, false, true) => rgba(15, 23, 42, 26),
            (true, false, false) => rgba(15, 23, 42, 16),
            (false, true, _) => rgba(255, 255, 255, 64),
            (false, false, true) => rgba(255, 255, 255, 44),
            (false, false, false) => rgba(255, 255, 255, 28),
        };
        let rim = if light { rgba(15, 23, 42, 34) } else { rgba(255, 255, 255, 58) };
        dl.push_rrect_outlined(bx, by, bw, bh, bh * 0.5, fill, 0.9, rim);
        if kb_nav && focused == 0 {
            let ring = rgba(10, 132, 255, if light { 155 } else { 190 });
            dl.push_outline(bx - 2.5 * s, by - 2.5 * s, bw + 5.0 * s, bh + 5.0 * s, bh * 0.5 + 2.5 * s, 1.7 * s, ring);
        }
        if let Some(t) = labels.cancel {
            dl.push_dwrite_gray_text(
                t.key,
                (bx + bw * 0.5 - t.w * 0.5).round(),
                (by + bh * 0.5 - t.h * 0.5).round(),
                t.w,
                t.h,
                t.rgba,
            );
        }
    }

    let (bx, by, bw, bh) = btn_rects[1];
    let (bx, by, bw, bh) = (bx * s, by * s, bw * s, bh * s);
    let hot = hover == Some(1);
    let down = pressed == Some(1);
    let (top_c, bot_c) = match (tone, down, hot) {
        (AlertTone::Primary, true, _) => (rgba(0, 102, 224, 245), rgba(0, 86, 200, 245)),
        (AlertTone::Primary, false, true) => (rgba(28, 148, 255, 250), rgba(8, 122, 248, 250)),
        (AlertTone::Primary, false, false) => (rgba(16, 138, 255, 242), rgba(0, 114, 242, 242)),
        (AlertTone::Destructive, true, _) => (rgba(214, 42, 34, 245), rgba(190, 32, 26, 245)),
        (AlertTone::Destructive, false, true) => (rgba(255, 82, 72, 250), rgba(236, 52, 44, 250)),
        (AlertTone::Destructive, false, false) => (rgba(255, 68, 58, 242), rgba(228, 46, 38, 242)),
    };
    dl.push_gradient_rrect(bx, by, bw, bh, bh * 0.5, [bx, by], [bx, by + bh], top_c, bot_c);
    dl.push_outline(bx + 0.5 * s, by + 0.5 * s, bw - s, bh - s, bh * 0.5 - 0.5 * s, 0.85, rgba(255, 255, 255, 84));
    if kb_nav && focused == 1 && has_cancel {
        let ring = match tone {
            AlertTone::Primary => rgba(10, 132, 255, 190),
            AlertTone::Destructive => rgba(255, 69, 58, 190),
        };
        dl.push_outline(bx - 2.5 * s, by - 2.5 * s, bw + 5.0 * s, bh + 5.0 * s, bh * 0.5 + 2.5 * s, 1.7 * s, ring);
    }
    if let Some(t) = labels.confirm {
        dl.push_dwrite_gray_text(
            t.key,
            (bx + bw * 0.5 - t.w * 0.5).round(),
            (by + bh * 0.5 - t.h * 0.5).round(),
            t.w,
            t.h,
            t.rgba,
        );
    }
}

fn draw_alert_icon(pm: &mut PixmapMut, cx: f32, cy: f32, icon: AlertIcon, color: Color, s: f32) {
    let tf = Transform::from_scale(s, s).post_translate(cx * s, cy * s);
    let mut paint = Paint::default();
    paint.set_color(color);
    paint.anti_alias = true;
    let stroke = |w: f32| Stroke { width: w, line_cap: LineCap::Round, ..Default::default() };

    match icon {
        AlertIcon::Lock => {
            let mut hook = PathBuilder::new();
            hook.move_to(-4.5, -1.0);
            hook.line_to(-4.5, -4.6);
            hook.cubic_to(-4.5, -10.8, 4.5, -10.8, 4.5, -4.6);
            hook.line_to(4.5, -1.0);
            if let Some(p) = hook.finish() {
                pm.stroke_path(&p, &paint, &stroke(2.0), tf, None);
            }
            if let Some(body) = gfx::rrect(-7.2, -1.4, 14.4, 11.2, 2.8) {
                pm.stroke_path(&body, &paint, &stroke(2.0), tf, None);
            }
            if let Some(key) = gfx::rrect(-1.2, 2.0, 2.4, 4.4, 1.2) {
                pm.fill_path(&key, &paint, FillRule::Winding, tf, None);
            }
        }
        AlertIcon::Power => {
            let mut stem = PathBuilder::new();
            stem.move_to(0.0, -9.5);
            stem.line_to(0.0, -1.0);
            if let Some(p) = stem.finish() {
                pm.stroke_path(&p, &paint, &stroke(2.2), tf, None);
            }
            let mut arc = PathBuilder::new();
            let rad = 7.8f32;
            for i in 0..=24 {
                let a = -0.95 + (2.0 * std::f32::consts::PI - 1.24) * (i as f32 / 24.0);
                let (px, py) = (rad * a.cos(), rad * a.sin() + 1.0);
                if i == 0 { arc.move_to(px, py); } else { arc.line_to(px, py); }
            }
            if let Some(p) = arc.finish() {
                pm.stroke_path(&p, &paint, &stroke(2.1), tf, None);
            }
        }
        AlertIcon::Quit => {
            if let Some(ring) = gfx::rrect(-8.8, -8.8, 17.6, 17.6, 8.8) {
                pm.stroke_path(&ring, &paint, &stroke(1.9), tf, None);
            }
            let mut x = PathBuilder::new();
            x.move_to(-3.8, -3.8);
            x.line_to(3.8, 3.8);
            x.move_to(3.8, -3.8);
            x.line_to(-3.8, 3.8);
            if let Some(p) = x.finish() {
                pm.stroke_path(&p, &paint, &stroke(2.1), tf, None);
            }
        }
        AlertIcon::Warning => {
            let mut tri = PathBuilder::new();
            tri.move_to(0.0, -9.5);
            tri.line_to(9.5, 7.8);
            tri.line_to(-9.5, 7.8);
            tri.close();
            if let Some(p) = tri.finish() {
                pm.stroke_path(&p, &paint, &stroke(1.95), tf, None);
            }
            if let Some(bar) = gfx::rrect(-1.1, -3.8, 2.2, 6.2, 1.1) {
                pm.fill_path(&bar, &paint, FillRule::Winding, tf, None);
            }
            if let Some(dot) = gfx::rrect(-1.25, 4.0, 2.5, 2.5, 1.25) {
                pm.fill_path(&dot, &paint, FillRule::Winding, tf, None);
            }
        }
        AlertIcon::Trash => {
            let mut lid = PathBuilder::new();
            lid.move_to(-8.0, -5.0);
            lid.line_to(8.0, -5.0);
            lid.move_to(-3.2, -5.0);
            lid.line_to(-2.4, -8.2);
            lid.line_to(2.4, -8.2);
            lid.line_to(3.2, -5.0);
            if let Some(p) = lid.finish() {
                pm.stroke_path(&p, &paint, &stroke(1.85), tf, None);
            }
            if let Some(bin) = gfx::rrect(-6.0, -4.8, 12.0, 13.6, 2.2) {
                pm.stroke_path(&bin, &paint, &stroke(1.85), tf, None);
            }
            for dx in [-2.2f32, 2.2] {
                let mut l = PathBuilder::new();
                l.move_to(dx, -1.6);
                l.line_to(dx, 5.4);
                if let Some(p) = l.finish() {
                    pm.stroke_path(&p, &paint, &stroke(1.6), tf, None);
                }
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeyStep {
    None,
    Redraw,
    Cancel,
    Confirm,
}

fn step_key(vk: u32, dual: bool, focused: &mut usize) -> KeyStep {
    match vk {
        0x1B => KeyStep::Cancel,                                // Esc
        0x0D | 0x20 => {                                        // Enter / Space
            if !dual || *focused == 1 {
                KeyStep::Confirm
            } else {
                KeyStep::Cancel
            }
        }
        0x09 if dual => {                                       // Tab
            *focused = 1 - *focused;
            KeyStep::Redraw
        }
        0x25 if dual && *focused != 0 => {                      // Left
            *focused = 0;
            KeyStep::Redraw
        }
        0x27 if dual && *focused != 1 => {                      // Right
            *focused = 1;
            KeyStep::Redraw
        }
        _ => KeyStep::None,
    }
}

/// Render a representative Alert Liquid Glass card offscreen via D3D11 readback for `--verify-surfaces`.
pub fn render_offscreen_sample(out_dir: &Path) -> Result<SurfaceTelemetry, String> {
    let s = 1.5f32;
    let req = AlertReq {
        icon: AlertIcon::Lock,
        title: crate::i18n::t("Lock Screen").into(),
        body: crate::i18n::t("Lock this PC now?").into(),
        confirm_label: crate::i18n::t("Lock").into(),
        cancel_label: Some(crate::i18n::t("Cancel").into()),
        tone: AlertTone::Primary,
        default_confirm: false,
        on_confirm: None,
    };
    let card_h = 186.0f32;
    let pw = ((CARD_W + 2.0 * MARGIN) * s).ceil() as u32;
    let ph = ((card_h + 2.0 * MARGIN) * s).ceil() as u32;
    let mut gpu = GpuSurface::new_offscreen("Alert", pw, ph)
        .map_err(|e| format!("Alert offscreen init: {e}"))?;
    let mut under = Pixmap::new(pw, ph).ok_or("Alert offscreen pixmap")?;
    under.fill(Color::from_rgba8(52, 64, 88, 255));
    let _ = gpu.upload_backdrop(1, &under);
    let _ = gpu.blur_backdrop(8.5 * s, true);
    let labels = build_labels(&mut gpu, &req, &[req.body.clone()], s, false);
    let btn_y = MARGIN + card_h - 20.0 - BTN_H;
    let bw = (CARD_W - 40.0 - BTN_GAP) * 0.5;
    let btn_rects = [
        (MARGIN + 20.0, btn_y, bw, BTN_H),
        (MARGIN + 20.0 + bw + BTN_GAP, btn_y, bw, BTN_H),
    ];
    let mut dl = GpuDrawList::new();
    build_alert_draw_list(
        &mut dl,
        s,
        card_h,
        false,
        req.icon,
        req.tone,
        true,
        btn_rects,
        Some(1),
        None,
        false,
        0,
        &labels,
    );
    let pm = gpu
        .render_offscreen(&mut dl, FrameOpts::default(), pw, ph)
        .map_err(|e| format!("Alert offscreen render: {e}"))?;
    if !GpuSurface::write_png(&pm, &out_dir.join("Alert.png")) {
        return Err("Alert write_png failed".into());
    }
    gpu_ui::snapshot_telemetry()
        .into_iter()
        .find(|t| t.name == "Alert")
        .ok_or_else(|| "Alert telemetry missing".into())
}

/// Render `frames` offscreen Alert reveal-zoom frames for `--bench` (with 2 warmup frames + split timing).
pub fn bench_offscreen_frames(frames: usize) -> Result<(Vec<f64>, f64), String> {
    let s = 1.5f32;
    let req = AlertReq {
        icon: AlertIcon::Lock,
        title: crate::i18n::t("Lock Screen").into(),
        body: crate::i18n::t("Lock this PC now?").into(),
        confirm_label: crate::i18n::t("Lock").into(),
        cancel_label: Some(crate::i18n::t("Cancel").into()),
        tone: AlertTone::Primary,
        default_confirm: false,
        on_confirm: None,
    };
    let card_h = 186.0f32;
    let pw = ((CARD_W + 2.0 * MARGIN) * s).ceil() as u32;
    let ph = ((card_h + 2.0 * MARGIN) * s).ceil() as u32;
    let mut gpu = GpuSurface::new_offscreen("Alert", pw, ph)
        .map_err(|e| format!("Alert bench init: {e}"))?;
    let mut under = Pixmap::new(pw, ph).ok_or("Alert bench pixmap")?;
    under.fill(Color::from_rgba8(52, 64, 88, 255));
    let _ = gpu.upload_backdrop(1, &under);
    let _ = gpu.blur_backdrop(8.5 * s, true);
    let labels = build_labels(&mut gpu, &req, &[req.body.clone()], s, false);
    let btn_y = MARGIN + card_h - 20.0 - BTN_H;
    let bw = (CARD_W - 40.0 - BTN_GAP) * 0.5;
    let btn_rects = [
        (MARGIN + 20.0, btn_y, bw, BTN_H),
        (MARGIN + 20.0 + bw + BTN_GAP, btn_y, bw, BTN_H),
    ];
    let mut dl = GpuDrawList::new();
    build_alert_draw_list(
        &mut dl,
        s,
        card_h,
        false,
        req.icon,
        req.tone,
        true,
        btn_rects,
        None,
        None,
        false,
        0,
        &labels,
    );
    for _ in 0..2 {
        let _ = gpu
            .render_offscreen_timed(&mut dl, FrameOpts::default(), pw, ph)
            .map_err(|err| format!("Alert bench warmup: {err}"))?;
    }
    let mut times = Vec::with_capacity(frames);
    let mut rb_sum = 0.0f64;
    for i in 0..frames {
        let e = gfx::reveal((i as f32 / frames.max(1) as f32).clamp(0.0, 1.0));
        let opts = FrameOpts {
            anchor: [pw as f32 * 0.5, ph as f32 * 0.5],
            scale: 0.94 + 0.06 * e,
            opacity: e,
            ..Default::default()
        };
        let (_, submit_ms, readback_ms) = gpu
            .render_offscreen_timed(&mut dl, opts, pw, ph)
            .map_err(|err| format!("Alert bench frame: {err}"))?;
        times.push(submit_ms);
        rb_sum += readback_ms;
    }
    Ok((times, rb_sum / frames.max(1) as f64))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alert_glass_base_is_premultiplied_in_light_and_dark() {
        let mut gpu = GpuSurface::new_offscreen("AlertGlassTest", 540, 360).unwrap();
        let s = 1.5f32;
        for (idx, (light, bg_col)) in [(true, Color::WHITE), (false, Color::from_rgba8(32, 36, 48, 255))].into_iter().enumerate() {
            let mut under = Pixmap::new(540, 360).unwrap();
            under.fill(bg_col);
            gpu.upload_backdrop(idx as u64 + 1, &under);
            gpu.blur_backdrop(8.0 * s, true);
            let mut dl = GpuDrawList::new();
            dl.push_plate(PlateSpec {
                rect: [MARGIN * s, MARGIN * s, CARD_W * s, 184.0 * s],
                radius: CARD_R * s,
                dpi: s,
                style: if light { PlateStyle::ClearLight } else { PlateStyle::ClearDark },
                bevel_band: (CARD_W.min(184.0) * s * 0.14).clamp(7.0 * s, 11.5 * s),
                shadow_alpha: if light { 54.0 / 255.0 } else { 128.0 / 255.0 },
                shadow_radius: 15.0 * s,
                shadow_drop: 7.0 * s,
                rim_alpha: 1.0,
                alpha: 1.0,
                ..Default::default()
            });
            let pm = gpu
                .render_offscreen(&mut dl, FrameOpts { bd_xform: [0.0, 0.0, 1.0 / 540.0, 1.0 / 360.0], ..Default::default() }, 540, 360)
                .unwrap();
            assert!(pm.data().chunks_exact(4).all(|c| c[..3].iter().all(|&v| v <= c[3])));
        }
    }

    #[test]
    fn alert_keyboard_navigation_respects_safe_default_focus() {
        let mut focus = 0usize; // default on Cancel (like MB_DEFBUTTON2)
        assert_eq!(step_key(0x0D, true, &mut focus), KeyStep::Cancel);
        assert_eq!(step_key(0x09, true, &mut focus), KeyStep::Redraw);
        assert_eq!(focus, 1);
        assert_eq!(step_key(0x0D, true, &mut focus), KeyStep::Confirm);
        assert_eq!(step_key(0x25, true, &mut focus), KeyStep::Redraw);
        assert_eq!(focus, 0);
        assert_eq!(step_key(0x1B, true, &mut focus), KeyStep::Cancel);

        // Single-button warning always confirms on Enter
        let mut single_focus = 1usize;
        assert_eq!(step_key(0x0D, false, &mut single_focus), KeyStep::Confirm);
        assert_eq!(step_key(0x09, false, &mut single_focus), KeyStep::None);
    }

    #[test]
    fn alert_offscreen_gpu_render_succeeds() {
        let dir = std::env::temp_dir().join(format!("macdock_alert_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let tele = render_offscreen_sample(&dir).expect("alert render_offscreen_sample");
        assert_eq!(tele.backend, "d3d11_dcomp");
        assert!(tele.frames_presented >= 1);
        assert!(dir.join("Alert.png").is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
