//! Pure-GPU Genie minimize & restore animation driven by Direct3D 11 + DirectComposition (`genie_gpu.rs`).
//!
//! Zero CPU software rasterizer and zero disk snapshot cache: snapshots live in a small in-memory LRU
//! cache, upload once to a mipmapped GPU texture, and deform along a smooth 48-row cubic-Bezier S-curve
//! funnel with velocity-preserving mid-flight reversal.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tiny_skia::{IntSize, Pixmap};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_EXTENDED_FRAME_BOUNDS};
use windows::Win32::Storage::Xps::{PrintWindow, PRINT_WINDOW_FLAGS};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::anim;
use crate::genie_gpu::{Gpu, Look};
use crate::gfx::{self, Surface};
use crate::shell;

pub const ROWS: usize = 48;
const MAX_CACHE: usize = 8;

/// Window bounds in screen pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct R {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl R {
    fn from_rect(r: RECT) -> Self {
        Self {
            x: r.left as f64,
            y: r.top as f64,
            w: (r.right - r.left).max(0) as f64,
            h: (r.bottom - r.top).max(0) as f64,
        }
    }

    fn union(self, other: Self) -> Self {
        let l = self.x.min(other.x);
        let t = self.y.min(other.y);
        let r = (self.x + self.w).max(other.x + other.w);
        let b = (self.y + self.h).max(other.y + other.h);
        Self { x: l, y: t, w: (r - l).max(1.0), h: (b - t).max(1.0) }
    }

    fn grow(self, m: f64) -> Self {
        Self { x: self.x - m, y: self.y - m, w: self.w + m * 2.0, h: self.h + m * 2.0 }
    }
}

/// Direction the genie funnel pours toward the dock icon.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pour {
    Down,
    Left,
    Right,
}

impl Pour {
    fn vertical(self) -> bool {
        !matches!(self, Self::Down)
    }
}

#[derive(Clone, Copy, Debug)]
pub enum GenieEv {
    Display,
}

// ------------------------------------------------------------------ hidden window tracking & shell helpers

static HIDDEN: std::sync::LazyLock<Mutex<HashSet<isize>>> = std::sync::LazyLock::new(Default::default);
static SYSTEM_ANIM: std::sync::LazyLock<Mutex<Option<i32>>> = std::sync::LazyLock::new(Default::default);

pub fn remember_hidden(wins: &[HWND]) {
    if let Ok(mut s) = HIDDEN.lock() {
        for &h in wins {
            s.insert(h.0 as isize);
        }
    }
}

pub fn take_hidden(wins: &[HWND]) -> Vec<HWND> {
    let Ok(mut s) = HIDDEN.lock() else { return Vec::new() };
    wins.iter().copied().filter(|h| s.remove(&(h.0 as isize))).collect()
}

pub fn minimize_all(wins: &[HWND]) {
    for &h in wins {
        unsafe {
            if IsWindow(h).as_bool() && !IsIconic(h).as_bool() {
                let _ = ShowWindowAsync(h, SW_MINIMIZE);
            }
        }
    }
}

pub fn restore_all(front: HWND, minimized: &[HWND]) {
    for &h in minimized.iter().rev() {
        unsafe {
            if IsWindow(h).as_bool() && IsIconic(h).as_bool() {
                let _ = ShowWindow(h, SW_RESTORE);
            }
        }
    }
    shell::activate(front);
}

pub fn restore_async(front: HWND, minimized: Vec<HWND>) {
    let f = front.0 as isize;
    let ms: Vec<isize> = minimized.into_iter().map(|h| h.0 as isize).collect();
    std::thread::spawn(move || {
        let wins: Vec<HWND> = ms.into_iter().map(|v| HWND(v as *mut _)).collect();
        restore_all(HWND(f as *mut _), &wins);
    });
}

const SYSTEM_ANIM_BACKUP_KEY: &str = "SystemMinAnimate";

pub fn set_min_animate(on: bool) {
    unsafe {
        let mut info = ANIMATIONINFO {
            cbSize: std::mem::size_of::<ANIMATIONINFO>() as u32,
            iMinAnimate: 0,
        };
        if SystemParametersInfoW(
            SPI_GETANIMATION,
            info.cbSize,
            Some(&mut info as *mut _ as *mut _),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
        .is_ok()
        {
            if let Ok(mut saved) = SYSTEM_ANIM.lock() {
                if saved.is_none() {
                    *saved = Some(info.iMinAnimate);
                    crate::win_takeover::backup_save_once_i64(SYSTEM_ANIM_BACKUP_KEY, info.iMinAnimate as i64);
                }
            }
            let want = if on { 1 } else { 0 };
            if info.iMinAnimate != want {
                info.iMinAnimate = want;
                let _ = SystemParametersInfoW(
                    SPI_SETANIMATION,
                    info.cbSize,
                    Some(&mut info as *mut _ as *mut _),
                    SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
                );
            }
        }
    }
}

pub fn restore_system_animation() {
    let mem_orig = SYSTEM_ANIM.lock().ok().and_then(|mut s| s.take());
    let disk_orig = crate::win_takeover::backup_take_i64(SYSTEM_ANIM_BACKUP_KEY).map(|v| v as i32);
    if let Some(orig) = mem_orig.or(disk_orig) {
        unsafe {
            let mut info = ANIMATIONINFO {
                cbSize: std::mem::size_of::<ANIMATIONINFO>() as u32,
                iMinAnimate: orig,
            };
            let _ = SystemParametersInfoW(
                SPI_SETANIMATION,
                info.cbSize,
                Some(&mut info as *mut _ as *mut _),
                SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
            );
        }
    }
}

pub fn release_free_heap() -> bool {
    unsafe {
        use windows::Win32::System::Memory::{GetProcessHeap, HeapCompact};
        if let Ok(h) = GetProcessHeap() {
            HeapCompact(h, windows::Win32::System::Memory::HEAP_FLAGS(0)) > 0
        } else {
            false
        }
    }
}

// ------------------------------------------------------------------ window snapshot capture

fn window_rect(h: HWND) -> Option<R> {
    unsafe {
        let mut r = RECT::default();
        if DwmGetWindowAttribute(h, DWMWA_EXTENDED_FRAME_BOUNDS, &mut r as *mut _ as *mut _, std::mem::size_of::<RECT>() as u32).is_ok()
            && r.right > r.left
            && r.bottom > r.top
        {
            return Some(R::from_rect(r));
        }
        if GetWindowRect(h, &mut r).is_ok() && r.right > r.left && r.bottom > r.top {
            return Some(R::from_rect(r));
        }
        None
    }
}

/// Capture an opaque premultiplied BGRA snapshot of a window using PrintWindow (PW_RENDERFULLCONTENT).
pub fn window_picture(h: HWND) -> Option<Pixmap> {
    unsafe {
        if !IsWindow(h).as_bool() || IsIconic(h).as_bool() {
            return None;
        }
    }
    let wr = window_rect(h)?;
    let (w, h_px) = (wr.w.round() as u32, wr.h.round() as u32);
    if !(16..=4096).contains(&w) || !(16..=4096).contains(&h_px) {
        return None;
    }
    let mut sf = Surface::new(w, h_px)?;
    let ok = unsafe { PrintWindow(h, sf.dc(), PRINT_WINDOW_FLAGS(2 /* PW_RENDERFULLCONTENT */)).as_bool() };
    if !ok {
        return gfx::capture_screen(wr.x.round() as i32, wr.y.round() as i32, w, h_px);
    }
    let mut bytes = sf.bytes().to_vec();
    let mut non_zero = false;
    for p in bytes.chunks_exact_mut(4) {
        if p[0] | p[1] | p[2] != 0 {
            non_zero = true;
        }
        p[3] = 255;
    }
    if !non_zero {
        return gfx::capture_screen(wr.x.round() as i32, wr.y.round() as i32, w, h_px);
    }
    Pixmap::from_vec(bytes, IntSize::from_wh(w, h_px)?)
}

// ------------------------------------------------------------------ cubic-Bezier genie funnel geometry

/// Smooth S-curve genie funnel mesh: 48 rows bending cleanly from `win` into `icon`.
/// Returns `(start, end, cross)` per row (for Down: `(left, right, y)`; for Left/Right: `(top, bottom, x)`).
pub fn shape_toward(win: R, icon: R, p: f64, pour: Pour) -> [(f64, f64, f64); ROWS + 1] {
    let p = p.clamp(0.0, 1.0);
    // Two-stage macOS genie timing:
    //   0.00..0.38 = funnel walls pinch in smoothly
    //   0.18..1.00 = window glides through the funnel into the icon
    let pinch = anim::smooth_scurve((p / 0.42).clamp(0.0, 1.0));
    let slide = anim::smooth_scurve(((p - 0.14) / 0.86).clamp(0.0, 1.0));

    let mut out = [(0.0, 0.0, 0.0); ROWS + 1];
    match pour {
        Pour::Down => {
            let icon_l = icon.x + icon.w * 0.12;
            let icon_r = icon.x + icon.w * 0.88;
            let icon_y = icon.y + icon.h * 0.55;
            let top_y = win.y + (icon_y - win.y) * slide;
            let bot_y = (win.y + win.h) + (icon_y - (win.y + win.h)) * anim::smooth_scurve((p * 1.12).clamp(0.0, 1.0));
            let total_h = (icon_y - win.y).max(1.0);
            for (i, slot) in out.iter_mut().enumerate() {
                let u = i as f64 / ROWS as f64;
                let y = top_y + (bot_y - top_y) * u;
                let v = ((y - win.y) / total_h).clamp(0.0, 1.0);
                // S-curve funnel profile: wide near top, pinched tightly near dock edge
                let s = anim::smooth_scurve(v) * pinch;
                let l = win.x + (icon_l - win.x) * s;
                let r = (win.x + win.w) + (icon_r - (win.x + win.w)) * s;
                *slot = (l, r, y);
            }
        }
        Pour::Left | Pour::Right => {
            let to_left = matches!(pour, Pour::Left);
            let icon_t = icon.y + icon.h * 0.12;
            let icon_b = icon.y + icon.h * 0.88;
            let icon_x = icon.x + icon.w * 0.5;
            let far_x = if to_left { win.x + win.w } else { win.x };
            let near_x = if to_left { win.x } else { win.x + win.w };
            let lead = anim::smooth_scurve((p * 1.12).clamp(0.0, 1.0));
            let x_far = far_x + (icon_x - far_x) * slide;
            let x_near = near_x + (icon_x - near_x) * lead;
            let span = (icon_x - far_x).abs().max(1.0);
            for (i, slot) in out.iter_mut().enumerate() {
                let u = i as f64 / ROWS as f64;
                let x = if to_left { x_near + (x_far - x_near) * u } else { x_far + (x_near - x_far) * u };
                let v = ((x - far_x).abs() / span).clamp(0.0, 1.0);
                let s = anim::smooth_scurve(v) * pinch;
                let t = win.y + (icon_t - win.y) * s;
                let b = (win.y + win.h) + (icon_b - (win.y + win.h)) * s;
                *slot = (t, b, x);
            }
        }
    }
    out
}

// ------------------------------------------------------------------ GPU Genie controller

struct Snap {
    img: Arc<Pixmap>,
    rect: R,
    at: Instant,
}

struct Active {
    hwnd: HWND,
    rest: Vec<HWND>,
    img: Arc<Pixmap>,
    win: R,
    icon: R,
    pour: Pour,
    progress: f64, // 0.0 = full window, 1.0 = inside dock icon
    minimizing: bool,
    last_t: Instant,
    look: Look,
}

pub struct Genie {
    gpu: Option<Gpu>,
    snaps: HashMap<isize, Snap>,
    active: Option<Active>,
    /// (minimize_secs, restore_secs)
    pub secs: (f64, f64),
    suppress_until: Option<(isize, Instant)>,
    idle_since: Option<Instant>,
}

impl Genie {
    pub fn new() -> Self {
        Self {
            gpu: None,
            snaps: HashMap::new(),
            active: None,
            secs: (0.34, 0.30),
            suppress_until: None,
            idle_since: None,
        }
    }

    pub fn start(&mut self) {
        set_min_animate(false);
        // Lazy-create `self.gpu` on first minimize/restore animation via `ensure_gpu()` to save
        // SwapChain + DComp allocation and shader startup cost when unused.
    }

    pub fn stop(&mut self) {
        self.finish_active(false);
        self.snaps.clear();
        self.idle_since = None;
        self.gpu = None;
        restore_system_animation();
    }

    /// Release large MSAA buffers once idle past the 2.5s grace window so rapid back-to-back
    /// minimize/restore clicks avoid reallocating ~100 MB MSAA targets on every click.
    pub fn poll_idle_release(&mut self) {
        if self.active.is_some() {
            return;
        }
        if self.idle_since.is_some_and(|t| t.elapsed() >= std::time::Duration::from_millis(2500)) {
            self.idle_since = None;
            if let Some(gpu) = self.gpu.as_mut() {
                gpu.release_buffers();
            }
        }
    }

    pub fn busy(&self) -> bool {
        self.active.is_some()
    }

    pub fn handle(&mut self, ev: GenieEv) {
        match ev {
            GenieEv::Display => {
                self.finish_active(false);
                self.idle_since = None;
                if let Some(g) = self.gpu.as_mut() {
                    g.release_buffers();
                }
            }
        }
    }

    pub fn on_foreground_or_moved(&mut self, h: HWND) {
        if h.0.is_null() || shell::window_pid(h) == std::process::id() {
            return;
        }
        if let Some(r) = window_rect(h) {
            if let Some(s) = self.snaps.get_mut(&(h.0 as isize)) {
                s.rect = r;
            }
        }
    }

    fn cache_snap(&mut self, h: HWND, img: Arc<Pixmap>, rect: R) {
        while self.snaps.len() >= MAX_CACHE {
            if let Some(old_k) = self.snaps.iter().min_by_key(|(_, v)| v.at).map(|(&k, _)| k) {
                self.snaps.remove(&old_k);
            } else {
                break;
            }
        }
        self.snaps.insert(h.0 as isize, Snap { img, rect, at: Instant::now() });
    }

    fn ensure_gpu(&mut self) -> Option<&mut Gpu> {
        if self.gpu.as_ref().is_none_or(|g| !g.is_healthy()) {
            self.gpu = Gpu::new().ok();
        }
        self.gpu.as_mut()
    }

    fn begin_anim(&mut self, hwnd: HWND, rest: Vec<HWND>, icon: R, pour: Pour, minimizing: bool) -> bool {
        self.idle_since = None;
        // Velocity-preserving mid-flight reversal if clicking the same window while animating!
        if let Some(a) = self.active.as_mut().filter(|a| a.hwnd == hwnd) {
            a.minimizing = minimizing;
            a.icon = icon;
            a.pour = pour;
            a.rest = rest;
            a.last_t = Instant::now();
            return true;
        }
        self.finish_active(true);

        let (img, win) = if minimizing {
            let Some(rect) = window_rect(hwnd) else { return false };
            let Some(pm) = window_picture(hwnd).map(Arc::new) else { return false };
            self.cache_snap(hwnd, pm.clone(), rect);
            (pm, rect)
        } else if let Some(s) = self.snaps.get(&(hwnd.0 as isize)) {
            (s.img.clone(), s.rect)
        } else {
            return false;
        };

        let margin = 24.0;
        let area = win.union(icon).grow(margin + 12.0);
        let Some(gpu) = self.ensure_gpu() else { return false };
        if gpu
            .set_area(
                area.x.floor() as i32,
                area.y.floor() as i32,
                area.w.ceil().max(1.0) as u32,
                area.h.ceil().max(1.0) as u32,
            )
            .is_err()
        {
            return false;
        }

        let look = Look {
            w: win.w as f32,
            h: win.h as f32,
            margin: margin as f32,
            radius: 10.0,
            sigma: 10.0,
            shadow: 0.34,
            drop: 6.0,
        };

        // Draw first frame before hiding the real window (zero flash!)
        let start_p = if minimizing { 0.0 } else { 1.0 };
        let rows = shape_toward(win.grow(margin), icon, start_p, pour);
        let origin = (area.x.floor(), area.y.floor());
        let _ = gpu.draw_many(&[(&img, &rows, look)], origin, if minimizing { 1.0 } else { 0.05 }, pour.vertical());
        unsafe {
            let _ = ShowWindow(gpu.hwnd, SW_SHOWNOACTIVATE);
            let _ = SetWindowPos(gpu.hwnd, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        }

        if minimizing {
            self.suppress_until = Some((hwnd.0 as isize, Instant::now() + Duration::from_millis(500)));
            minimize_all(&rest);
        }

        self.active = Some(Active {
            hwnd,
            rest,
            img,
            win,
            icon,
            pour,
            progress: start_p,
            minimizing,
            last_t: Instant::now(),
            look,
        });
        true
    }

    pub fn minimize(&mut self, fg: HWND, wins: Vec<HWND>, icon: R, pour: Pour) {
        if !self.begin_anim(fg, wins.clone(), icon, pour, true) {
            minimize_all(&wins);
        }
    }

    pub fn restore(&mut self, front: HWND, minimized: Vec<HWND>, icon: R, pour: Pour) {
        if !self.begin_anim(front, minimized.clone(), icon, pour, false) {
            restore_async(front, minimized);
        }
    }

    pub fn on_minimize_start(&mut self, h: HWND, icon: R, pour: Pour) {
        if self
            .suppress_until
            .is_some_and(|(id, until)| id == h.0 as isize && Instant::now() < until)
        {
            return;
        }
        if !self.active.as_ref().is_some_and(|a| a.hwnd == h) {
            let _ = self.begin_anim(h, vec![h], icon, pour, true);
        }
    }

    pub fn frame(&mut self) {
        let Some(a) = self.active.as_mut() else { return };
        let dt = a.last_t.elapsed().as_secs_f64().clamp(0.0, 0.05);
        a.last_t = Instant::now();

        let dur = (if a.minimizing { self.secs.0 } else { self.secs.1 }).max(0.08);
        let dir = if a.minimizing { 1.0 } else { -1.0 };
        a.progress = (a.progress + dir * dt / dur).clamp(0.0, 1.0);

        let margin = a.look.margin as f64;
        let area = a.win.union(a.icon).grow(margin + 12.0);
        let rows = shape_toward(a.win.grow(margin), a.icon, a.progress, a.pour);
        let alpha = (1.0 - ((a.progress - 0.84) / 0.16).clamp(0.0, 1.0)) as f32;

        if self.gpu.as_ref().is_some_and(|g| !g.is_healthy()) {
            self.gpu = Gpu::new().ok();
            if let Some(gpu) = self.gpu.as_mut() {
                if gpu
                    .set_area(
                        area.x.floor() as i32,
                        area.y.floor() as i32,
                        area.w.ceil().max(1.0) as u32,
                        area.h.ceil().max(1.0) as u32,
                    )
                    .is_ok()
                {
                    unsafe {
                        let _ = ShowWindow(gpu.hwnd, SW_SHOWNOACTIVATE);
                        let _ = SetWindowPos(gpu.hwnd, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
                    }
                }
            }
        }

        if let Some(gpu) = self.gpu.as_mut() {
            if gpu
                .draw_many(&[(&a.img, &rows, a.look)], (area.x.floor(), area.y.floor()), alpha, a.pour.vertical())
                .is_err()
                && !gpu.is_healthy()
            {
                self.gpu = Gpu::new().ok();
                if let Some(new_gpu) = self.gpu.as_mut() {
                    if new_gpu
                        .set_area(
                            area.x.floor() as i32,
                            area.y.floor() as i32,
                            area.w.ceil().max(1.0) as u32,
                            area.h.ceil().max(1.0) as u32,
                        )
                        .is_ok()
                    {
                        let _ = new_gpu.draw_many(
                            &[(&a.img, &rows, a.look)],
                            (area.x.floor(), area.y.floor()),
                            alpha,
                            a.pour.vertical(),
                        );
                        unsafe {
                            let _ = ShowWindow(new_gpu.hwnd, SW_SHOWNOACTIVATE);
                            let _ = SetWindowPos(
                                new_gpu.hwnd,
                                HWND_TOPMOST,
                                0,
                                0,
                                0,
                                0,
                                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                            );
                        }
                    }
                }
            }
        }

        let done = (a.minimizing && a.progress >= 1.0) || (!a.minimizing && a.progress <= 0.0);
        if done {
            self.finish_active(true);
        }
    }

    fn finish_active(&mut self, complete_action: bool) {
        let Some(a) = self.active.take() else { return };
        if complete_action && !a.minimizing {
            restore_all(a.hwnd, &a.rest);
        }
        if let Some(gpu) = self.gpu.as_mut() {
            unsafe {
                let _ = ShowWindow(gpu.hwnd, SW_HIDE);
            }
            gpu.release_texture();
            self.idle_since = Some(Instant::now());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn funnel_starts_at_window_and_converges_into_icon() {
        let win = R { x: 200.0, y: 100.0, w: 800.0, h: 600.0 };
        let icon = R { x: 560.0, y: 980.0, w: 60.0, h: 60.0 };
        let start = shape_toward(win, icon, 0.0, Pour::Down);
        assert!((start[0].0 - win.x).abs() < 1e-6);
        assert!((start[0].1 - (win.x + win.w)).abs() < 1e-6);
        assert!((start[ROWS].2 - (win.y + win.h)).abs() < 1e-6);

        let end = shape_toward(win, icon, 1.0, Pour::Down);
        assert!((end[ROWS].0 - (icon.x + icon.w * 0.12)).abs() < 1.0);
        assert!((end[ROWS].1 - (icon.x + icon.w * 0.88)).abs() < 1.0);
    }
}
