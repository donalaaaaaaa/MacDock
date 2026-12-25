//! Window picker: resting on a dock icon whose app has two or more windows shows them in a row above the
//! icon, the Windows taskbar's previews in the dock's own glass. Each has its title, a live picture (DWM draws
//! the window itself into the panel, so a video keeps playing in it) and a close button. A click brings that
//! window up (through the dock, so a minimized one comes out of the icon with the genie); the × or a middle
//! click closes just that window and the row closes up around it. The picker goes away once the pointer has
//! been off the panel, the icon and the way between them for a moment.
//!
//! Renders on `WS_EX_NOREDIRECTIONBITMAP` via `gpu_ui::GpuSurface` (`"Picker"`, sharing the process-wide
//! `gfx::d3d()` device across threads) with GPU separable blur, analytical frosted glass, mipmapped
//! icons/thumbnails, and hardware DirectComposition opacity/motion at full display refresh rate.

use std::cell::Cell as StdCell;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::Mutex;
use std::time::Instant;

use tiny_skia::{Color, FillRule, Mask, Pixmap, PixmapPaint, Transform};
use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DwmQueryThumbnailSourceSize, DwmRegisterThumbnail, DwmUnregisterThumbnail, DwmUpdateThumbnailProperties,
    DWM_THUMBNAIL_PROPERTIES,
};
use windows::Win32::Graphics::Gdi::ValidateRect;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::gfx::{self, Font};
use crate::gpu_ui::{self, FrameOpts, GpuDrawList, GpuSurface, PlateSpec, PlateStyle, SurfaceTelemetry};

/// What the dock asks the picker to show.
pub struct Request {
    pub key: String,
    pub wins: Vec<(isize, String)>,
    pub icon: Option<Pixmap>,
    pub anchor: RECT,
    pub monitor: RECT,
    pub scale: f32,
    pub motion: bool,
    pub dock: isize,
    pub side: i8,
}

/// Posted to the dock when a preview cell is clicked; wparam is the window HWND.
pub const WM_PICKER_PICK: u32 = WM_APP + 40;
/// Posted to the dock when the picker closed a window.
pub const WM_DOCK_REFRESH: u32 = WM_APP + 41;
const WM_PICK_SHOW: u32 = WM_APP + 1;
const WM_PICK_HIDE: u32 = WM_APP + 2;

fn fit(title: &str, font: Font, room: f32) -> String {
    let measure_w = |s: &str| {
        crate::dwrite::measure_px(s, font)
            .map(|(w, _)| w)
            .unwrap_or_else(|| gfx::measure(s, font).0 as f32)
    };
    if measure_w(title) <= room {
        return title.to_string();
    }
    let mut chars: Vec<char> = title.chars().collect();
    while !chars.is_empty() {
        chars.pop();
        let s: String = chars.iter().collect::<String>().trim_end().to_string() + "…";
        if measure_w(&s) <= room {
            return s;
        }
    }
    String::new()
}

// DWM_THUMBNAIL_PROPERTIES.dwFlags
const TNP_RECTDESTINATION: u32 = 0x1;
const TNP_OPACITY: u32 = 0x4;
const TNP_VISIBLE: u32 = 0x8;
const TNP_SOURCECLIENTAREAONLY: u32 = 0x10;

// DIPs
const CELL_W: f32 = 208.0;
const HEAD_H: f32 = 26.0; // the title row
const THUMB_H: f32 = 118.0; // the box the window's picture is fitted into
const CELL_PAD: f32 = 7.0; // inside a cell, around title and picture
const PANEL_PAD: f32 = 6.0; // inside the panel, around the cells
const GAP: f32 = 10.0; // panel to the top of the icon
const EDGE: f32 = 8.0; // panel to the sides of the screen
const MARGIN: f32 = 28.0; // room for the shadow around the panel
const RADIUS: f32 = 18.0;
const CELL_R: f32 = 12.0;
const CLOSE_R: f32 = 9.0; // the close button
const RISE: f32 = 7.0; // it comes up this far as it fades in
const MIN_SHRINK: f32 = 0.5; // cells shrink this far to fit a screen before windows are left out
const OPEN_SECS: f32 = 0.145;
const LINGER_SECS: f32 = 0.30; // off the picker this long and it closes
const CHECK_SECS: f32 = 0.12; // how often the windows are looked at again (one closed? minimized?)
const CLOSING_SECS: f32 = 3.0; // a window asked to close stays dimmed this long, then counts as staying

static HWND_PICK: AtomicIsize = AtomicIsize::new(0);
static OPEN: AtomicBool = AtomicBool::new(false);
static KEY: Mutex<String> = Mutex::new(String::new());
static PENDING: Mutex<Option<Request>> = Mutex::new(None);

thread_local! {
    static PANEL_SCREEN: StdCell<Option<(i32, i32, i32, i32)>> = const { StdCell::new(None) };
}

fn post(msg: u32) {
    let h = HWND_PICK.load(Ordering::Relaxed);
    if h != 0 {
        unsafe {
            let _ = PostMessageW(HWND(h as *mut _), msg, WPARAM(0), LPARAM(0));
        }
    }
}

/// The picker's thread is up and has its window.
#[cfg(test)]
pub fn running() -> bool {
    HWND_PICK.load(Ordering::Relaxed) != 0
}

static DEAD: AtomicBool = AtomicBool::new(false);

/// True if the picker is either running or ready to start lazily on first hover.
pub fn available() -> bool {
    !DEAD.load(Ordering::Relaxed)
}

struct Running(isize);

impl Running {
    fn new(hwnd: HWND) -> Self {
        DEAD.store(false, Ordering::Relaxed);
        HWND_PICK.store(hwnd.0 as isize, Ordering::Relaxed);
        Running(hwnd.0 as isize)
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        if HWND_PICK.compare_exchange(self.0, 0, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
            DEAD.store(true, Ordering::Relaxed);
            OPEN.store(false, Ordering::Relaxed);
            KEY.lock().unwrap_or_else(|e| e.into_inner()).clear();
            *PENDING.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
    }
}

/// Show this app's windows (replaces a picker already up). Lazily spawns the picker thread on first use.
pub fn show(r: Request) {
    *KEY.lock().unwrap() = r.key.clone();
    *PENDING.lock().unwrap() = Some(r);
    OPEN.store(true, Ordering::Relaxed);
    if HWND_PICK.load(Ordering::Relaxed) == 0 {
        start();
    } else {
        post(WM_PICK_SHOW);
    }
}

/// Put the picker away, if it is up.
pub fn hide() {
    if OPEN.load(Ordering::Relaxed) {
        post(WM_PICK_HIDE);
    }
}

pub fn is_open() -> bool {
    OPEN.load(Ordering::Relaxed)
}

/// The picker is up (or on its way) for this dock item.
pub fn open_for(key: &str) -> bool {
    is_open() && *KEY.lock().unwrap() == key
}

struct Cell {
    hwnd: isize,
    title: String,
    /// the title cut to the cell's width and rasterized (for the width it was last laid out at)
    text: Option<(u32, crate::dwrite::GlyphMask)>,
    /// DWM's live picture of the window, registered on our window
    thumb: Option<isize>,
    /// the window's size as DWM draws it, px
    src: (i32, i32),
    /// a picture to draw ourselves where DWM has none: the snapshot of a minimized window
    still: Option<Pixmap>,
    /// asked to close, at this time: dimmed until it goes (or turns out to stay: an unsaved document)
    closing: Option<Instant>,
}

/// Where things are, in window px.
#[derive(Clone, Copy, Default, PartialEq, Debug)]
struct Layout {
    panel: (f32, f32, f32, f32),
    cell_w: f32,
    cell_h: f32,
    /// the picture box inside a cell: offset from the cell's corner, and size
    thumb: (f32, f32, f32, f32),
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Hit {
    Cell(usize),
    Close(usize),
}

struct Picker {
    hwnd: HWND,
    cells: Vec<Cell>,
    icon: Option<Pixmap>,
    s: f32,
    pos: (i32, i32),  // the window at rest, screen px
    size: (u32, u32), // fixed while it is up: the panel shrinks inside it as windows close
    lay: Layout,
    anchor: RECT,  // the icon, screen px
    monitor: RECT, // screen px
    side: i8,      // 0 above, 1 to the right, -1 to the left
    open: f32,     // 0..1
    closing: bool,
    motion: bool,
    hover: Option<Hit>,
    off_since: Option<Instant>,
    last: Instant,
    checked: Instant,
    dock: isize,
    gpu: Option<GpuSurface>,
    last_gpu_gen: u64,
    last_under: Option<Pixmap>,
    dl: GpuDrawList,
    tag_seq: u64,
    last_dy: i32,
    drawn: bool,
    /// the opacity and layout the DWM thumbnails were last given
    thumbs_at: Option<(u8, Layout, usize)>,
    keep: Option<(f32, f32, f32, f32)>,
}

thread_local! {
    static STATE: std::cell::RefCell<Option<Picker>> = const { std::cell::RefCell::new(None) };
}

fn with<R>(f: impl FnOnce(&mut Picker) -> R) -> Option<R> {
    STATE.with(|s| s.borrow_mut().as_mut().map(f))
}

fn ease_out(x: f32) -> f32 {
    let x = x.clamp(0.0, 1.0);
    gfx::reveal(x)
}

fn hwnd_of(h: isize) -> HWND {
    HWND(h as *mut _)
}

/// How many windows fit, and the row laid out for them: the window (screen px, with room for the shadow) and
/// the panel, cells and picture boxes inside it.
fn layout(n: usize, s: f32, anchor: RECT, monitor: RECT, side: i8) -> (usize, (i32, i32), (u32, u32), Layout) {
    let room = (monitor.right - monitor.left) as f32 - 2.0 * (EDGE + PANEL_PAD) * s;
    let full = CELL_W * s;
    let n = n.clamp(1, ((room / (full * MIN_SHRINK)).floor() as usize).max(1));
    let k = (room / (n as f32 * full)).clamp(MIN_SHRINK, 1.0);
    let (cell_w, thumb_h) = ((full * k).floor(), (THUMB_H * s * k).round());
    let cell_h = (2.0 * CELL_PAD + HEAD_H) * s + thumb_h;
    let (pw, ph) = (n as f32 * cell_w + 2.0 * PANEL_PAD * s, cell_h + 2.0 * PANEL_PAD * s);
    let m = (MARGIN * s).ceil();
    let (pos, panel) = place(pw, ph, m, s, anchor, monitor, side);
    let size = ((pw + 2.0 * m).ceil() as u32, (ph + 2.0 * m).ceil() as u32);
    let thumb = (CELL_PAD * s, (CELL_PAD + HEAD_H) * s, cell_w - 2.0 * CELL_PAD * s, thumb_h);
    (n, pos, size, Layout { panel: (panel.0, panel.1, pw, ph), cell_w, cell_h, thumb })
}

fn place(pw: f32, ph: f32, m: f32, s: f32, anchor: RECT, monitor: RECT, side: i8) -> ((i32, i32), (f32, f32)) {
    if side == 0 {
        let centre = (anchor.left + anchor.right) as f32 / 2.0;
        let (lo, hi) = (monitor.left as f32 + EDGE * s, monitor.right as f32 - EDGE * s - pw);
        let left = (centre - pw / 2.0).min(hi).max(lo).round();
        let top = (anchor.top as f32 - GAP * s - ph).max(monitor.top as f32 + EDGE * s).round();
        return (((left - m) as i32, (top - m) as i32), (m, m));
    }
    let cy = (anchor.top + anchor.bottom) as f32 / 2.0;
    let (lo, hi) = (monitor.top as f32 + EDGE * s, monitor.bottom as f32 - EDGE * s - ph);
    let top = (cy - ph / 2.0).min(hi).max(lo).round();
    let left = if side > 0 {
        (anchor.right as f32 + GAP * s).min(monitor.right as f32 - EDGE * s - pw).max(monitor.left as f32 + EDGE * s)
    } else {
        (anchor.left as f32 - GAP * s - pw).max(monitor.left as f32 + EDGE * s).min(monitor.right as f32 - EDGE * s - pw)
    };
    (((left - m).round() as i32, (top - m).round() as i32), (m, m))
}

fn fit_box(bx: f32, by: f32, bw: f32, bh: f32, sw: f32, sh: f32) -> (f32, f32, f32, f32) {
    if sw <= 0.0 || sh <= 0.0 {
        return (bx, by, bw, bh);
    }
    let k = (bw / sw).min(bh / sh).min(1.0);
    let (w, h) = ((sw * k).round().max(1.0), (sh * k).round().max(1.0));
    (bx + ((bw - w) / 2.0).round(), by + ((bh - h) / 2.0).round(), w, h)
}

fn still_for(pic: Pixmap, w: u32, h: u32, r: f32) -> Option<Pixmap> {
    let (w, h) = (w.max(1), h.max(1));
    let (bx, by, bw, bh) = fit_box(0.0, 0.0, w as f32, h as f32, pic.width() as f32, pic.height() as f32);
    let pic = gfx::shrink(pic, bw as u32);
    let fitted = if (pic.width(), pic.height()) == (bw as u32, bh as u32) {
        pic
    } else {
        gfx::resize_area(&pic, bw as u32, bh as u32)?
    };
    let mut pm = Pixmap::new(w, h)?;
    pm.draw_pixmap(bx as i32, by as i32, fitted.as_ref(), &PixmapPaint::default(), Transform::identity(), None);
    let mut mask = Mask::new(w, h)?;
    mask.fill_path(&gfx::rrect(bx, by, bw, bh, r)?, FillRule::Winding, true, Transform::identity());
    pm.apply_mask(&mask);
    Some(pm)
}

impl Picker {
    fn cell_origin(&self, i: usize) -> (f32, f32) {
        let (px, py, _, _) = self.lay.panel;
        (px + PANEL_PAD * self.s + i as f32 * self.lay.cell_w, py + PANEL_PAD * self.s)
    }

    /// The centre of cell i's close button, window px.
    fn close_centre(&self, i: usize) -> (f32, f32) {
        let (cx, cy) = self.cell_origin(i);
        (cx + self.lay.cell_w - (CELL_PAD + CLOSE_R) * self.s, cy + (CELL_PAD + HEAD_H / 2.0) * self.s)
    }

    /// What is under a window point: a cell, or its close button.
    fn hit(&self, x: f32, y: f32) -> Option<Hit> {
        (0..self.cells.len()).find_map(|i| {
            let (cx, cy) = self.cell_origin(i);
            if x < cx || x >= cx + self.lay.cell_w || y < cy || y >= cy + self.lay.cell_h {
                return None;
            }
            let (bx, by) = self.close_centre(i);
            let r = (CLOSE_R + 2.0) * self.s;
            Some(if (x - bx).powi(2) + (y - by).powi(2) <= r * r { Hit::Close(i) } else { Hit::Cell(i) })
        })
    }

    fn update_panel_hit_rect(&self, dy: i32) {
        let (px, py, pw, ph) = self.lay.panel;
        PANEL_SCREEN.with(|c| {
            c.set(Some((
                self.pos.0 + px.floor() as i32,
                self.pos.1 + dy + py.floor() as i32,
                self.pos.0 + (px + pw).ceil() as i32,
                self.pos.1 + dy + (py + ph).ceil() as i32,
            )));
        });
    }

    fn drop_thumbs(&mut self) {
        for c in &mut self.cells {
            if let Some(t) = c.thumb.take() {
                unsafe {
                    let _ = DwmUnregisterThumbnail(t);
                }
            }
        }
        self.thumbs_at = None;
    }

    fn start(&mut self, r: Request) {
        let was_up = !self.cells.is_empty();
        self.drop_thumbs();
        self.cells.clear();
        if was_up {
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
                let _ = windows::Win32::Graphics::Dwm::DwmFlush();
            }
        }
        let s = r.scale.max(0.5);
        (self.s, self.motion, self.dock, self.anchor, self.monitor, self.icon, self.side) =
            (s, r.motion, r.dock, r.anchor, r.monitor, r.icon, r.side);
        let wins: Vec<(isize, String)> = r
            .wins
            .into_iter()
            .filter(|(h, _)| unsafe { IsWindow(hwnd_of(*h)) }.as_bool())
            .collect();
        if wins.is_empty() {
            self.finish();
            return;
        }
        let (n, pos, size, lay) = layout(wins.len(), s, self.anchor, self.monitor, self.side);
        (self.pos, self.size, self.lay) = (pos, size, lay);

        let under = gfx::capture_screen(pos.0, pos.1, size.0, size.1).unwrap_or_else(|| {
            let mut p = Pixmap::new(size.0.max(1), size.1.max(1)).unwrap();
            p.fill(Color::from_rgba8(0x30, 0x30, 0x30, 0xFF));
            p
        });

        self.cells = wins
            .into_iter()
            .take(n)
            .map(|(hwnd, title)| Cell {
                hwnd,
                title,
                text: None,
                thumb: None,
                src: (0, 0),
                still: None,
                closing: None,
            })
            .collect();
        for i in 0..self.cells.len() {
            self.picture(i);
        }

        if self.gpu.is_none() {
            self.gpu = GpuSurface::new(self.hwnd, "Picker").ok();
        }
        if let Some(gpu) = self.gpu.as_mut() {
            let _ = gpu.resize(size.0, size.1);
            self.tag_seq = self.tag_seq.wrapping_add(1);
            let _ = gpu.upload_backdrop(self.tag_seq, &under);
            let _ = gpu.blur_backdrop(15.0 * s, true);
            self.last_gpu_gen = gpu.generation();
        }
        self.last_under = Some(under);

        self.open = if self.motion { 0.0 } else { 1.0 };
        (self.closing, self.hover, self.off_since, self.drawn) = (false, None, None, false);
        self.keep = None;
        self.last_dy = i32::MIN;
        self.last = Instant::now();
        self.checked = self.last;
        self.render();
        self.sync_thumbs();
        unsafe {
            let _ = SetWindowPos(self.hwnd, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW);
        }
    }

    fn picture(&mut self, i: usize) {
        let h = hwnd_of(self.cells[i].hwnd);
        let (_, _, bw, bh) = self.lay.thumb;
        let c = &mut self.cells[i];
        if let Some(t) = c.thumb.take() {
            unsafe {
                let _ = DwmUnregisterThumbnail(t);
            }
        }
        c.still = None;
        self.thumbs_at = None;
        if unsafe { IsIconic(h) }.as_bool() {
            c.still = crate::genie::window_picture(h).and_then(|p| still_for(p, bw as u32, bh as u32, 5.0 * self.s));
            return;
        }
        unsafe {
            let Ok(t) = DwmRegisterThumbnail(self.hwnd, h) else { return };
            match DwmQueryThumbnailSourceSize(t) {
                Ok(sz) if sz.cx > 0 && sz.cy > 0 => {
                    c.thumb = Some(t);
                    c.src = (sz.cx, sz.cy);
                }
                _ => {
                    let _ = DwmUnregisterThumbnail(t);
                }
            }
        }
    }

    fn thumb_rect(&self, i: usize) -> (f32, f32, f32, f32) {
        let (cx, cy) = self.cell_origin(i);
        let (tx, ty, tw, th) = self.lay.thumb;
        let (sw, sh) = self.cells[i].src;
        fit_box(cx + tx, cy + ty, tw, th, sw as f32, sh as f32)
    }

    fn alpha(&self) -> u8 {
        (ease_out(self.open) * 255.0).round() as u8
    }

    fn sync_thumbs(&mut self) {
        let a = self.alpha();
        let at = (a, self.lay, self.cells.iter().filter(|c| c.closing.is_some()).count());
        if self.thumbs_at == Some(at) {
            return;
        }
        self.thumbs_at = Some(at);
        for i in 0..self.cells.len() {
            let Some(t) = self.cells[i].thumb else { continue };
            let (x, y, w, h) = self.thumb_rect(i);
            let dim = if self.cells[i].closing.is_some() { 0.35 } else { 1.0 };
            let props = DWM_THUMBNAIL_PROPERTIES {
                dwFlags: TNP_RECTDESTINATION | TNP_OPACITY | TNP_VISIBLE | TNP_SOURCECLIENTAREAONLY,
                rcDestination: RECT {
                    left: x as i32,
                    top: y as i32,
                    right: (x + w) as i32,
                    bottom: (y + h) as i32,
                },
                opacity: (a as f32 * dim).round() as u8,
                fVisible: true.into(),
                fSourceClientAreaOnly: false.into(),
                ..Default::default()
            };
            unsafe {
                let _ = DwmUpdateThumbnailProperties(t, &props);
            }
        }
    }

    fn close(&mut self) {
        if self.cells.is_empty() {
            self.finish();
            return;
        }
        self.closing = true;
        self.hover = None;
        if !self.motion {
            self.finish();
        }
    }

    fn finish(&mut self) {
        PANEL_SCREEN.with(|c| c.set(None));
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_HIDE);
        }
        self.drop_thumbs();
        self.cells.clear();
        self.icon = None;
        self.last_under = None;
        self.dl.clear();
        if let Some(gpu) = self.gpu.as_mut() {
            gpu.release_transient();
        }
        self.closing = false;
        if PENDING.lock().unwrap().is_none() {
            OPEN.store(false, Ordering::Relaxed);
        }
    }

    fn pointer_near(&self, p: POINT) -> bool {
        let s = self.s;
        let a = &self.anchor;
        let (x, y) = (p.x as f32, p.y as f32);
        let (px, py, pw, ph) = self.lay.panel;
        let (px, py) = (px + self.pos.0 as f32, py + self.pos.1 as f32);
        let slack = 14.0 * s;
        if x >= px - slack && x <= px + pw + slack && y >= py - slack && y <= py + ph + slack {
            return true;
        }
        if self.keep.is_some_and(|(kx, ky, kw, kh)| x >= kx && x <= kx + kw && y >= ky && y <= ky + kh) {
            return true;
        }
        let lane = 28.0 * s;
        let (top, bottom) = ((a.top as f32 - lane).min(py), (a.bottom as f32 + lane).max(py + ph));
        match self.side {
            1 => x >= a.left as f32 - 12.0 * s && x <= px && y >= top && y <= bottom,
            -1 => x >= px + pw && x <= a.right as f32 + 12.0 * s && y >= top && y <= bottom,
            _ => x >= a.left as f32 - lane && x <= a.right as f32 + lane && y >= py + ph && y <= a.bottom as f32 + 12.0 * s,
        }
    }

    fn check_windows(&mut self) {
        let before = self.cells.len();
        let mut changed = false;
        let mut i = 0;
        while i < self.cells.len() {
            let h = hwnd_of(self.cells[i].hwnd);
            if !unsafe { IsWindow(h).as_bool() && IsWindowVisible(h).as_bool() } {
                if let Some(t) = self.cells.remove(i).thumb {
                    unsafe {
                        let _ = DwmUnregisterThumbnail(t);
                    }
                }
                continue;
            }
            if self.cells[i].closing.is_some_and(|t| t.elapsed().as_secs_f32() > CLOSING_SECS) {
                self.cells[i].closing = None;
                changed = true;
            }
            let iconic = unsafe { IsIconic(h) }.as_bool();
            if iconic == self.cells[i].thumb.is_some() {
                self.picture(i);
                changed = true;
            }
            let mut tb = [0u16; 512];
            let n = unsafe { GetWindowTextW(h, &mut tb) }.max(0) as usize;
            let title = String::from_utf16_lossy(&tb[..n]);
            if !title.is_empty() && title != self.cells[i].title {
                self.cells[i].title = title;
                self.cells[i].text = None;
                changed = true;
            }
            i += 1;
        }
        if self.cells.len() != before {
            unsafe {
                let _ = PostMessageW(hwnd_of(self.dock), WM_DOCK_REFRESH, WPARAM(0), LPARAM(0));
            }
            if self.cells.is_empty() {
                self.finish();
                return;
            }
            self.relayout();
        } else if changed {
            self.thumbs_at = None;
            self.drawn = false;
        }
    }

    fn relayout(&mut self) {
        let (_, _, _, lay) = layout(self.cells.len(), self.s, self.anchor, self.monitor, self.side);
        let m = (MARGIN * self.s).ceil();
        let ((wx, wy), _) = place(lay.panel.2, lay.panel.3, m, self.s, self.anchor, self.monitor, self.side);
        let panel = ((wx - self.pos.0) as f32 + m, (wy - self.pos.1) as f32 + m, lay.panel.2, lay.panel.3);
        let fits =
            panel.0 >= 0.0 && panel.1 >= 0.0 && panel.0 + panel.2 <= self.size.0 as f32 && panel.1 + panel.3 <= self.size.1 as f32;
        if !fits || lay.cell_w != self.lay.cell_w {
            let wins: Vec<(isize, String)> = self.cells.iter().map(|c| (c.hwnd, c.title.clone())).collect();
            let r = Request {
                key: KEY.lock().unwrap().clone(),
                wins,
                icon: self.icon.take(),
                anchor: self.anchor,
                monitor: self.monitor,
                scale: self.s,
                motion: false,
                dock: self.dock,
                side: self.side,
            };
            let motion = self.motion;
            self.start(r);
            self.motion = motion;
            return;
        }
        let (ox, oy, ow, oh) = self.lay.panel;
        self.keep.get_or_insert((ox + self.pos.0 as f32, oy + self.pos.1 as f32, ow, oh));
        self.lay = Layout { panel, ..lay };
        self.hover = None;
        self.thumbs_at = None;
        self.drawn = false;
    }

    fn tick(&mut self) {
        if self.cells.is_empty() {
            return;
        }
        let now = Instant::now();
        let dt = now.duration_since(self.last).as_secs_f32().min(0.05);
        self.last = now;
        let mut moving = false;
        if self.closing {
            self.open = (self.open - dt / (OPEN_SECS * 0.7)).max(0.0);
            if self.open <= 0.0 {
                self.finish();
                return;
            }
            moving = true;
        } else if self.open < 1.0 {
            self.open = (self.open + dt / OPEN_SECS).min(1.0);
            moving = true;
        }
        if !self.closing && now.duration_since(self.checked).as_secs_f32() >= CHECK_SECS {
            self.checked = now;
            self.check_windows();
            if self.cells.is_empty() {
                return;
            }
        }
        let mut p = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut p);
        }
        if !self.closing {
            if self
                .keep
                .is_some_and(|(kx, ky, kw, kh)| !(p.x as f32 >= kx && p.x as f32 <= kx + kw && p.y as f32 >= ky && p.y as f32 <= ky + kh))
            {
                self.keep = None;
            }
            if self.pointer_near(p) {
                self.off_since = None;
            } else if self.off_since.get_or_insert(now).elapsed().as_secs_f32() > LINGER_SECS {
                self.close();
            }
        }
        let hover = if self.closing || self.open < 0.6 {
            None
        } else {
            self.hit((p.x - self.pos.0) as f32, (p.y - self.pos.1) as f32)
        };
        if hover != self.hover {
            self.hover = hover;
            self.drawn = false;
        }
        if moving || !self.drawn {
            self.render();
        }
        self.sync_thumbs();
    }

    fn render(&mut self) {
        let dy = ((1.0 - ease_out(self.open)) * RISE * self.s).round() as i32;
        if dy != self.last_dy {
            self.last_dy = dy;
            unsafe {
                let _ = SetWindowPos(
                    self.hwnd,
                    HWND_TOPMOST,
                    self.pos.0,
                    self.pos.1 + dy,
                    self.size.0 as i32,
                    self.size.1 as i32,
                    SWP_NOACTIVATE,
                );
            }
            self.update_panel_hit_rect(dy);
        }

        if !self.drawn {
            self.titles();
            self.populate_draw_list();
            let mut recovered = false;
            if let Some(gpu) = self.gpu.as_mut() {
                let _ = gpu.resize(self.size.0, self.size.1);
                let _ = gpu.render(&mut self.dl, FrameOpts::default());
                let gen = gpu.generation();
                if gen != self.last_gpu_gen {
                    self.last_gpu_gen = gen;
                    recovered = true;
                }
            }
            if recovered {
                if let (Some(gpu), Some(under)) = (self.gpu.as_mut(), self.last_under.as_ref()) {
                    self.tag_seq = self.tag_seq.wrapping_add(1);
                    let _ = gpu.upload_backdrop(self.tag_seq, under);
                    let _ = gpu.blur_backdrop(15.0 * self.s, true);
                }
                self.populate_draw_list();
                if let Some(gpu) = self.gpu.as_mut() {
                    let _ = gpu.render(&mut self.dl, FrameOpts::default());
                    self.last_gpu_gen = gpu.generation();
                }
            }
            self.drawn = true;
        }
        let alpha_f = ease_out(self.open);
        if let Some(gpu) = self.gpu.as_mut() {
            let _ = gpu.set_opacity(alpha_f);
        }
    }

    fn titles(&mut self) {
        let s = self.s;
        let font = Font { face: gfx::ui_face(), px: (12.0 * s).round().max(8.0) as i32, weight: 500 };
        let room = self.lay.cell_w - (2.0 * CELL_PAD + 2.0 * CLOSE_R + 8.0) * s;
        let key = self.lay.cell_w as u32;
        for c in &mut self.cells {
            if c.text.as_ref().is_some_and(|t| t.0 == key) {
                continue;
            }
            let fitted = fit(c.title.trim(), font, room);
            c.text = crate::dwrite::rasterize(&fitted, font, true).map(|m| (key, m));
        }
    }

    fn populate_draw_list(&mut self) {
        let Some(mut gpu) = self.gpu.take() else { return };
        let s = self.s;
        let (px, py, pw, ph) = self.lay.panel;

        self.dl.clear();
        self.dl.push_plate(PlateSpec {
            rect: [px, py, pw, ph],
            radius: RADIUS * s,
            dpi: s,
            style: PlateStyle::FrostedPanel,
            bevel_band: 12.0 * s,
            shadow_alpha: 0.40,
            shadow_radius: 16.0 * s,
            shadow_drop: 7.0 * s,
            rim_alpha: 1.0,
            ..Default::default()
        });

        let icon_key = self.icon.as_ref().and_then(|ic| {
            let key = gpu_ui::premul_pixmap_key(ic, 0x91C4_1C00);
            gpu.ensure_texture(key, ic, true).then_some((key, ic.width() as f32, ic.height() as f32))
        });

        for i in 0..self.cells.len() {
            let (cx, cy) = self.cell_origin(i);
            let hovered = matches!(self.hover, Some(Hit::Cell(h)) | Some(Hit::Close(h)) if h == i);
            let fade = if self.cells[i].closing.is_some() { 0.4 } else { 1.0 };
            if hovered {
                self.dl.push_rrect(
                    cx + 1.0,
                    cy + 1.0,
                    self.lay.cell_w - 2.0,
                    self.lay.cell_h - 2.0,
                    CELL_R * s,
                    [1.0, 1.0, 1.0, 0x2B as f32 / 255.0],
                );
            }
            if let Some((_, t)) = &self.cells[i].text {
                let tkey = 0x91C4_7E00u64 + i as u64;
                if gpu.upsert_texture_rgba(tkey, t.w, t.h, &t.bgra) {
                    let ty = cy + CELL_PAD * s + (HEAD_H * s - t.h as f32) / 2.0;
                    self.dl.push_dwrite_gray_text(
                        tkey,
                        (cx + (CELL_PAD + 3.0) * s).round(),
                        ty.round(),
                        t.w as f32,
                        t.h as f32,
                        [1.0, 1.0, 1.0, fade],
                    );
                }
            }
            if hovered {
                let (bx, by) = self.close_centre(i);
                let on = self.hover == Some(Hit::Close(i));
                let fill = if on {
                    [1.0, 0x45 as f32 / 255.0, 0x3A as f32 / 255.0, 1.0]
                } else {
                    [1.0, 1.0, 1.0, 0x33 as f32 / 255.0]
                };
                self.dl.push_circle(bx, by, CLOSE_R * s, fill);
                let d = 3.3 * s;
                let col = [1.0, 1.0, 1.0, if on { 1.0 } else { 0xE6 as f32 / 255.0 }];
                let sw = 1.4 * s;
                self.dl.push_line(bx - d, by - d, bx + d, by + d, sw, col);
                self.dl.push_line(bx - d, by + d, bx + d, by - d, sw, col);
            }

            let (tx, ty, tw, th) = self.lay.thumb;
            let (bx, by) = (cx + tx, cy + ty);
            if self.cells[i].thumb.is_some() {
                let (x, y, w, h) = self.thumb_rect(i);
                self.dl.push_rrect(x - 1.0, y - 1.0, w + 2.0, h + 2.0, 2.0 * s, [0.0, 0.0, 0.0, 0x55 as f32 / 255.0]);
                continue;
            }
            if let Some(p) = &self.cells[i].still {
                let skey = gpu_ui::premul_pixmap_key(p, 0x91C4_5700 ^ i as u64);
                if gpu.ensure_texture(skey, p, true) {
                    self.dl.push_textured_quad(
                        skey,
                        bx.round(),
                        by.round(),
                        p.width() as f32,
                        p.height() as f32,
                        [1.0, 1.0, 1.0, 0.92 * fade],
                        0.0,
                    );
                }
            } else {
                self.dl.push_rrect(bx, by, tw, th, 6.0 * s, [0.0, 0.0, 0.0, 0x4D as f32 / 255.0]);
                if let Some((ikey, iw, ih)) = icon_key {
                    let side = th * 0.5;
                    let k = side / iw.max(ih);
                    let dw = iw * k;
                    let dh = ih * k;
                    self.dl.push_textured_quad(
                        ikey,
                        bx + (tw - dw) * 0.5,
                        by + (th - dh) * 0.5,
                        dw,
                        dh,
                        [1.0, 1.0, 1.0, fade],
                        0.0,
                    );
                }
            }
        }
        self.gpu = Some(gpu);
    }

    fn click(&mut self, x: f32, y: f32, close: bool) {
        if self.closing || self.cells.is_empty() {
            return;
        }
        match (self.hit(x, y), close) {
            (Some(Hit::Close(i)), _) | (Some(Hit::Cell(i)), true) => {
                crate::shell::close(hwnd_of(self.cells[i].hwnd));
                self.cells[i].closing = Some(Instant::now());
                self.drawn = false;
            }
            (Some(Hit::Cell(i)), false) => {
                unsafe {
                    let _ = PostMessageW(hwnd_of(self.dock), WM_PICKER_PICK, WPARAM(self.cells[i].hwnd as usize), LPARAM(0));
                }
                self.close();
            }
            (None, _) => {}
        }
    }
}

unsafe extern "system" fn wndproc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let at = || ((lp.0 & 0xFFFF) as i16 as f32, ((lp.0 >> 16) & 0xFFFF) as i16 as f32);
    match msg {
        WM_ERASEBKGND => return LRESULT(1),
        WM_PAINT => {
            let _ = ValidateRect(h, None);
            return LRESULT(0);
        }
        WM_NCHITTEST => {
            let (sx, sy) = ((lp.0 & 0xFFFF) as i16 as i32, ((lp.0 >> 16) & 0xFFFF) as i16 as i32);
            let inside = PANEL_SCREEN.with(|c| {
                c.get().is_some_and(|(l, t, r, b)| sx >= l && sx < r && sy >= t && sy < b)
            });
            return LRESULT(if inside { HTCLIENT as isize } else { HTTRANSPARENT as isize });
        }
        WM_PICK_SHOW => {
            let r = PENDING.lock().unwrap().take();
            if let Some(r) = r {
                with(|p| p.start(r));
            }
            return LRESULT(0);
        }
        WM_PICK_HIDE => {
            with(|p| p.close());
            return LRESULT(0);
        }
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        WM_MOUSEMOVE => {
            with(|p| p.tick());
            return LRESULT(0);
        }
        WM_LBUTTONUP => {
            let (x, y) = at();
            with(|p| p.click(x, y, false));
            return LRESULT(0);
        }
        WM_MBUTTONUP => {
            let (x, y) = at();
            with(|p| p.click(x, y, true));
            return LRESULT(0);
        }
        _ => {}
    }
    DefWindowProcW(h, msg, wp, lp)
}

/// Start the picker's thread once (lazy-called on first `show()`).
pub fn start() {
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        let _ = std::thread::Builder::new().name("picker".into()).spawn(|| unsafe {
        let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
        let hinst = GetModuleHandleW(None).unwrap();
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: hinst.into(),
            lpszClassName: w!("MacDockPicker"),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            ..Default::default()
        };
        RegisterClassW(&wc);
        let Ok(hwnd) = CreateWindowExW(
            WS_EX_NOREDIRECTIONBITMAP | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST,
            w!("MacDockPicker"),
            w!("MacDock Window Picker"),
            WS_POPUP,
            0,
            0,
            1,
            1,
            HWND::default(),
            HMENU::default(),
            hinst,
            None,
        ) else {
            return;
        };
        let now = Instant::now();
        STATE.with(|st| {
            *st.borrow_mut() = Some(Picker {
                hwnd,
                cells: Vec::new(),
                icon: None,
                s: 1.0,
                pos: (0, 0),
                size: (1, 1),
                lay: Layout::default(),
                anchor: RECT::default(),
                monitor: RECT::default(),
                side: 0,
                open: 0.0,
                closing: false,
                motion: true,
                hover: None,
                off_since: None,
                last: now,
                checked: now,
                dock: 0,
                gpu: None,
                last_gpu_gen: 0,
                last_under: None,
                dl: GpuDrawList::new(),
                tag_seq: 0,
                last_dy: i32::MIN,
                drawn: false,
                thumbs_at: None,
                keep: None,
            })
        });
        let _running = Running::new(hwnd);
        if PENDING.lock().unwrap().is_some() {
            post(WM_PICK_SHOW);
        }
        let open = || with(|p| !p.cells.is_empty()).unwrap_or(false);
        let mut msg = MSG::default();
        loop {
            if !open() {
                if !GetMessageW(&mut msg, HWND::default(), 0, 0).as_bool() {
                    return;
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            while PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_REMOVE).as_bool() {
                if msg.message == WM_QUIT {
                    return;
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            if open() {
                let t = Instant::now();
                let animating = with(|p| p.closing || p.open < 1.0).unwrap_or(false);
                if animating || with(|p| t.duration_since(p.last).as_millis() >= 35).unwrap_or(false) {
                    with(|p| p.tick());
                }
                if !open() {
                    continue;
                }
                if with(|p| p.open == 1.0 && !p.closing).unwrap_or(false) {
                    // Settled open state: wake instantly on mouse/input via QS_ALLINPUT and only
                    // check linger/window health at ~12 Hz (instead of 62.5 Hz busy waking).
                    let wait_ms = with(|p| if p.off_since.is_some() { 40 } else { 80 }).unwrap_or(80);
                    let _ = MsgWaitForMultipleObjectsEx(None, wait_ms, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
                } else {
                    let _ = windows::Win32::Graphics::Dwm::DwmFlush();
                    if let Some(rest) = std::time::Duration::from_millis(4).checked_sub(t.elapsed()) {
                        std::thread::sleep(rest);
                    }
                }
            }
        }
        });
    });
}

/// Render a representative Picker surface frame offscreen via D3D11 readback for `--verify-surfaces`.
pub fn render_offscreen_sample(out_dir: &Path) -> Result<SurfaceTelemetry, String> {
    let s = 1.5f32;
    let mon = RECT { left: 0, top: 0, right: 1920, bottom: 1080 };
    let anchor = RECT { left: 880, top: 980, right: 976, bottom: 1076 };
    let (_, pos, size, lay) = layout(2, s, anchor, mon, 0);
    let mut icon = Pixmap::new(64, 64).ok_or("Picker sample icon")?;
    icon.fill(Color::from_rgba8(64, 156, 255, 255));
    let mut still = Pixmap::new(lay.thumb.2.max(1.0) as u32, lay.thumb.3.max(1.0) as u32).ok_or("Picker still")?;
    still.fill(Color::from_rgba8(48, 54, 68, 255));
    let now = Instant::now();
    let mut p = Picker {
        hwnd: HWND::default(),
        cells: vec![
            Cell { hwnd: 1, title: "Code - main.rs".into(), text: None, thumb: None, src: (0, 0), still: Some(still), closing: None },
            Cell { hwnd: 2, title: "Terminal - PowerShell".into(), text: None, thumb: None, src: (0, 0), still: None, closing: None },
        ],
        icon: Some(icon),
        s,
        pos,
        size,
        lay,
        anchor,
        monitor: mon,
        side: 0,
        open: 1.0,
        closing: false,
        motion: false,
        hover: Some(Hit::Cell(0)),
        off_since: None,
        last: now,
        checked: now,
        dock: 0,
        gpu: Some(GpuSurface::new_offscreen("Picker", size.0, size.1).map_err(|e| format!("Picker offscreen init: {e}"))?),
        last_gpu_gen: 0,
        last_under: None,
        dl: GpuDrawList::new(),
        tag_seq: 1,
        last_dy: 0,
        drawn: false,
        thumbs_at: None,
        keep: None,
    };
    let mut under = Pixmap::new(size.0, size.1).ok_or("Picker sample under")?;
    under.fill(Color::from_rgba8(56, 66, 86, 255));
    if let Some(gpu) = p.gpu.as_mut() {
        let _ = gpu.upload_backdrop(1, &under);
        let _ = gpu.blur_backdrop(15.0 * s, true);
    }
    p.titles();
    p.populate_draw_list();
    let pm = p
        .gpu
        .as_mut()
        .unwrap()
        .render_offscreen(&mut p.dl, FrameOpts::default(), size.0, size.1)
        .map_err(|e| format!("Picker offscreen render: {e}"))?;
    if !GpuSurface::write_png(&pm, &out_dir.join("Picker.png")) {
        return Err("Picker write_png failed".into());
    }
    gpu_ui::snapshot_telemetry()
        .into_iter()
        .find(|t| t.name == "Picker")
        .ok_or_else(|| "Picker telemetry missing".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_picker_thread_that_ends_leaves_no_stale_handle() {
        let t = std::thread::spawn(|| {
            let _running = Running::new(HWND(0x5150 as *mut _));
            OPEN.store(true, Ordering::Relaxed);
            *KEY.lock().unwrap() = "chrome".into();
            assert!(running() && is_open() && open_for("chrome"));
            panic!("expected: the picker thread failing, under test");
        });
        assert!(t.join().is_err());
        assert!(!running() && !is_open() && !open_for("chrome"));

        let old = Running::new(HWND(0x10 as *mut _));
        let new = Running::new(HWND(0x20 as *mut _));
        drop(old);
        assert_eq!(HWND_PICK.load(Ordering::Relaxed), 0x20);
        drop(new);
        assert!(!running());
    }

    const MON: RECT = RECT { left: 0, top: 0, right: 1920, bottom: 1200 };

    fn icon_at(x: i32) -> RECT {
        RECT { left: x, top: 1000, right: x + 96, bottom: 1096 }
    }

    #[test]
    fn the_panel_sits_above_the_icon_centred_on_it() {
        let s = 1.5;
        let (n, pos, size, lay) = layout(3, s, icon_at(900), MON, 0);
        assert_eq!(n, 3);
        let (px, py, pw, ph) = lay.panel;
        let centre = pos.0 as f32 + px + pw / 2.0;
        assert!((centre - 948.0).abs() <= 1.0, "centre {centre}");
        let bottom = pos.1 as f32 + py + ph;
        assert!((bottom - (1000.0 - GAP * s)).abs() <= 1.0, "bottom {bottom}");
        assert!(px >= MARGIN * s && py >= MARGIN * s);
        assert!(px + pw + MARGIN * s <= size.0 as f32 + 1.0 && py + ph + MARGIN * s <= size.1 as f32 + 1.0);
        assert_eq!(lay.cell_w, (CELL_W * s).floor());
    }

    #[test]
    fn it_stays_on_the_screen_beside_an_icon_at_the_edge() {
        let s = 1.5;
        for x in [0, 1824] {
            let (_, pos, _, lay) = layout(4, s, icon_at(x), MON, 0);
            let left = pos.0 as f32 + lay.panel.0;
            assert!(left >= EDGE * s - 1.0, "left {left}");
            assert!(left + lay.panel.2 <= 1920.0 - EDGE * s + 1.0, "right {}", left + lay.panel.2);
        }
    }

    #[test]
    fn many_windows_shrink_the_cells_and_then_drop_out() {
        let s = 1.5;
        let (n, pos, _, lay) = layout(9, s, icon_at(900), MON, 0);
        assert_eq!(n, 9);
        assert!(lay.cell_w < CELL_W * s && lay.cell_w >= CELL_W * s * MIN_SHRINK);
        assert!(pos.0 as f32 + lay.panel.0 + lay.panel.2 <= 1920.0);
        assert!(lay.thumb.3 < THUMB_H * s);
        let (n, _, _, lay) = layout(40, s, icon_at(900), MON, 0);
        assert!(n < 40 && n >= 10, "n {n}");
        assert!(lay.cell_w >= (CELL_W * s * MIN_SHRINK).floor());
    }

    #[test]
    fn a_shorter_row_stays_inside_the_window_it_opened_in() {
        let s = 1.25;
        for x in [0, 300, 900, 1824] {
            let (_, pos, size, _) = layout(5, s, icon_at(x), MON, 0);
            let m = (MARGIN * s).ceil();
            for n in (1..5).rev() {
                let (_, _, _, lay) = layout(n, s, icon_at(x), MON, 0);
                let ((wx, wy), _) = place(lay.panel.2, lay.panel.3, m, s, icon_at(x), MON, 0);
                let (px, py) = ((wx - pos.0) as f32 + m, (wy - pos.1) as f32 + m);
                assert!(px >= 0.0 && py >= 0.0, "icon {x}, {n} cells: {px},{py}");
                assert!(px + lay.panel.2 <= size.0 as f32 && py + lay.panel.3 <= size.1 as f32, "icon {x}, {n} cells");
            }
        }
    }

    #[test]
    fn pictures_fit_their_box_and_are_never_enlarged() {
        assert_eq!(fit_box(10.0, 20.0, 200.0, 100.0, 2000.0, 500.0), (10.0, 45.0, 200.0, 50.0));
        assert_eq!(fit_box(0.0, 0.0, 200.0, 100.0, 500.0, 1000.0), (75.0, 0.0, 50.0, 100.0));
        assert_eq!(fit_box(0.0, 0.0, 200.0, 100.0, 80.0, 40.0), (60.0, 30.0, 80.0, 40.0));
        assert_eq!(fit_box(1.0, 2.0, 200.0, 100.0, 0.0, 0.0), (1.0, 2.0, 200.0, 100.0));
    }

    fn picker(n: usize, s: f32) -> Picker {
        picker_at(n, s, icon_at(900), 0)
    }

    fn picker_at(n: usize, s: f32, anchor: RECT, side: i8) -> Picker {
        let (_, pos, size, lay) = layout(n, s, anchor, MON, side);
        let now = Instant::now();
        let cells = (0..n)
            .map(|i| Cell { hwnd: 0, title: format!("Window {} - a rather long title to cut short", i + 1), text: None, thumb: None, src: (0, 0), still: None, closing: None })
            .collect();
        Picker {
            hwnd: HWND::default(), cells, icon: None, s, pos, size, lay, anchor, monitor: MON, side,
            open: 1.0, closing: false, motion: true, hover: None, off_since: None, last: now, checked: now, dock: 0,
            gpu: None, last_gpu_gen: 0, last_under: None, dl: GpuDrawList::new(), tag_seq: 0, last_dy: 0, drawn: false, thumbs_at: None, keep: None,
        }
    }

    #[test]
    fn the_way_from_a_side_dock_icon_to_its_previews_keeps_them_open() {
        for (side, icon) in [(1i8, RECT { left: 4, top: 500, right: 100, bottom: 596 }), (-1, RECT { left: 1820, top: 500, right: 1916, bottom: 596 })] {
            let p = picker_at(3, 1.5, icon, side);
            let (px, py, pw, ph) = p.lay.panel;
            let (px, py) = (px + p.pos.0 as f32, py + p.pos.1 as f32);
            let mid_y = (icon.top + icon.bottom) / 2;
            let (from, to) = if side > 0 { (icon.right as f32, px) } else { (px + pw, icon.left as f32) };
            assert!(to > from, "side {side}: the panel overlaps the icon");
            for k in 0..=10 {
                let x = from + (to - from) * k as f32 / 10.0;
                assert!(p.pointer_near(POINT { x: x as i32, y: mid_y }), "side {side}: closes at x {x} on the way");
            }
            let corner_y = (py + ph - 4.0) as i32;
            assert!(p.pointer_near(POINT { x: ((from + to) / 2.0) as i32, y: corner_y.min(mid_y + 150) }), "side {side}: diagonal");
            assert!(!p.pointer_near(POINT { x: ((from + to) / 2.0) as i32, y: (py - 200.0) as i32 }), "side {side}: far away");
        }
    }

    #[test]
    fn closing_the_last_preview_does_not_close_the_picker_under_the_pointer() {
        let mut p = picker(3, 1.5);
        let (bx, by) = p.close_centre(2);
        let at = POINT { x: p.pos.0 + bx as i32, y: p.pos.1 + by as i32 };
        assert!(p.pointer_near(at));
        p.cells.pop();
        p.relayout();
        assert_eq!(p.cells.len(), 2);
        let (px, _, pw, _) = p.lay.panel;
        assert!((at.x as f32) > p.pos.0 as f32 + px + pw + 14.0 * p.s, "the panel still reaches the pointer");
        assert!(p.pointer_near(at), "the picker would close under a resting pointer");
        assert!(!p.pointer_near(POINT { x: 300, y: 1050 }));
    }

    #[test]
    fn the_close_button_is_hit_apart_from_its_cell() {
        let p = picker(3, 1.5);
        for i in 0..3 {
            let (cx, cy) = p.cell_origin(i);
            assert_eq!(p.hit(cx + 20.0, cy + p.lay.cell_h / 2.0), Some(Hit::Cell(i)));
            let (bx, by) = p.close_centre(i);
            assert_eq!(p.hit(bx, by), Some(Hit::Close(i)));
            assert_eq!(p.hit(bx - 40.0, by), Some(Hit::Cell(i)));
        }
        let (px, py, _, _) = p.lay.panel;
        assert_eq!(p.hit(px + 2.0, py + 2.0), None);
        assert_eq!(p.hit(2.0, 2.0), None);
    }

    #[test]
    fn the_way_down_to_the_dock_keeps_it_open() {
        let p = picker(3, 1.5);
        let (px, py, pw, ph) = p.lay.panel;
        let on_panel = POINT { x: p.pos.0 + (px + pw / 2.0) as i32, y: p.pos.1 + (py + ph / 2.0) as i32 };
        assert!(p.pointer_near(on_panel));
        assert!(p.pointer_near(POINT { x: 948, y: 995 }));
        assert!(p.pointer_near(POINT { x: 948, y: 1050 }));
        assert!(!p.pointer_near(POINT { x: 300, y: 1050 }));
        assert!(!p.pointer_near(POINT { x: 948, y: p.pos.1 - 60 }));
    }

    #[test]
    fn picker_offscreen_gpu_render_succeeds() {
        let dir = std::env::temp_dir().join(format!("macdock_picker_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let tele = render_offscreen_sample(&dir).expect("picker render_offscreen_sample");
        assert_eq!(tele.backend, "d3d11_dcomp");
        assert!(tele.frames_presented >= 1);
        assert!(dir.join("Picker.png").is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
