//! Pure-Rust Apple macOS 26 Tahoe Clear Liquid Glass Alert Modal.
//!
//! Replaces all legacy Win32 `MessageBoxW` dialogs across MacDock with a non-blocking,
//! adaptive light/dark Clear Liquid Glass sheet that drops 100% of its pixel buffers on close
//! (0 bytes of graphics memory when idle) and works safely from any thread via `alert::post`.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{LazyLock, Mutex};
use std::time::Instant;

use tiny_skia::{
    Color, FillRule, GradientStop, LineCap, LinearGradient, Paint, PathBuilder, Pixmap, PixmapMut, PixmapPaint, Point,
    SpreadMode, Stroke, Transform,
};
use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    ReleaseCapture, SetCapture, SetFocus, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT,
};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::gfx::{self, Font, Surface};

pub const WM_ALERT_WAKE: u32 = WM_APP + 78;

const CARD_W: f32 = 304.0;
const CARD_R: f32 = 26.0;
const MARGIN: f32 = 28.0;
const BTN_H: f32 = 34.0;
const BTN_GAP: f32 = 10.0;
const IN_MS: f32 = 155.0;

const WM_MOUSELEAVE: u32 = 0x02A3;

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
static PENDING: LazyLock<Mutex<VecDeque<AlertReq>>> = LazyLock::new(|| Mutex::new(VecDeque::new()));

pub fn init_main_thread() {
    MAIN_TID.store(unsafe { GetCurrentThreadId() }, Ordering::Relaxed);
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
        unsafe {
            let _ = PostThreadMessageW(main_tid, WM_ALERT_WAKE, WPARAM(0), LPARAM(0));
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

/// Premultiplied BGRA helper (`tiny_skia` stores BGRA bytes in this Windows DIB codebase).
#[inline]
fn bgra(r: u8, g: u8, b: u8, a: u8) -> Color {
    Color::from_rgba8(b, g, r, a)
}

fn fill_rrect(pm: &mut PixmapMut, x: f32, y: f32, w: f32, h: f32, r: f32, c: Color, tf: Transform) {
    if let Some(p) = gfx::rrect(x, y, w, h, r) {
        let mut paint = Paint::default();
        paint.set_color(c);
        paint.anti_alias = true;
        pm.fill_path(&p, &paint, FillRule::Winding, tf, None);
    }
}

fn stroke_rrect(pm: &mut PixmapMut, x: f32, y: f32, w: f32, h: f32, r: f32, width: f32, c: Color, tf: Transform) {
    if let Some(p) = gfx::rrect(x, y, w, h, r) {
        let mut paint = Paint::default();
        paint.set_color(c);
        paint.anti_alias = true;
        pm.stroke_path(&p, &paint, &Stroke { width, ..Default::default() }, tf, None);
    }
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
            if gfx::measure(&next, font).0 <= max_px {
                cur = next;
                continue;
            }
            if !cur.is_empty() {
                lines.push(std::mem::take(&mut cur));
            }
            for ch in word.chars() {
                let prev = cur.len();
                cur.push(ch);
                if prev > 0 && gfx::measure(&cur, font).0 > max_px {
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

fn build_glass_base(under: &Pixmap, pw: u32, ph: u32, card_w: f32, card_h: f32, s: f32, light: bool) -> Option<Pixmap> {
    let mut pm = Pixmap::new(pw, ph)?;
    let (gx, gy, gw, gh, r) = (MARGIN * s, MARGIN * s, card_w * s, card_h * s, CARD_R * s);
    let sh_col = if light { (15, 23, 42, 54) } else { (0, 0, 0, 128) };
    if let Some((sh, sx, sy)) = gfx::rrect_shadow(gx, gy + 7.0 * s, gw, gh, r, 15.0 * s, sh_col) {
        gfx::blit_over(&mut pm.as_mut(), &sh, sx.round() as i32, sy.round() as i32);
    }
    let band = (gw.min(gh) * 0.14).clamp(7.0 * s, 11.5 * s);
    let (g, lx, ly) = gfx::clear_glass(under, gx, gy, gw, gh, r, band, s, light)?;
    gfx::blit_over(&mut pm.as_mut(), &g, lx, ly);
    gfx::clear_glass_edge(
        &mut pm.as_mut(),
        Transform::from_scale(s, s),
        (MARGIN, MARGIN, card_w, card_h),
        CARD_R,
        s,
        light,
    );
    Some(pm)
}

unsafe extern "system" fn alert_wndproc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let pt = || ((lp.0 & 0xFFFF) as i16 as i32, ((lp.0 >> 16) & 0xFFFF) as i16 as i32);
    match msg {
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
            WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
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

pub struct Alert {
    pub hwnd: HWND,
    req: AlertReq,
    dpi: f32,
    pos: (i32, i32),
    card_h: f32,
    light: bool,
    glass_base: Pixmap,
    surface: Surface,
    body_lines: Vec<String>,
    /// Button DIP rectangles inside the window: index 0 = cancel (if dual), index 1 = confirm.
    btn_rects: [(f32, f32, f32, f32); 2],
    focused: usize, // 0 = cancel, 1 = confirm
    kb_nav: bool,
    hover: Option<usize>,
    pressed: Option<usize>,
    prev_fg: HWND,
    born: Instant,
    last_anim: Instant,
    tracking: bool,
    motion: bool,
}

impl Alert {
    pub fn open(req: AlertReq, motion: bool) -> Option<Self> {
        let (work, scale) = crate::display::cursor_work_area();
        let s = scale as f32;
        let prev_fg = unsafe { GetForegroundWindow() };

        let body_font = Font { face: gfx::ui_face(), px: (12.5 * s * 2.0).round() as i32, weight: 400 };
        let body_lines = wrap_lines(&req.body, body_font, ((CARD_W - 44.0) * s * 2.0) as i32);
        let body_line_h = 18.0f32;
        let body_block_h = if body_lines.is_empty() { 0.0 } else { body_lines.len() as f32 * body_line_h + 6.0 };

        // Top pad 20 + badge 46 + gap 14 + title 22 + gap 6 + body + gap 18 + btn 34 + bottom pad 20
        let card_h = (20.0 + 46.0 + 14.0 + 22.0 + 6.0 + body_block_h + 18.0 + BTN_H + 20.0).ceil();
        let pw = ((CARD_W + 2.0 * MARGIN) * s).ceil() as u32;
        let ph = ((card_h + 2.0 * MARGIN) * s).ceil() as u32;

        let win_x = work.left + ((work.right - work.left) - pw as i32) / 2;
        let win_y = work.top + (((work.bottom - work.top) as f32 * 0.45) as i32 - ph as i32 / 2).max(16);

        let mut under = gfx::capture_screen(win_x, win_y, pw, ph).unwrap_or_else(|| {
            let mut p = Pixmap::new(pw, ph).unwrap();
            p.fill(Color::from_rgba8(44, 44, 48, 255));
            p
        });
        gfx::blur_clamped(&mut under, 8.5 * s);
        let pad_px = (MARGIN * s).round() as i32;
        let luma = gfx::backdrop_luma(
            &under,
            pad_px,
            pad_px,
            (pw as i32 - 2 * pad_px).max(1),
            (ph as i32 - 2 * pad_px).max(1),
        );
        let light = luma > 0.54;
        let glass_base = build_glass_base(&under, pw, ph, CARD_W, card_h, s, light)?;
        drop(under); // Drop temporary capture immediately

        let surface = Surface::new(pw, ph)?;
        let hwnd = create_window()?;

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

        let focused = if req.cancel_label.is_some() && !req.default_confirm { 0 } else { 1 };
        let mut alert = Self {
            hwnd,
            req,
            dpi: s,
            pos: (win_x, win_y),
            card_h,
            light,
            glass_base,
            surface,
            body_lines,
            btn_rects,
            focused,
            kb_nav: false,
            hover: None,
            pressed: None,
            prev_fg,
            born: Instant::now(),
            last_anim: Instant::now(),
            tracking: false,
            motion,
        };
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
        if self.last_anim.elapsed() < std::time::Duration::from_millis(10) {
            return;
        }
        self.last_anim = Instant::now();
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
        let on_confirm = if execute { self.req.on_confirm.take() } else { None };
        let prev = self.prev_fg;
        let hwnd = self.hwnd;
        self.hwnd = HWND::default();
        unsafe {
            if !hwnd.0.is_null() {
                let _ = DestroyWindow(hwnd);
            }
        }
        // Release Surface & glass_base BEFORE running the callback (0 bytes idle memory)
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

    fn render(&mut self) {
        let (pw, ph) = (self.glass_base.width(), self.glass_base.height());
        let Some(mut composed) = Pixmap::new(pw, ph) else { return };
        composed.data_mut().copy_from_slice(self.glass_base.data());
        self.paint_foreground(&mut composed.as_mut());

        let t = if self.motion {
            (self.born.elapsed().as_secs_f32() * 1000.0 / IN_MS).min(1.0)
        } else {
            1.0
        };
        if t >= 1.0 {
            self.surface.bytes().copy_from_slice(composed.data());
        } else {
            let e = gfx::reveal(t);
            let z = 0.94 + 0.06 * e;
            let cx = pw as f32 * 0.5;
            let cy = ph as f32 * 0.5;
            let mut dst = self.surface.pixmap();
            dst.fill(Color::TRANSPARENT);
            let paint = PixmapPaint {
                opacity: e,
                quality: tiny_skia::FilterQuality::Bilinear,
                ..Default::default()
            };
            dst.draw_pixmap(
                0,
                0,
                composed.as_ref(),
                &paint,
                Transform::from_row(z, 0.0, 0.0, z, cx - cx * z, cy - cy * z),
                None,
            );
        }
        self.surface.present(self.hwnd, self.pos.0, self.pos.1);
    }

    fn paint_foreground(&self, pm: &mut PixmapMut) {
        let s = self.dpi;
        let tf = Transform::from_scale(s, s);
        let cx = MARGIN + CARD_W * 0.5;
        let light = self.light;

        // 1. Centered translucent circular icon badge
        let badge_cy = MARGIN + 20.0 + 23.0;
        let (badge_fill, glyph_rgb) = match self.req.icon {
            AlertIcon::Lock => (bgra(10, 132, 255, if light { 34 } else { 76 }), if light { (0, 108, 224) } else { (130, 200, 255) }),
            AlertIcon::Power | AlertIcon::Quit | AlertIcon::Trash => (
                bgra(255, 59, 48, if light { 32 } else { 72 }),
                if light { (218, 38, 30) } else { (255, 128, 120) },
            ),
            AlertIcon::Warning => (
                bgra(255, 159, 10, if light { 36 } else { 72 }),
                if light { (194, 110, 0) } else { (255, 206, 104) },
            ),
        };
        fill_rrect(pm, cx - 23.0, badge_cy - 23.0, 46.0, 46.0, 23.0, badge_fill, tf);
        let badge_rim = if light { bgra(15, 23, 42, 24) } else { bgra(255, 255, 255, 48) };
        stroke_rrect(pm, cx - 23.0, badge_cy - 23.0, 46.0, 46.0, 23.0, 0.9 / s.max(1.0), badge_rim, tf);
        draw_alert_icon(pm, cx, badge_cy, self.req.icon, bgra(glyph_rgb.0, glyph_rgb.1, glyph_rgb.2, 250), s);

        // 2. Centered bold title (2x supersampled)
        let pri_rgb = if light { (18, 23, 33) } else { (250, 252, 255) };
        let sec_rgb = if light { (56, 66, 84) } else { (220, 230, 246) };
        let title_font = Font { face: gfx::ui_face(), px: (15.5 * s * 2.0).round() as i32, weight: 700 };
        let title_y = MARGIN + 20.0 + 46.0 + 14.0;
        if let Some(img) = gfx::panel_text(&self.req.title, title_font, pri_rgb) {
            let tx = (cx * s - img.width() as f32 * 0.5).round() as i32;
            let ty = (title_y * s).round() as i32;
            pm.draw_pixmap(tx, ty, img.as_ref(), &PixmapPaint::default(), Transform::identity(), None);
        }

        // 3. Centered wrapped body
        let body_font = Font { face: gfx::ui_face(), px: (12.5 * s * 2.0).round() as i32, weight: 400 };
        let body_top = title_y + 26.0;
        for (idx, line) in self.body_lines.iter().enumerate() {
            if let Some(img) = gfx::panel_text(line, body_font, sec_rgb) {
                let tx = (cx * s - img.width() as f32 * 0.5).round() as i32;
                let ty = ((body_top + idx as f32 * 18.0) * s).round() as i32;
                pm.draw_pixmap(tx, ty, img.as_ref(), &PixmapPaint { opacity: 0.94, ..Default::default() }, Transform::identity(), None);
            }
        }

        // 4. Pill action buttons (Cancel + Confirm)
        let btn_font = Font { face: gfx::ui_face(), px: (13.0 * s * 2.0).round() as i32, weight: 600 };
        if let Some(cancel_label) = &self.req.cancel_label {
            let (bx, by, bw, bh) = self.btn_rects[0];
            let hot = self.hover == Some(0);
            let down = self.pressed == Some(0);
            let fill = match (light, down, hot) {
                (true, true, _) => bgra(15, 23, 42, 42),
                (true, false, true) => bgra(15, 23, 42, 26),
                (true, false, false) => bgra(15, 23, 42, 16),
                (false, true, _) => bgra(255, 255, 255, 64),
                (false, false, true) => bgra(255, 255, 255, 44),
                (false, false, false) => bgra(255, 255, 255, 28),
            };
            fill_rrect(pm, bx, by, bw, bh, bh * 0.5, fill, tf);
            let rim = if light { bgra(15, 23, 42, 34) } else { bgra(255, 255, 255, 58) };
            stroke_rrect(pm, bx, by, bw, bh, bh * 0.5, 0.9 / s.max(1.0), rim, tf);
            if self.kb_nav && self.focused == 0 {
                let ring = bgra(10, 132, 255, if light { 155 } else { 190 });
                stroke_rrect(pm, bx - 2.5, by - 2.5, bw + 5.0, bh + 5.0, bh * 0.5 + 2.5, 1.7, ring, tf);
            }
            if let Some(img) = gfx::panel_text(cancel_label, btn_font, pri_rgb) {
                let tx = ((bx + bw * 0.5) * s - img.width() as f32 * 0.5).round() as i32;
                let ty = ((by + bh * 0.5) * s - img.height() as f32 * 0.5).round() as i32;
                pm.draw_pixmap(tx, ty, img.as_ref(), &PixmapPaint::default(), Transform::identity(), None);
            }
        }

        // Primary / Destructive confirm pill
        let (bx, by, bw, bh) = self.btn_rects[1];
        let hot = self.hover == Some(1);
        let down = self.pressed == Some(1);
        let (top_c, bot_c) = match (self.req.tone, down, hot) {
            (AlertTone::Primary, true, _) => (bgra(0, 102, 224, 245), bgra(0, 86, 200, 245)),
            (AlertTone::Primary, false, true) => (bgra(28, 148, 255, 250), bgra(8, 122, 248, 250)),
            (AlertTone::Primary, false, false) => (bgra(16, 138, 255, 242), bgra(0, 114, 242, 242)),
            (AlertTone::Destructive, true, _) => (bgra(214, 42, 34, 245), bgra(190, 32, 26, 245)),
            (AlertTone::Destructive, false, true) => (bgra(255, 82, 72, 250), bgra(236, 52, 44, 250)),
            (AlertTone::Destructive, false, false) => (bgra(255, 68, 58, 242), bgra(228, 46, 38, 242)),
        };
        if let Some(path) = gfx::rrect(bx, by, bw, bh, bh * 0.5) {
            if let Some(shader) = LinearGradient::new(
                Point::from_xy(bx, by),
                Point::from_xy(bx, by + bh),
                vec![GradientStop::new(0.0, top_c), GradientStop::new(1.0, bot_c)],
                SpreadMode::Pad,
                Transform::identity(),
            ) {
                pm.fill_path(&path, &Paint { shader, anti_alias: true, ..Default::default() }, FillRule::Winding, tf, None);
            }
        }
        stroke_rrect(pm, bx + 0.5, by + 0.5, bw - 1.0, bh - 1.0, bh * 0.5 - 0.5, 0.85 / s.max(1.0), bgra(255, 255, 255, 84), tf);
        if self.kb_nav && self.focused == 1 && self.req.cancel_label.is_some() {
            let ring = match self.req.tone {
                AlertTone::Primary => bgra(10, 132, 255, 190),
                AlertTone::Destructive => bgra(255, 69, 58, 190),
            };
            stroke_rrect(pm, bx - 2.5, by - 2.5, bw + 5.0, bh + 5.0, bh * 0.5 + 2.5, 1.7, ring, tf);
        }
        if let Some(img) = gfx::panel_text(&self.req.confirm_label, btn_font, (255, 255, 255)) {
            let tx = ((bx + bw * 0.5) * s - img.width() as f32 * 0.5).round() as i32;
            let ty = ((by + bh * 0.5) * s - img.height() as f32 * 0.5).round() as i32;
            pm.draw_pixmap(tx, ty, img.as_ref(), &PixmapPaint::default(), Transform::identity(), None);
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alert_glass_base_is_premultiplied_in_light_and_dark() {
        for (light, bg_col) in [(true, Color::WHITE), (false, Color::from_rgba8(32, 36, 48, 255))] {
            let mut under = Pixmap::new(540, 360).unwrap();
            under.fill(bg_col);
            let pm = build_glass_base(&under, 540, 360, CARD_W, 184.0, 1.5, light).unwrap();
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
}
