//! Window picker: resting on a dock icon whose app has two or more windows shows them in a row above the
//! icon, the Windows taskbar's previews in the dock's own glass. Each has its title, a live picture (DWM draws
//! the window itself into the panel, so a video keeps playing in it) and a close button. A click brings that
//! window up (through the dock, so a minimized one comes out of the icon with the genie); the × or a middle
//! click closes just that window and the row closes up around it. The picker goes away once the pointer has
//! been off the panel, the icon and the way between them for a moment.
//!
//! Its own thread and window (layered, topmost, never activates), like the fan and the switcher: the screen
//! capture and blur for the glass and reading a minimized window's saved picture stay off the dock's frame loop.

use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::Mutex;
use std::time::Instant;

use tiny_skia::{Color, FillRule, FilterQuality, Mask, Paint, Pixmap, PixmapMut, PixmapPaint, Stroke, Transform};
use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DwmQueryThumbnailSourceSize, DwmRegisterThumbnail, DwmUnregisterThumbnail, DwmUpdateThumbnailProperties, DWM_THUMBNAIL_PROPERTIES,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::gfx::{self, Font, Surface};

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
    if gfx::measure(title, font).0 as f32 <= room {
        return title.to_string();
    }
    let mut chars: Vec<char> = title.chars().collect();
    while !chars.is_empty() {
        chars.pop();
        let s: String = chars.iter().collect::<String>().trim_end().to_string() + "…";
        if gfx::measure(&s, font).0 as f32 <= room {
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

fn post(msg: u32) {
    let h = HWND_PICK.load(Ordering::Relaxed);
    if h != 0 {
        unsafe {
            let _ = PostMessageW(HWND(h as *mut _), msg, WPARAM(0), LPARAM(0));
        }
    }
}

/// The picker's thread is up and has its window. False before it starts and after it ends: the dock then shows
/// the fan instead.
pub fn running() -> bool {
    HWND_PICK.load(Ordering::Relaxed) != 0
}

/// Held by the picker's thread for as long as its window exists. However the thread ends (a WM_QUIT, a failed
/// GetMessage, or a panic in a build that unwinds), dropping it clears what the rest of the dock reads about the
/// picker: HWND_PICK no longer names a window Windows has destroyed with the thread (and may hand to another
/// window), and a picker that was up no longer counts as open (that would keep an auto-hiding dock up).
struct Running(isize);

impl Running {
    fn new(hwnd: HWND) -> Self {
        HWND_PICK.store(hwnd.0 as isize, Ordering::Relaxed);
        Running(hwnd.0 as isize)
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        // only if the handle is still this thread's own
        if HWND_PICK.compare_exchange(self.0, 0, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
            OPEN.store(false, Ordering::Relaxed);
            // a panic may have left these locked mid-update: they are cleared either way
            KEY.lock().unwrap_or_else(|e| e.into_inner()).clear();
            *PENDING.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
    }
}

/// Show this app's windows (replaces a picker already up).
pub fn show(r: Request) {
    if HWND_PICK.load(Ordering::Relaxed) == 0 {
        return;
    }
    *KEY.lock().unwrap() = r.key.clone();
    *PENDING.lock().unwrap() = Some(r);
    OPEN.store(true, Ordering::Relaxed);
    post(WM_PICK_SHOW);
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
    text: Option<(u32, Pixmap)>,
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
    /// what was on the screen under the window when it opened, blurred: what the glass shows
    under: Option<Pixmap>,
    /// shadow and glass panel for the current layout
    glass: Option<Pixmap>,
    open: f32, // 0..1
    closing: bool,
    motion: bool,
    hover: Option<Hit>,
    off_since: Option<Instant>,
    last: Instant,
    checked: Instant,
    dock: isize,
    surface: Option<Surface>,
    drawn: bool,
    /// the opacity and layout the DWM thumbnails were last given
    thumbs_at: Option<(u8, Layout, usize)>,
    /// where the panel was (screen px) before a window was closed from it. The row closes up towards the icon, which
    /// can take it out from under the pointer (the last preview's close button always does): while the pointer
    /// stays where the panel was, the picker stays open for the next pick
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

fn paint_rgba(r: u8, g: u8, b: u8, a: u8) -> Paint<'static> {
    let mut p = Paint::default();
    p.set_color(Color::from_rgba8(b, g, r, a)); // BGRA surfaces
    p.anti_alias = true;
    p
}

fn hwnd_of(h: isize) -> HWND {
    HWND(h as *mut _)
}

/// How many windows fit, and the row laid out for them: the window (screen px, with room for the shadow) and
/// the panel, cells and picture boxes inside it. The panel sits above the icon, centred on it, kept on the
/// screen; cells shrink (to MIN_SHRINK) before windows are left out.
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

/// A panel of this size above the icon: the window's place on screen with `m` px around the panel, and the
/// panel's corner inside it.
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
    (((left - m).round() as i32, (top - m) as i32), (m, m))
}

/// A box of `bw` x `bh` at (`bx`, `by`) with a `sw` x `sh` picture fitted into it: centred, shrunk to fit, never
/// enlarged (a small window stays sharp at its own size).
fn fit_box(bx: f32, by: f32, bw: f32, bh: f32, sw: f32, sh: f32) -> (f32, f32, f32, f32) {
    if sw <= 0.0 || sh <= 0.0 {
        return (bx, by, bw, bh);
    }
    let k = (bw / sw).min(bh / sh).min(1.0);
    let (w, h) = ((sw * k).round().max(1.0), (sh * k).round().max(1.0));
    (bx + ((bw - w) / 2.0).round(), by + ((bh - h) / 2.0).round(), w, h)
}

/// Shadow and frosted dark glass for the panel: what was on screen there, blurred hard (`under`, the size of the
/// window), or plain dark glass without it.
fn build_glass(under: Option<&Pixmap>, size: (u32, u32), s: f32, panel: (f32, f32, f32, f32)) -> Option<Pixmap> {
    let (w, h) = size;
    let mut pm = Pixmap::new(w, h)?;
    let (x, y, pw, ph) = panel;
    let r = RADIUS * s;
    if let Some((sh, ox, oy)) = gfx::rrect_shadow(x, y + 7.0 * s, pw, ph, r, 16.0 * s, (0, 0, 0, 0x66)) {
        pm.draw_pixmap(ox as i32, oy as i32, sh.as_ref(), &PixmapPaint::default(), Transform::identity(), None);
    }
    let flat;
    let under = match under.filter(|u| (u.width(), u.height()) == size) {
        Some(u) => u,
        None => {
            let mut p = Pixmap::new(w, h)?;
            p.fill(Color::from_rgba8(0x30, 0x30, 0x30, 0xFF));
            flat = p;
            &flat
        }
    };
    let (g, gx, gy) = gfx::panel_glass(under,x,y,pw,ph,r,12.*s)?;
    // the shadow shows only around the panel: clear what is under the glass before putting it down
    if let Some(p) = gfx::rrect(x, y, pw, ph, r) {
        let mut clear = Paint::default();
        clear.anti_alias = true;
        clear.blend_mode = tiny_skia::BlendMode::Clear;
        pm.fill_path(&p, &clear, FillRule::Winding, Transform::identity(), None);
    }
    pm.draw_pixmap(gx, gy, g.as_ref(), &PixmapPaint::default(), Transform::identity(), None);
    gfx::panel_sheen(&mut pm.as_mut(),x,y,pw,ph,r);
    gfx::dock_edge(&mut pm.as_mut(),Transform::identity(),(x,y,pw,ph),r,1.);
    Some(pm)
}

/// A picture cut to a rounded box of `w` x `h`: covered from the top (a window's title bar shows), shrunk by
/// area averaging so small text stays readable.
fn still_for(pic: Pixmap, w: u32, h: u32, r: f32) -> Option<Pixmap> {
    let (w, h) = (w.max(1), h.max(1));
    let (bx, by, bw, bh) = fit_box(0.0, 0.0, w as f32, h as f32, pic.width() as f32, pic.height() as f32);
    let pic = gfx::shrink(pic, bw as u32);
    let fitted = if (pic.width(), pic.height()) == (bw as u32, bh as u32) { pic } else { gfx::resize_area(&pic, bw as u32, bh as u32)? };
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
        // one already up goes first, and off the screen: the glass is made from what is on screen under it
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
        (self.s, self.motion, self.dock, self.anchor, self.monitor, self.icon, self.side) = (s, r.motion, r.dock, r.anchor, r.monitor, r.icon, r.side);
        let wins: Vec<(isize, String)> = r.wins.into_iter().filter(|(h, _)| unsafe { IsWindow(hwnd_of(*h)) }.as_bool()).collect();
        if wins.is_empty() {
            self.finish();
            return;
        }
        let (n, pos, size, lay) = layout(wins.len(), s, self.anchor, self.monitor, self.side);
        (self.pos, self.size, self.lay) = (pos, size, lay);
        self.under = gfx::capture_screen(pos.0, pos.1, size.0, size.1).map(|mut p| {
            gfx::blur(&mut p, 30.0 * s);
            p
        });
        self.cells = wins
            .into_iter()
            .take(n)
            .map(|(hwnd, title)| Cell { hwnd, title, text: None, thumb: None, src: (0, 0), still: None, closing: None })
            .collect();
        for i in 0..self.cells.len() {
            self.picture(i);
        }
        self.glass = build_glass(self.under.as_ref(), size, s, lay.panel);
        self.surface = Surface::new(size.0, size.1);
        self.open = if self.motion { 0.0 } else { 1.0 };
        (self.closing, self.hover, self.off_since, self.drawn) = (false, None, None, false);
        self.keep = None;
        self.last = Instant::now();
        self.checked = self.last;
        self.render();
        self.sync_thumbs();
        unsafe {
            let _ = SetWindowPos(self.hwnd, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW);
        }
        // from here the thread's loop ticks once per screen refresh until finish() empties the cells
    }

    /// Give cell i its picture: DWM's live one while the window is on screen, else the snapshot the genie saved
    /// when it was minimized (DWM has only the minimized window's title-bar stub to show for it).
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

    /// Where DWM draws cell i's window, window px.
    fn thumb_rect(&self, i: usize) -> (f32, f32, f32, f32) {
        let (cx, cy) = self.cell_origin(i);
        let (tx, ty, tw, th) = self.lay.thumb;
        let (sw, sh) = self.cells[i].src;
        fit_box(cx + tx, cy + ty, tw, th, sw as f32, sh as f32)
    }

    /// The panel's opacity now: fading in as it opens, out as it closes.
    fn alpha(&self) -> u8 {
        (ease_out(self.open) * 255.0).round() as u8
    }

    /// Tell DWM where the live pictures go and how opaque they are (they are drawn over our own pixels, so they
    /// fade and move with the panel only if told to).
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
                rcDestination: RECT { left: x as i32, top: y as i32, right: (x + w) as i32, bottom: (y + h) as i32 },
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
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_HIDE);
        }
        self.drop_thumbs();
        self.cells.clear();
        (self.surface, self.glass, self.under, self.icon) = (None, None, None, None);
        self.closing = false;
        // a newer request may already be waiting to be shown
        if PENDING.lock().unwrap().is_none() {
            OPEN.store(false, Ordering::Relaxed);
        }
    }

    /// The pointer is on the panel, on the icon, or on the way from one to the other. The icon shrinks back to
    /// its resting size once the pointer has left it for the panel, so the way reaches down to the dock itself.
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
        // the way from the icon to the panel: up from a bottom dock, sideways from a left or right one
        let lane = 28.0 * s;
        let (top, bottom) = ((a.top as f32 - lane).min(py), (a.bottom as f32 + lane).max(py + ph));
        match self.side {
            1 => x >= a.left as f32 - 12.0 * s && x <= px && y >= top && y <= bottom,
            -1 => x >= px + pw && x <= a.right as f32 + 12.0 * s && y >= top && y <= bottom,
            _ => x >= a.left as f32 - lane && x <= a.right as f32 + lane && y >= py + ph && y <= a.bottom as f32 + 12.0 * s,
        }
    }

    /// Look at the windows again: one that is gone leaves the row (the dock is told, the panel closes up), one
    /// that was minimized or restored changes its picture, a title that changed is drawn again.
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
                self.cells[i].closing = None; // it is staying (asked to save, most likely)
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

    /// The row got shorter: the same cells in a narrower panel, in the same window (so the glass still has the
    /// screen behind it to show).
    fn relayout(&mut self) {
        let (_, _, _, lay) = layout(self.cells.len(), self.s, self.anchor, self.monitor, self.side);
        let m = (MARGIN * self.s).ceil();
        let ((wx, wy), _) = place(lay.panel.2, lay.panel.3, m, self.s, self.anchor, self.monitor, self.side);
        // the new panel, in the window as it stands
        let panel = ((wx - self.pos.0) as f32 + m, (wy - self.pos.1) as f32 + m, lay.panel.2, lay.panel.3);
        let fits = panel.0 >= 0.0 && panel.1 >= 0.0 && panel.0 + panel.2 <= self.size.0 as f32 && panel.1 + panel.3 <= self.size.1 as f32;
        if !fits || lay.cell_w != self.lay.cell_w {
            // cells that had been shrunk to fit grow back: a new window, with the screen behind it read again
            let wins: Vec<(isize, String)> = self.cells.iter().map(|c| (c.hwnd, c.title.clone())).collect();
            let r = Request {
                key: KEY.lock().unwrap().clone(), wins, icon: self.icon.take(), anchor: self.anchor, monitor: self.monitor,
                scale: self.s, motion: false, dock: self.dock, side: self.side,
            };
            let motion = self.motion;
            self.start(r);
            self.motion = motion;
            return;
        }
        let (ox, oy, ow, oh) = self.lay.panel;
        self.keep.get_or_insert((ox + self.pos.0 as f32, oy + self.pos.1 as f32, ow, oh));
        self.lay = Layout { panel, ..lay };
        self.glass = build_glass(self.under.as_ref(), self.size, self.s, panel);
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
            // once the pointer has left where the panel used to be, that place no longer counts
            if self.keep.is_some_and(|(kx, ky, kw, kh)| !(p.x as f32 >= kx && p.x as f32 <= kx + kw && p.y as f32 >= ky && p.y as f32 <= ky + kh)) {
                self.keep = None;
            }
            if self.pointer_near(p) {
                self.off_since = None;
            } else if self.off_since.get_or_insert(now).elapsed().as_secs_f32() > LINGER_SECS {
                self.close();
            }
        }
        let hover = if self.closing || self.open < 0.6 { None } else { self.hit((p.x - self.pos.0) as f32, (p.y - self.pos.1) as f32) };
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
        let Some(mut sf) = self.surface.take() else { return };
        if !self.drawn {
            self.titles();
            self.paint(&mut sf.pixmap());
            self.drawn = true;
        }
        // it rises into place as it fades in
        let dy = ((1.0 - ease_out(self.open)) * RISE * self.s).round() as i32;
        sf.present_alpha(self.hwnd, self.pos.0, self.pos.1 + dy, self.alpha());
        self.surface = Some(sf);
    }

    /// Rasterize the titles that are missing or were cut for another cell width.
    fn titles(&mut self) {
        let s = self.s;
        let font = Font { face: gfx::ui_face(), px: (12.0 * s).round() as i32, weight: 500 };
        let room = self.lay.cell_w - (2.0 * CELL_PAD + 2.0 * CLOSE_R + 8.0) * s;
        let key = self.lay.cell_w as u32;
        for c in &mut self.cells {
            if c.text.as_ref().is_some_and(|t| t.0 == key) {
                continue;
            }
            c.text = gfx::smooth_text(&fit(c.title.trim(), Font { px: font.px * 2, ..font }, room * 2.0), font).map(|p| (key, p));
        }
    }

    fn paint(&self, pm: &mut PixmapMut) {
        let s = self.s;
        match self.glass.as_ref().filter(|g| (g.width(), g.height()) == (pm.width(), pm.height())) {
            Some(g) => pm.data_mut().copy_from_slice(g.data()),
            None => pm.fill(Color::TRANSPARENT),
        }
        let id = Transform::identity();
        for (i, c) in self.cells.iter().enumerate() {
            let (cx, cy) = self.cell_origin(i);
            let hovered = matches!(self.hover, Some(Hit::Cell(h)) | Some(Hit::Close(h)) if h == i);
            let fade = if c.closing.is_some() { 0.4 } else { 1.0 };
            if hovered {
                if let Some(p) = gfx::rrect(cx + 1.0, cy + 1.0, self.lay.cell_w - 2.0, self.lay.cell_h - 2.0, CELL_R * s) {
                    pm.fill_path(&p, &paint_rgba(255, 255, 255, 0x2B), FillRule::Winding, id, None);
                }
            }
            if let Some((_, t)) = &c.text {
                let ty = cy + CELL_PAD * s + (HEAD_H * s - t.height() as f32) / 2.0;
                let pp = PixmapPaint { opacity: fade, ..Default::default() };
                pm.draw_pixmap((cx + (CELL_PAD + 3.0) * s).round() as i32, ty.round() as i32, t.as_ref(), &pp, id, None);
            }
            if hovered {
                // the close button: red under the pointer, as in a title bar
                let (bx, by) = self.close_centre(i);
                let on = self.hover == Some(Hit::Close(i));
                if let Some(circle) = tiny_skia::PathBuilder::from_circle(bx, by, CLOSE_R * s) {
                    let fill = if on { paint_rgba(0xFF, 0x45, 0x3A, 0xFF) } else { paint_rgba(255, 255, 255, 0x33) };
                    pm.fill_path(&circle, &fill, FillRule::Winding, id, None);
                }
                let d = 3.3 * s;
                let mut cross = tiny_skia::PathBuilder::new();
                cross.move_to(bx - d, by - d);
                cross.line_to(bx + d, by + d);
                cross.move_to(bx - d, by + d);
                cross.line_to(bx + d, by - d);
                if let Some(cross) = cross.finish() {
                    let st = Stroke { width: 1.4 * s, line_cap: tiny_skia::LineCap::Round, ..Default::default() };
                    pm.stroke_path(&cross, &paint_rgba(255, 255, 255, if on { 0xFF } else { 0xE6 }), &st, id, None);
                }
            }
            // the picture box: DWM draws the live window over it; a minimized window's snapshot, or the app's
            // icon when there is neither, is drawn here
            let (tx, ty, tw, th) = self.lay.thumb;
            let (bx, by) = (cx + tx, cy + ty);
            if c.thumb.is_some() {
                let (x, y, w, h) = self.thumb_rect(i);
                // a hairline frame the live picture sits in (it has square corners; this keeps its edge crisp)
                if let Some(p) = gfx::rrect(x - 1.0, y - 1.0, w + 2.0, h + 2.0, 2.0 * s) {
                    pm.fill_path(&p, &paint_rgba(0, 0, 0, 0x55), FillRule::Winding, id, None);
                }
                continue;
            }
            match &c.still {
                Some(p) => {
                    let pp = PixmapPaint { opacity: 0.92 * fade, ..Default::default() };
                    pm.draw_pixmap(bx.round() as i32, by.round() as i32, p.as_ref(), &pp, id, None);
                }
                None => {
                    if let Some(p) = gfx::rrect(bx, by, tw, th, 6.0 * s) {
                        pm.fill_path(&p, &paint_rgba(0, 0, 0, 0x4D), FillRule::Winding, id, None);
                    }
                    if let Some(ic) = &self.icon {
                        let side = th * 0.5;
                        let k = side / ic.width().max(ic.height()) as f32;
                        let t = Transform::from_row(k, 0.0, 0.0, k, bx + (tw - ic.width() as f32 * k) / 2.0, by + (th - ic.height() as f32 * k) / 2.0);
                        let pp = PixmapPaint { opacity: fade, quality: FilterQuality::Bicubic, ..Default::default() };
                        pm.draw_pixmap(0, 0, ic.as_ref(), &pp, t, None);
                    }
                }
            }
        }
    }

    /// A click (left: `close` false, wheel button: true) at a window point.
    fn click(&mut self, x: f32, y: f32, close: bool) {
        if self.closing || self.cells.is_empty() {
            return;
        }
        match (self.hit(x, y), close) {
            (Some(Hit::Close(i)), _) | (Some(Hit::Cell(i)), true) => {
                // WM_CLOSE, as its own close button sends: an app with unsaved work asks first, and then stays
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

/// Start the picker's thread: its window and a message loop.
pub fn start() {
    let _ = std::thread::Builder::new().name("picker".into()).spawn(|| unsafe {
        // a minimized window's snapshot is decoded with WIC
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
            WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST,
            w!("MacDockPicker"), w!("MacDock Window Picker"), WS_POPUP, 0, 0, 1, 1, HWND::default(), HMENU::default(), hinst, None,
        ) else {
            return;
        };
        let now = Instant::now();
        STATE.with(|st| {
            *st.borrow_mut() = Some(Picker {
                hwnd, cells: Vec::new(), icon: None, s: 1.0, pos: (0, 0), size: (1, 1), lay: Layout::default(), anchor: RECT::default(),
                monitor: RECT::default(), side: 0, under: None, glass: None, open: 0.0, closing: false, motion: true, hover: None, off_since: None,
                last: now, checked: now, dock: 0, surface: None, drawn: false, thumbs_at: None, keep: None,
            })
        });
        let _running = Running::new(hwnd); // until this thread ends, however it ends
        let open = || with(|p| !p.cells.is_empty()).unwrap_or(false);
        let mut msg = MSG::default();
        loop {
            if !open() {
                // closed: sleep until asked to show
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
                // one step per screen refresh, as the fan does
                let t = Instant::now();
                if with(|p| p.closing || p.open < 1.0 || t.duration_since(p.last).as_millis() >= 12).unwrap_or(false) {
                    with(|p| p.tick());
                }
                if with(|p| p.open == 1.0 && !p.closing).unwrap_or(false) {
                    let _ = MsgWaitForMultipleObjectsEx(None, 16, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
                } else {
                    let _ = windows::Win32::Graphics::Dwm::DwmFlush();
                }
                // no compositor wait (screen off, remote session): don't spin
                if let Some(rest) = std::time::Duration::from_millis(4).checked_sub(t.elapsed()) {
                    std::thread::sleep(rest);
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_picker_thread_that_ends_leaves_no_stale_handle() {
        // the thread fails while the picker is up (tests unwind; a release build aborts the whole dock instead)
        let t = std::thread::spawn(|| {
            let _running = Running::new(HWND(0x5150 as *mut _));
            OPEN.store(true, Ordering::Relaxed);
            *KEY.lock().unwrap() = "chrome".into();
            assert!(running() && is_open() && open_for("chrome"));
            panic!("expected: the picker thread failing, under test");
        });
        assert!(t.join().is_err());
        assert!(!running() && !is_open() && !open_for("chrome"));

        // an ordinary end clears it too, and an older thread's end leaves a newer thread's handle alone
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
        // centred on the icon's middle, its bottom GAP above the icon's top
        let centre = pos.0 as f32 + px + pw / 2.0;
        assert!((centre - 948.0).abs() <= 1.0, "centre {centre}");
        let bottom = pos.1 as f32 + py + ph;
        assert!((bottom - (1000.0 - GAP * s)).abs() <= 1.0, "bottom {bottom}");
        // the window holds the panel with the shadow's margin all round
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
        // nine cells do not fit 1920 px at full size (9 x 312): they shrink, all nine stay
        let (n, pos, _, lay) = layout(9, s, icon_at(900), MON, 0);
        assert_eq!(n, 9);
        assert!(lay.cell_w < CELL_W * s && lay.cell_w >= CELL_W * s * MIN_SHRINK);
        assert!(pos.0 as f32 + lay.panel.0 + lay.panel.2 <= 1920.0);
        // the picture box shrinks with the cell
        assert!(lay.thumb.3 < THUMB_H * s);
        // far too many: the cells stop at half size and the rest are left out
        let (n, _, _, lay) = layout(40, s, icon_at(900), MON, 0);
        assert!(n < 40 && n >= 10, "n {n}");
        assert!(lay.cell_w >= (CELL_W * s * MIN_SHRINK).floor());
    }

    #[test]
    fn a_shorter_row_stays_inside_the_window_it_opened_in() {
        // closing windows one by one: the narrower panel always lies within the first window, so the glass keeps
        // the screen capture it was made from (relayout relies on this)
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
        // a wide window: full width, centred vertically
        assert_eq!(fit_box(10.0, 20.0, 200.0, 100.0, 2000.0, 500.0), (10.0, 45.0, 200.0, 50.0));
        // a tall one: full height, centred horizontally
        assert_eq!(fit_box(0.0, 0.0, 200.0, 100.0, 500.0, 1000.0), (75.0, 0.0, 50.0, 100.0));
        // smaller than the box: its own size, in the middle
        assert_eq!(fit_box(0.0, 0.0, 200.0, 100.0, 80.0, 40.0), (60.0, 30.0, 80.0, 40.0));
        // no size known: the whole box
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
            hwnd: HWND::default(), cells, icon: None, s, pos, size, lay, anchor, monitor: MON, side, under: None, glass: None,
            open: 1.0, closing: false, motion: true, hover: None, off_since: None, last: now, checked: now, dock: 0, surface: None,
            drawn: false, thumbs_at: None, keep: None,
        }
    }

    #[test]
    fn the_way_from_a_side_dock_icon_to_its_previews_keeps_them_open() {
        // a left dock: the panel opens to the right of the icon, the pointer crosses the gap sideways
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
            // a diagonal towards the panel's far corner stays inside too
            let corner_y = (py + ph - 4.0) as i32;
            assert!(p.pointer_near(POINT { x: ((from + to) / 2.0) as i32, y: corner_y.min(mid_y + 150) }), "side {side}: diagonal");
            // far above the icon, off the panel, is away
            assert!(!p.pointer_near(POINT { x: ((from + to) / 2.0) as i32, y: (py - 200.0) as i32 }), "side {side}: far away");
        }
    }

    #[test]
    fn closing_the_last_preview_does_not_close_the_picker_under_the_pointer() {
        let mut p = picker(3, 1.5);
        // the pointer on the third preview's close button
        let (bx, by) = p.close_centre(2);
        let at = POINT { x: p.pos.0 + bx as i32, y: p.pos.1 + by as i32 };
        assert!(p.pointer_near(at));
        // that window closes: the row closes up to two, centred on the icon, and is no longer under the pointer
        p.cells.pop();
        p.relayout();
        assert_eq!(p.cells.len(), 2);
        let (px, _, pw, _) = p.lay.panel;
        assert!((at.x as f32) > p.pos.0 as f32 + px + pw + 14.0 * p.s, "the panel still reaches the pointer");
        assert!(p.pointer_near(at), "the picker would close under a resting pointer");
        // elsewhere outside the new panel is still away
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
            // the title beside the button still picks the window
            assert_eq!(p.hit(bx - 40.0, by), Some(Hit::Cell(i)));
        }
        // the panel's own padding, and the shadow's margin, are nobody's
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
        // straight down from the panel to the icon, and on the icon
        assert!(p.pointer_near(POINT { x: 948, y: 995 }));
        assert!(p.pointer_near(POINT { x: 948, y: 1050 }));
        // off to the side at the dock's height, or far above the panel: away
        assert!(!p.pointer_near(POINT { x: 300, y: 1050 }));
        assert!(!p.pointer_near(POINT { x: 948, y: p.pos.1 - 60 }));
    }
}
