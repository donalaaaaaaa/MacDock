//! Menu bar extras (port of Flyout.cs): a dark rounded panel that drops from a menu bar item, takes focus while
//! open (so the Wi-Fi password field gets keys) and closes on Esc or when anything else is clicked.
//!
//! The panels draw themselves immediate-mode: every redraw a `Content` paints into a `Ui` and names the
//! clickable spots it drew, so hit-testing always matches what is on screen.

use std::collections::HashMap;

#[cfg(test)]
use tiny_skia::PixmapPaint;
use tiny_skia::{Color, FillRule, LineCap, Paint, Pixmap, Stroke, Transform};
use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{SetFocus, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::gfx::{self, Font};
use crate::gpu_ui::{self, FrameOpts, GpuDrawList, GpuSurface, PlateSpec, PlateStyle};
use crate::{push, Ev};

pub const MARGIN: f32 = 13.0; // shadow room around the panel
const PANEL_FILL: (u8, u8, u8, u8) = (0x1C, 0x1C, 0x1F, 0xF2);
pub const ACCENT: (u8, u8, u8) = (0x0A, 0x84, 0xFF);
pub const ACCENT4: (u8, u8, u8, u8) = (0x0A, 0x84, 0xFF, 0xFF);
const WM_MOUSELEAVE: u32 = 0x02A3;
pub const WM_FLY_DATA: u32 = WM_APP + 30;
const TIMER_TICK: usize = 1;
const TIMER_TRAY_MENU: usize = 0x55ae;
const TIMER_EXIT:usize=0x55ad;

struct Exit {
    hwnd: HWND,
    kind: crate::menubar::Extra,
    began: std::time::Instant,
    opacity: f32,
    gpu: Option<GpuSurface>,
}
thread_local! {
    static EXIT: std::cell::RefCell<Option<Exit>> = const { std::cell::RefCell::new(None) };
    static HIT_BOUNDS: std::cell::RefCell<HashMap<isize, (i32, i32, i32, i32)>> = Default::default();
    static TEX_SIZES: std::cell::RefCell<HashMap<u64, (u32, u32)>> = Default::default();
}

pub(crate) fn nchittest_client(rect: (i32, i32, i32, i32), cx: i32, cy: i32) -> bool {
    cx >= rect.0 && cx < rect.2 && cy >= rect.1 && cy < rect.3
}

fn record_tex_size(key: u64, w: u32, h: u32) {
    TEX_SIZES.with(|m| {
        let mut m = m.borrow_mut();
        if m.len() >= 1024 {
            let drop_n = m.len() / 2;
            let keys: Vec<u64> = m.keys().take(drop_n).copied().collect();
            for k in keys {
                m.remove(&k);
            }
        }
        m.insert(key, (w, h));
    });
}

fn remaining(e: &Exit) -> f32 {
    1. - gfx::reveal(e.began.elapsed().as_secs_f32() * 1000. / PANEL_OUT_MS as f32)
}

fn resume_time(alpha: f32) -> f32 {
    let (mut lo, mut hi) = (0., 1.);
    for _ in 0..14 {
        let mid = (lo + hi) * 0.5;
        if gfx::reveal(mid) < alpha { lo = mid; } else { hi = mid; }
    }
    lo * PANEL_IN_MS
}

#[test]
fn interrupted_reveal_preserves_opacity() {
    for step in 0..=100 {
        let alpha = step as f32 / 100.;
        assert!((gfx::reveal(resume_time(alpha) / PANEL_IN_MS) - alpha).abs() < 0.001);
    }
}

// Remove the retiring window before capturing glass for its successor.
// Never retain a bitmap, worker or delayed HWND post across panel switches.
pub(crate) fn finish_exit(next: Option<crate::menubar::Extra>) -> f32 {
    let Some(mut e) = EXIT.with(|c| c.borrow_mut().take()) else { return 0. };
    let resume = if Some(e.kind) == next && !e.kind.centred() {
        resume_time(e.opacity * remaining(&e))
    } else { 0. };
    if let Some(g) = e.gpu.as_mut() {
        g.release_transient();
    }
    drop(e.gpu);
    unsafe {
        let _ = KillTimer(e.hwnd, TIMER_EXIT);
        let _ = DestroyWindow(e.hwnd);
    }
    resume
}

fn exit_opacity(initial_opacity: f32, elapsed_ms: f32) -> f32 {
    let rem = (1.0 - gfx::reveal((elapsed_ms / PANEL_OUT_MS as f32).clamp(0.0, 1.0))).clamp(0.0, 1.0);
    (initial_opacity * rem).clamp(0.0, 1.0)
}

fn fade_tick(h: HWND) {
    let done = EXIT.with(|c| {
        let mut b = c.borrow_mut();
        let Some(e) = b.as_mut().filter(|e| e.hwnd == h) else { return None };
        let opacity = exit_opacity(e.opacity, e.began.elapsed().as_secs_f32() * 1000.0);
        if opacity <= 0. || !motion() {
            Some(true)
        } else {
            if let Some(g) = e.gpu.as_mut() {
                let _ = g.set_opacity(opacity);
            }
            Some(false)
        }
    });
    if done == Some(true) {
        finish_exit(None);
    }
}
/// a panel under the menu bar: fade and grow in, fade out
const PANEL_IN_MS: f32 = 170.0;
const PANEL_OUT_MS: u64 = 140;
/// a glass window (the Apps window): springs up from 90% as it fades in
const GLASS_IN_MS: f32 = 260.0;
/// the glass window's corners
pub(crate) const GLASS_R: f32 = 26.0;

/// false while Reduce motion is on: panels appear and go at once.
static MOTION: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

pub fn set_motion(on: bool) {
    MOTION.store(on, std::sync::atomic::Ordering::Relaxed);
}

pub fn motion() -> bool {
    MOTION.load(std::sync::atomic::Ordering::Relaxed)
}

thread_local! {
    static LAST_COMPACT: std::cell::Cell<Option<std::time::Instant>> = const {std::cell::Cell::new(None)};
    static PANEL_CLOSED: std::cell::Cell<Option<std::time::Instant>> = const {std::cell::Cell::new(None)};
}
/// Release idle caches after panels stay closed for >=2s; returns true if the idle sweep ran
/// so the caller (`main.rs`) can also trim panel-specific catalogs (like Launchpad icons).
pub fn release_closed_panels() -> bool {
    PANEL_CLOSED.with(|last| {
        if last.get().is_some_and(|t| t.elapsed().as_secs() >= 2) {
            last.set(None);
            gfx::release_idle_caches();
            crate::dwrite::trim_idle_caches();
            crate::dock::release_unused_icons();
            LAST_COMPACT.with(|stamp| {
                if stamp.get().is_none_or(|t| t.elapsed().as_secs() >= 30) {
                    stamp.set(Some(std::time::Instant::now()));
                    let _ = crate::genie::release_free_heap();
                }
            });
            true
        } else {
            false
        }
    })
}

/// Watches an external tray popup menu owned by another process so an outside click dismisses
/// the tray flyout even when Windows does not deliver a second `WM_ACTIVATE`.
pub(crate) struct MenuWatch {
    owner: u32,
    down: bool,
}

impl MenuWatch {
    pub(crate) fn new(owner: u32) -> Self {
        Self { owner, down: false }
    }

    pub(crate) fn outside_press(&mut self, down: bool, inside: impl FnOnce() -> bool) -> bool {
        let was_down = std::mem::replace(&mut self.down, down);
        down && !was_down && !inside()
    }

    pub(crate) fn dismiss(&mut self, panel: windows::Win32::Foundation::HWND) -> bool {
        use windows::Win32::Foundation::POINT;
        use windows::Win32::UI::{Input::KeyboardAndMouse::GetAsyncKeyState, WindowsAndMessaging::*};
        unsafe {
            if GetAsyncKeyState(0x1b) < 0 || (GetAsyncKeyState(0x12) < 0 && GetAsyncKeyState(9) < 0) {
                return true;
            }
            let down = [1, 2, 4].into_iter().any(|vk| GetAsyncKeyState(vk) < 0);
            let owner = self.owner;
            self.outside_press(down, || {
                let mut point = POINT::default();
                if GetCursorPos(&mut point).is_err() {
                    return true;
                }
                let hit = GetAncestor(WindowFromPoint(point), GA_ROOT);
                if hit == panel {
                    return true;
                }
                let mut buf = [0u16; 32];
                let n = GetClassNameW(hit, &mut buf).max(0) as usize;
                let native_menu = buf[..n].iter().copied().eq("#32768".encode_utf16());
                let popup = GetWindowLongPtrW(hit, GWL_STYLE) as u32 & WS_POPUP.0 != 0;
                native_menu || (popup && crate::shell::window_pid(hit) == owner)
            })
        }
    }
}

/// Straight (r, g, b, a) to the BGRA layout our surfaces use.
pub fn rgba(c: (u8, u8, u8, u8)) -> Color {
    Color::from_rgba8(c.2, c.1, c.0, c.3)
}

pub fn white(a: u8) -> (u8, u8, u8, u8) {
    (255, 255, 255, a)
}

pub enum FlyEv {
    Glass,
    Move(i32, i32),
    Leave,
    Down(i32, i32),
    Up(i32, i32),
    RightUp(i32, i32),
    Wheel(i32),
    /// horizontal wheel: a sideways two-finger swipe on a touchpad (positive = towards the right)
    HWheel(i32),
    Char(char),
    Key(u32),
    Deactivated,
    TrayCheck,
    Tick,
    Data,
    DpiChanged(u32, windows::Win32::Foundation::RECT),
    DisplayChanged,
}

/// What a panel asks for after an input.
pub enum Cmd {
    TrayMenu(u32),
    None,
    Close,
    /// close and open this target (ms-settings: page, app)
    Launch(String),
    Overview,
    Stage,
    /// close and keep this app in the dock
    Pin(String),
    Manage(String, usize),
    /// close and put this text on the clipboard (Spotlight's sums)
    Copy(String),
    /// close, write text to clipboard, restore target window focus, and paste (Ctrl+V)
    PasteClipboard(String, isize),
    /// close and open MacDock's Settings
    Settings,
    /// emit an app-level event while keeping the current window/panel open and repainting
    Emit(crate::Ev),
}

enum UiTarget<'a> {
    Gpu {
        surf: &'a mut GpuSurface,
        dl: &'a mut GpuDrawList,
    },
    Measure,
}

fn mark_tex_key(p: &tiny_skia::Path, lx: f32, ly: f32, width: f32, s: f32, tw: u32, th: u32) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    0x4D52_4B31u64.hash(&mut h);
    p.verbs().len().hash(&mut h);
    for v in p.verbs() {
        (*v as u8).hash(&mut h);
    }
    for pt in p.points() {
        ((pt.x - lx) * 100.0).round().to_bits().hash(&mut h);
        ((pt.y - ly) * 100.0).round().to_bits().hash(&mut h);
    }
    (width * 100.0).round().to_bits().hash(&mut h);
    (s * 100.0).round().to_bits().hash(&mut h);
    tw.hash(&mut h);
    th.hash(&mut h);
    h.finish()
}

fn wifi_tex_key(w: f32, h: f32, bars: u8, off: bool, s: f32) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    0x5749_4649u64.hash(&mut hasher);
    (w * 100.0).round().to_bits().hash(&mut hasher);
    (h * 100.0).round().to_bits().hash(&mut hasher);
    bars.hash(&mut hasher);
    off.hash(&mut hasher);
    (s * 100.0).round().to_bits().hash(&mut hasher);
    hasher.finish()
}

/// Drawing context, in DIPs relative to the panel's content box.
pub struct Ui<'a> {
    target: UiTarget<'a>,
    s: f32,
    ox: f32,
    oy: f32,
    mouse: Option<(f32, f32)>,
    pub pressed: Option<u32>,
    spots: &'a mut Vec<Spot>,
    pub w: f32, // content width
    /// scale for text: the same as `s`, except while the Launchpad zooms in (text keeps its size, only moves)
    fs: f32,
    /// nothing is moving: scaled images may be remembered and reused
    still: bool,
    /// adaptive Clear Liquid Glass ink polarity (true on bright white/light windows, false on dark/photo backdrops)
    pub light_glass: bool,
    layer_alpha: f32,
    layer_zoom: Option<(f32, f32, f32)>,
}

#[derive(Clone, Copy)]
pub struct Spot {
    pub id: u32,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Ui<'_> {
    /// Adaptive primary ink matching Clear Liquid Glass polarity (crisp dark slate on light glass, pure white on dark glass).
    pub fn ink(&self, alpha: u8) -> (u8, u8, u8, u8) {
        if self.light_glass {
            (18, 23, 33, alpha)
        } else {
            (250, 252, 255, alpha)
        }
    }

    /// Adaptive secondary / muted ink matching Clear Liquid Glass polarity.
    pub fn muted(&self, alpha: u8) -> (u8, u8, u8, u8) {
        if self.light_glass {
            (42, 50, 66, alpha)
        } else {
            (234, 240, 250, alpha)
        }
    }

    /// Adaptive subtle surface tint (hover pill, divider, inactive track) matching Clear Liquid Glass polarity.
    pub fn subtle_fill(&self, alpha: u8) -> (u8, u8, u8, u8) {
        if self.light_glass {
            (15, 23, 42, alpha)
        } else {
            (255, 255, 255, alpha)
        }
    }

    #[inline]
    fn rgba_norm(&self, c: (u8, u8, u8, u8)) -> [f32; 4] {
        let mut v = gpu_ui::rgba8_f32(c);
        v[3] *= self.layer_alpha;
        v
    }

    #[inline]
    fn xform_xy(&self, x: f32, y: f32) -> (f32, f32) {
        if let Some((z, cx, cy)) = self.layer_zoom {
            (cx + (x - cx) * z, cy + (y - cy) * z)
        } else {
            (x, y)
        }
    }

    #[inline]
    fn xform_rect(&self, x: f32, y: f32, w: f32, h: f32) -> (f32, f32, f32, f32) {
        if let Some((z, cx, cy)) = self.layer_zoom {
            (cx + (x - cx) * z, cy + (y - cy) * z, w * z, h * z)
        } else {
            (x, y, w, h)
        }
    }

    #[inline]
    fn xform_scale(&self, v: f32) -> f32 {
        if let Some((z, _, _)) = self.layer_zoom { v * z } else { v }
    }

    /// Render a floating Apple macOS 26 Tahoe Clear Liquid Glass card (grounded ambient shadow + curved refractive
    /// lens + 2D directional Fresnel rim + interactive cursor highlight), cached per backdrop generation.
    pub fn glass_card(&mut self, x: f32, y: f32, w: f32, h: f32, r: f32, hot: bool) {
        let r = r.min(w.min(h) * 0.5);
        let s = self.s;
        let light = self.light_glass;
        let (rx, ry, rw, rh) = self.xform_rect(x, y, w, h);
        let rr = self.xform_scale(r);
        let mouse = self.mouse;
        let pressed = self.pressed.is_some();
        let alpha = self.layer_alpha;
        let subtle = self.subtle_fill(if light { 12 } else { 22 });
        if let UiTarget::Gpu { dl, .. } = &mut self.target {
            let mut spec = PlateSpec {
                rect: [rx * s, ry * s, rw * s, rh * s],
                radius: rr * s,
                dpi: s,
                style: if light { PlateStyle::ClearLight } else { PlateStyle::ClearDark },
                bevel_band: (rw.min(rh) * s * 0.16).clamp(6.0 * s, 10.0 * s),
                shadow_alpha: if light { 20.0 / 255.0 } else { 48.0 / 255.0 },
                shadow_radius: 6.5 * s,
                shadow_drop: 2.2 * s,
                rim_alpha: 1.0,
                alpha,
                ..Default::default()
            };
            if hot {
                spec.tint_rgba = gpu_ui::rgba8_f32(subtle);
            }
            if let Some(p) = mouse {
                let (px, py) = if let Some((z, cx, cy)) = self.layer_zoom {
                    (cx + (p.0 - cx) * z, cy + (p.1 - cy) * z)
                } else {
                    p
                };
                spec.lens_pos = [px * s, py * s];
                spec.lens_radius = 92.0 * s;
                spec.lens_alpha = if light {
                    if pressed { 96.0 / 255.0 } else { 70.0 / 255.0 }
                } else if pressed {
                    54.0 / 255.0
                } else {
                    36.0 / 255.0
                };
                spec.lens_color = if light {
                    [1.0, 1.0, 1.0, 126.0 / 255.0]
                } else {
                    [226.0 / 255.0, 241.0 / 255.0, 1.0, 164.0 / 255.0]
                };
            }
            dl.push_plate(spec);
        }
    }

    // One pointer in content coordinates lights adjacent surfaces, including across gaps.
    pub fn light(&mut self, rect:(f32,f32,f32,f32), r:f32, center:(f32,f32),
                 radius:f32, color:(u8,u8,u8,u8), rim:u8) {
        let s = self.s;
        let (rx, ry, rw, rh) = self.xform_rect(rect.0, rect.1, rect.2, rect.3);
        let (cx, cy) = self.xform_xy(center.0, center.1);
        let rr = self.xform_scale(r);
        let rad = self.xform_scale(radius);
        let fill_col = self.rgba_norm(color);
        let rim_col = self.rgba_norm((color.0, color.1, color.2, rim));
        if let UiTarget::Gpu { dl, .. } = &mut self.target {
            dl.push_glass_light([rx * s, ry * s, rw * s, rh * s], rr * s, [cx * s, cy * s], rad * s, fill_col, rim_col, 1.15 * s);
        }
    }

    fn panel_light(&mut self,px:f32,py:f32,h:f32) {
        if let Some(p)=self.mouse {
            let col = if self.light_glass {
                (255, 255, 255, if self.pressed.is_some() { 52 } else { 36 })
            } else {
                (188, 219, 255, if self.pressed.is_some() { 39 } else { 25 })
            };
            self.light((-px+1.,-py+1.,self.w+2.*px-2.,h+2.*py-2.),GLASS_R-1.,p,122.,col,108);
        }
    }

    /// Shared inset material. One gradient and a physical-pixel rim, no
    /// backdrop capture or offscreen surface for individual controls.
    pub fn inset(&mut self,x:f32,y:f32,w:f32,h:f32,light:bool,hot:bool) {
        let r=(h*0.5).min(19.);
        let s = self.s;
        if let UiTarget::Gpu { .. } = self.target {
            let (rx, ry, rw, rh) = self.xform_rect(x, y, w, h);
            let rr = self.xform_scale(r);
            if self.light_glass && !light {
                let (a, b) = if hot { (26, 16) } else { (14, 8) };
                let c0 = self.rgba_norm((15, 23, 42, a));
                let c1 = self.rgba_norm((15, 23, 42, b));
                if let UiTarget::Gpu { dl, .. } = &mut self.target {
                    dl.push_gradient_rrect(rx * s, ry * s, rw * s, rh * s, rr * s, [rx * s, ry * s], [(rx + rw * 0.11) * s, (ry + rh) * s], c0, c1);
                }
                let stroke = 1.0 / s.max(1.0);
                self.outline(x, y, w, h, (r - stroke * 0.5).max(0.0), stroke, (15, 23, 42, if hot { 44 } else { 28 }));
                return;
            }
            let (a, b) = match (light, hot) {
                (true, true) => (192, 121),
                (true, false) => (149, 74),
                (false, true) => (65, 33),
                (false, false) => (38, 14),
            };
            let c0 = self.rgba_norm(white(a));
            let c1 = self.rgba_norm((211, 229, 255, b));
            if let UiTarget::Gpu { dl, .. } = &mut self.target {
                dl.push_gradient_rrect(rx * s, ry * s, rw * s, rh * s, rr * s, [rx * s, ry * s], [(rx + rw * 0.11) * s, (ry + rh) * s], c0, c1);
            }
            if let Some(p) = self.mouse {
                self.light((x, y, w, h), r, p, 83.0, (226, 241, 255, if self.pressed.is_some() { 54 } else { 36 }), 174);
            }
            let stroke = 1.0 / s.max(1.0);
            self.outline(x, y, w, h, (r - stroke * 0.5).max(0.0), stroke, white(if light { 151 } else if hot { 82 } else { 43 }));
        }
    }

    pub fn symbol_button(&mut self,id:u32,cx:f32,cy:f32,glyph:char){
        let over=self.hit(id,cx-17.,cy-17.,34.,34.);
        self.inset(cx-16.,cy-16.,32.,32.,false,over);
        let ink = self.ink(242);
        self.glyph(cx,cy,glyph,if self.pressed==Some(id){13.}else{15.},ink);
    }

    // Only a card being swiped needs its own clipped layer.
    pub fn swipe_card_ret<R>(&mut self, y: f32, h: f32, dx: f32, paint: impl FnOnce(&mut Ui) -> R) -> R {
        if dx <= 0.0 {
            return paint(self);
        }
        let mut out = None;
        self.layer(0.0, y, self.w, h, 1.0, 1.0, [0.0; 4], |ui| {
            if let UiTarget::Gpu { dl, .. } = &mut ui.target {
                dl.push_offset(-dx * ui.s, 0.0);
                out = Some(paint(ui));
                if let UiTarget::Gpu { dl, .. } = &mut ui.target {
                    dl.pop_offset();
                }
            } else {
                out = Some(paint(ui));
            }
        });
        out.expect("swipe_card_ret closure runs once")
    }

    /// Draw `f` into a layer clipped to (`x`, `y`, `w`, `h`), then put it down at `opacity`, scaled by `zoom`
    /// about its middle, its edges fading out over `fade` DIPs (top, bottom, left, right: a scroll view's soft
    /// edges). Spots outside the rect are dropped, and the mouse only counts inside it.
    #[allow(clippy::too_many_arguments)]
    pub fn layer(&mut self, x: f32, y: f32, w: f32, h: f32, opacity: f32, zoom: f32, fade: [f32; 4], f: impl FnOnce(&mut Ui)) {
        let s = self.s;
        let n0 = self.spots.len();
        let inside = |p: &(f32, f32)| p.0 >= x && p.0 < x + w && p.1 >= y && p.1 < y + h;
        let (rx, ry, rw, rh) = self.xform_rect(x, y, w, h);
        let zf = self.xform_scale(1.0);
        let child_zoom = if (zoom - 1.0).abs() > 0.0005 {
            Some((zoom, x + w * 0.5, y + h * 0.5))
        } else {
            self.layer_zoom
        };
        let child_alpha = (self.layer_alpha * opacity).clamp(0.0, 1.0);
        let s_val = self.s;
        let ox_val = self.ox;
        let oy_val = self.oy;
        let mouse_val = self.mouse.filter(inside);
        let pressed_val = self.pressed;
        let w_val = self.w;
        let fs_val = self.fs;
        let still_val = self.still;
        let light_val = self.light_glass;
        if let UiTarget::Gpu { surf, dl } = &mut self.target {
            if opacity <= 0.001 {
                return;
            }
            dl.push_clip_fade(
                [rx * s, ry * s, rw * s, rh * s],
                [fade[0] * zf * s, fade[1] * zf * s, fade[2] * zf * s, fade[3] * zf * s],
            );
            {
                let mut ui = Ui {
                    target: UiTarget::Gpu { surf: *surf, dl: *dl },
                    s: s_val,
                    ox: ox_val,
                    oy: oy_val,
                    mouse: mouse_val,
                    pressed: pressed_val,
                    spots: &mut *self.spots,
                    w: w_val,
                    fs: fs_val,
                    still: still_val,
                    light_glass: light_val,
                    layer_alpha: child_alpha,
                    layer_zoom: child_zoom,
                };
                f(&mut ui);
            }
            if let UiTarget::Gpu { dl, .. } = &mut self.target {
                dl.pop_clip_fade();
            }
        } else {
            let mut ui = Ui {
                target: UiTarget::Measure,
                s: s_val,
                ox: ox_val,
                oy: oy_val,
                mouse: mouse_val,
                pressed: pressed_val,
                spots: &mut *self.spots,
                w: w_val,
                fs: fs_val,
                still: still_val,
                light_glass: light_val,
                layer_alpha: child_alpha,
                layer_zoom: child_zoom,
            };
            f(&mut ui);
        }
        let added: Vec<Spot> = self.spots.drain(n0..).collect();
        for sp in added {
            let (l, t, r, b) = (sp.x.max(x), sp.y.max(y), (sp.x + sp.w).min(x + w), (sp.y + sp.h).min(y + h));
            if r > l && b > t {
                self.spots.push(Spot { id: sp.id, x: l, y: t, w: r - l, h: b - t });
            }
        }
    }

    /// Name a clickable spot; returns whether the mouse is over it.
    pub fn hit(&mut self, id: u32, x: f32, y: f32, w: f32, h: f32) -> bool {
        self.spots.push(Spot { id, x, y, w, h });
        self.mouse.is_some_and(|(mx, my)| mx >= x && mx < x + w && my >= y && my < y + h)
    }

    pub fn fill(&mut self, x: f32, y: f32, w: f32, h: f32, r: f32, c: (u8, u8, u8, u8)) {
        if c.3 == 0 || w <= 0.0 || h <= 0.0 {
            return;
        }
        let col = self.rgba_norm(c);
        let (rx, ry, rw, rh) = self.xform_rect(x, y, w, h);
        let rr = self.xform_scale(r);
        let s = self.s;
        if let UiTarget::Gpu { dl, .. } = &mut self.target {
            dl.push_rrect(rx * s, ry * s, rw * s, rh * s, rr * s, col);
        }
    }

    pub fn outline(&mut self, x: f32, y: f32, w: f32, h: f32, r: f32, width: f32, c: (u8, u8, u8, u8)) {
        if c.3 == 0 || w <= 0.0 || h <= 0.0 || width <= 0.0 {
            return;
        }
        let col = self.rgba_norm(c);
        let (rx, ry, rw, rh) = self.xform_rect(x, y, w, h);
        let rr = self.xform_scale(r);
        let sw = self.xform_scale(width);
        let s = self.s;
        if let UiTarget::Gpu { dl, .. } = &mut self.target {
            dl.push_outline(rx * s, ry * s, rw * s, rh * s, rr * s, sw * s, col);
        }
    }

    pub fn circle(&mut self, cx: f32, cy: f32, r: f32, c: (u8, u8, u8, u8)) {
        if c.3 == 0 || r <= 0.0 {
            return;
        }
        let col = self.rgba_norm(c);
        let (rcx, rcy) = self.xform_xy(cx, cy);
        let rr = self.xform_scale(r);
        let s = self.s;
        if let UiTarget::Gpu { dl, .. } = &mut self.target {
            dl.push_circle(rcx * s, rcy * s, rr * s, col);
        }
    }

    pub fn line(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, width: f32, c: (u8, u8, u8, u8)) {
        if c.3 == 0 || width <= 0.0 {
            return;
        }
        let col = self.rgba_norm(c);
        let (ax, ay) = self.xform_xy(x0, y0);
        let (bx, by) = self.xform_xy(x1, y1);
        let sw = self.xform_scale(width);
        let s = self.s;
        if let UiTarget::Gpu { dl, .. } = &mut self.target {
            dl.push_line(ax * s, ay * s, bx * s, by * s, sw * s, col);
        }
    }

    fn font(&self, size: f32, weight: i32, icons: bool) -> Font {
        Font { face: if icons { gfx::ICONS } else { gfx::ui_face() }, px: (size * self.fs).round() as i32, weight }
    }

    pub fn text_w(&self, s: &str, size: f32, weight: i32) -> f32 {
        let f = self.font(size, weight, false);
        crate::dwrite::measure_px(s, f)
            .map(|(w, _)| w / self.fs)
            .unwrap_or_else(|| gfx::measure(s, self.font(size * 2.0, weight, false)).0 as f32 / (2.0 * self.fs))
    }

    /// Text with its line box's top at y; returns its width. `max_w` > 0 cuts it with an ellipsis.
    /// Uses native DirectWrite + ClearType RGB subpixel rendering (with gamma correction) at every DPI.
    pub fn text(&mut self, x: f32, y: f32, s: &str, size: f32, weight: i32, c: (u8, u8, u8, u8), max_w: f32) -> f32 {
        let limit = (max_w > 0.0).then_some(max_w);
        self.smooth_label(s, size, weight, c, limit, |_, _| (x, y))
    }

    /// Crisp DirectWrite label centred on `cx`.
    pub fn app_label(&mut self, cx: f32, y: f32, label: &str, size: f32, color: (u8, u8, u8, u8), max_w: f32) {
        self.smooth_label(label, size, 400, color, Some(max_w), |w, _| (cx - w / 2.0, y));
    }

    pub fn smooth_label_width(&self, label: &str, size: f32) -> f32 {
        self.text_w(label, size, 400)
    }

    pub fn smooth_label_mid(&mut self, x: f32, cy: f32, label: &str, size: f32, color: (u8, u8, u8, u8), max_w: Option<f32>) -> f32 {
        self.smooth_label(label, size, 400, color, max_w, |_, h| (x, cy - h / 2.0))
    }

    pub fn heading(&mut self, x:f32, cy:f32, label:&str, size:f32, max_w:Option<f32>) -> f32 {
        let c = self.ink(250);
        self.smooth_label(label,size,600,c,max_w,|_,h|(x,cy-h/2.))
    }

    fn smooth_label(&mut self, label: &str, size: f32, weight:i32, color: (u8, u8, u8, u8), max_w: Option<f32>, position: impl FnOnce(f32, f32) -> (f32, f32)) -> f32 {
        let font = self.font(size, weight, false);
        let measure_w = |txt: &str| -> f32 {
            crate::dwrite::measure_px(txt, font)
                .map(|(w, _)| w)
                .unwrap_or_else(|| gfx::measure(txt, Font { px: font.px * 2, ..font }).0 as f32 * 0.5)
        };
        let mut text = std::borrow::Cow::Borrowed(label);
        if let Some(max_w) = max_w {
            let limit = max_w * self.s;
            if measure_w(label) > limit {
                if measure_w("…") > limit { return 0.0; }
                let shortened = text.to_mut();
                while shortened.pop().is_some() {
                    shortened.push('…');
                    if measure_w(shortened) <= limit { break; }
                    shortened.pop();
                }
            }
        }
        if text.is_empty() {
            return 0.0;
        }
        let width = measure_w(&text) / self.s;
        let s = self.s;
        let tint = self.rgba_norm(color);
        let layer_zoom = self.layer_zoom;
        if let UiTarget::Gpu { surf, dl } = &mut self.target {
            let rf = gfx::resolve_font(&text, font);
            let key = gpu_ui::text_tex_key(&text, rf.face, rf.px, rf.weight, (255, 255, 255)) ^ 0x4457_4354;
            let dims = if surf.has_texture(key) {
                TEX_SIZES.with(|m| m.borrow().get(&key).copied())
            } else {
                None
            };
            let (tw, th) = match dims {
                Some(d) => d,
                None => {
                    if let Some(mask) = crate::dwrite::rasterize(&text, font, false) {
                        if !surf.ensure_texture_rgba(key, mask.w, mask.h, &mask.bgra, false) {
                            return 0.0;
                        }
                        record_tex_size(key, mask.w, mask.h);
                        (mask.w, mask.h)
                    } else {
                        let Some(img) = gfx::panel_text(&text, Font { px: font.px * 2, ..font }, (255, 255, 255)) else { return 0.0 };
                        let (w, h) = (img.width(), img.height());
                        if !surf.ensure_texture(key, &img, false) {
                            return 0.0;
                        }
                        record_tex_size(key, w, h);
                        (w, h)
                    }
                }
            };
            let (x, y) = position(width, th as f32 / s);
            if let Some((z, cx, cy)) = layer_zoom {
                let (rx, ry, rw, rh) = (cx + (x - cx) * z, cy + (y - cy) * z, (tw as f32 / s) * z, (th as f32 / s) * z);
                dl.push_dwrite_gray_text(key, rx * s, ry * s, rw * s, rh * s, tint);
            } else {
                dl.push_cleartype_text(key, (x * s).round(), (y * s).round(), tw as f32, th as f32, tint);
            }
        }
        width
    }

    /// Text vertically centred on cy.
    pub fn text_mid(&mut self, x: f32, cy: f32, s: &str, size: f32, weight: i32, c: (u8, u8, u8, u8), max_w: f32) -> f32 {
        let limit = (max_w > 0.0).then_some(max_w);
        self.smooth_label(s, size, weight, c, limit, |_, h| (x, cy - h / 2.0))
    }

    /// Vector coordinates are in the same DIPs as the rest of the panel.
    pub fn mark(&mut self,path:tiny_skia::PathBuilder,c:(u8,u8,u8,u8),width:f32){
        let Some(p) = path.finish() else { return };
        let s = self.s;
        if let UiTarget::Gpu { .. } = self.target {
            if c.3 == 0 {
                return;
            }
            let b = p.bounds();
            let pad = (width * 0.5 + 1.5).max(1.5);
            let lx = b.left() - pad;
            let ly = b.top() - pad;
            let lw = (b.width() + pad * 2.0).max(1.0);
            let lh = (b.height() + pad * 2.0).max(1.0);
            let tw = (lw * s).ceil().max(1.0) as u32;
            let th = (lh * s).ceil().max(1.0) as u32;
            let key = mark_tex_key(&p, lx, ly, width, s, tw, th);
            let tint = self.rgba_norm(c);
            let (rx, ry, rw, rh) = self.xform_rect(lx, ly, tw as f32 / s, th as f32 / s);
            if let UiTarget::Gpu { surf, dl } = &mut self.target {
                if !surf.has_texture(key) {
                    let Some(mut pm) = Pixmap::new(tw, th) else { return };
                    let mut ink = Paint::default();
                    ink.anti_alias = true;
                    ink.set_color(rgba(white(255)));
                    let tf = Transform::from_row(s, 0.0, 0.0, s, -lx * s, -ly * s);
                    if width > 0.0 {
                        pm.stroke_path(&p, &ink, &Stroke { width, line_cap: LineCap::Round, line_join: tiny_skia::LineJoin::Round, ..Default::default() }, tf, None);
                    } else {
                        pm.fill_path(&p, &ink, FillRule::Winding, tf, None);
                    }
                    if !surf.ensure_texture(key, &pm, false) {
                        return;
                    }
                    record_tex_size(key, tw, th);
                }
                if self.layer_zoom.is_some() {
                    dl.push_textured_quad(key, rx * s, ry * s, rw * s, rh * s, tint, 0.0);
                } else {
                    dl.push_crisp_quad(key, (rx * s).round(), (ry * s).round(), tw as f32, th as f32, tint);
                }
            }
        }
    }

    /// A Segoe Fluent Icons glyph centred on (cx, cy), rendered via high-precision DirectWrite grayscale.
    pub fn glyph(&mut self, cx: f32, cy: f32, g: char, size: f32, c: (u8, u8, u8, u8)) {
        let f = self.font(size, 400, true);
        let s_str = g.to_string();
        let scale = self.s;
        let tint = self.rgba_norm(c);
        let layer_zoom = self.layer_zoom;
        if let UiTarget::Gpu { surf, dl } = &mut self.target {
            let key = gpu_ui::text_tex_key(&s_str, f.face, f.px, f.weight, (255, 255, 255)) ^ 0x4457_4943;
            let dims = if surf.has_texture(key) {
                TEX_SIZES.with(|m| m.borrow().get(&key).copied())
            } else {
                None
            };
            if let Some((tw, th)) = dims.or_else(|| {
                let mask = crate::dwrite::rasterize(&s_str, f, true)?;
                if !surf.ensure_texture_rgba(key, mask.w, mask.h, &mask.bgra, false) {
                    return None;
                }
                record_tex_size(key, mask.w, mask.h);
                Some((mask.w, mask.h))
            }) {
                let x = cx - tw as f32 / scale * 0.5;
                let y = cy - th as f32 / scale * 0.5;
                if let Some((z, zcx, zcy)) = layer_zoom {
                    let (rx, ry, rw, rh) = (zcx + (x - zcx) * z, zcy + (y - zcy) * z, (tw as f32 / scale) * z, (th as f32 / scale) * z);
                    dl.push_dwrite_gray_text(key, rx * scale, ry * scale, rw * scale, rh * scale, tint);
                } else {
                    dl.push_dwrite_gray_text(key, (x * scale).round(), (y * scale).round(), tw as f32, th as f32, tint);
                }
                return;
            }
            let (w, h) = gfx::measure(&s_str, f);
            self.draw_text(cx - w as f32 / self.fs / 2.0, cy - h as f32 / self.fs / 2.0, &s_str, f, c);
        }
    }

    fn draw_text(&mut self, x: f32, y: f32, s: &str, f: Font, c: (u8, u8, u8, u8)) -> f32 {
        if s.is_empty() {
            return 0.0;
        }
        let scale = self.s;
        let tint = self.rgba_norm(c);
        let layer_zoom = self.layer_zoom;
        if let UiTarget::Gpu { surf, dl } = &mut self.target {
            let key = gpu_ui::text_tex_key(s, f.face, f.px, f.weight, (255, 255, 255)) ^ 0x5458_4558;
            let dims = if surf.has_texture(key) {
                TEX_SIZES.with(|m| m.borrow().get(&key).copied())
            } else {
                None
            };
            let (tw, th) = match dims {
                Some(d) => d,
                None => {
                    let Some(t) = gfx::text_ex(s, f, (255, 255, 255)) else { return 0.0 };
                    let (w, h) = (t.width(), t.height());
                    if !surf.ensure_texture(key, &t, false) {
                        return 0.0;
                    }
                    record_tex_size(key, w, h);
                    (w, h)
                }
            };
            let w = (tw as f32 - 2.0) / self.fs;
            if let Some((z, cx, cy)) = layer_zoom {
                let (rx, ry, rw, rh) = (cx + (x - cx) * z, cy + (y - cy) * z, (tw as f32 / scale) * z, (th as f32 / scale) * z);
                dl.push_textured_quad(key, rx * scale, ry * scale, rw * scale, rh * scale, tint, 0.0);
            } else {
                dl.push_textured_quad(key, (x * scale).round(), (y * scale).round(), tw as f32, th as f32, tint, 0.0);
            }
            return w;
        }
        gfx::measure(s, f).0 as f32 / self.fs
    }

    /// An image (premultiplied BGRA) scaled into the box.
    /// Uses crisp Lanczos-3 downscaling + 1:1 point sampling when unzoomed for razor-sharp icons.
    pub fn image(&mut self, img: &Pixmap, x: f32, y: f32, w: f32, h: f32) {
        let s = self.s;
        if let UiTarget::Gpu { .. } = self.target {
            let (rx, ry, rw, rh) = self.xform_rect(x, y, w, h);
            let alpha = self.layer_alpha;
            let dw = (rw * s).round().max(1.0) as u32;
            let dh = (rh * s).round().max(1.0) as u32;
            if self.layer_zoom.is_none() && dw <= 256 && dh <= 256 {
                let salt = 0x4C41_4E43u64 ^ ((dw as u64) << 16) ^ (dh as u64);
                let key = gpu_ui::premul_pixmap_key(img, salt);
                if let UiTarget::Gpu { surf, dl } = &mut self.target {
                    let ready = if surf.has_texture(key) {
                        true
                    } else if img.width() == dw && img.height() == dh {
                        surf.ensure_texture(key, img, false)
                    } else if let Some(crisp) = gfx::resize_lanczos3(img, dw, dh) {
                        surf.ensure_texture(key, &crisp, false)
                    } else {
                        surf.ensure_texture(key, img, true)
                    };
                    if ready {
                        dl.push_crisp_quad(key, (rx * s).round(), (ry * s).round(), dw as f32, dh as f32, [1.0, 1.0, 1.0, alpha]);
                    }
                }
                return;
            }
            let key = gpu_ui::premul_pixmap_key(img, 0x494D_4730);
            if let UiTarget::Gpu { surf, dl } = &mut self.target {
                if surf.ensure_texture(key, img, true) {
                    dl.push_textured_quad(key, rx * s, ry * s, rw * s, rh * s, [1.0, 1.0, 1.0, alpha], 0.0);
                }
            }
        }
    }

    /// Crisp pixel-aligned tray icon centered at `(cx, cy)` DIP: blits native `SM_CXSMICON` bitmaps 1:1
    /// with zero fractional upscaling, integer-scales tiny 16 px icons on 200%+ displays, and area-downsamples
    /// oversized icons cleanly.
    pub fn image_tray(&mut self, img: &Pixmap, cx: f32, cy: f32, slot_dip: f32) {
        let s = self.s;
        if let UiTarget::Gpu { .. } = self.target {
            let (iw, ih) = (img.width(), img.height());
            if iw == 0 || ih == 0 {
                return;
            }
            let tag = if self.light_glass { 0x5452_4C31 } else { 0x5452_4431 };
            let key = gpu_ui::premul_pixmap_key(img, tag);
            let slot_px = (slot_dip * s).round().max(16.0) as u32;
            let max_side = iw.max(ih);
            let (tw, th, mipmap) = if max_side <= slot_px {
                let factor = (slot_px / max_side).max(1);
                (iw * factor, ih * factor, false)
            } else {
                let scale = slot_px as f32 / max_side as f32;
                (((iw as f32 * scale).round() as u32).max(1), ((ih as f32 * scale).round() as u32).max(1), true)
            };
            let (rcx, rcy) = self.xform_xy(cx, cy);
            let (rw, rh) = if let Some((z, _, _)) = self.layer_zoom { (tw as f32 * z, th as f32 * z) } else { (tw as f32, th as f32) };
            let px = (rcx * s - rw * 0.5).round();
            let py = (rcy * s - rh * 0.5).round();
            let alpha = self.layer_alpha;
            let light = self.light_glass;
            if let UiTarget::Gpu { surf, dl } = &mut self.target {
                if !surf.has_texture(key) {
                    let adapted = gfx::adaptive_tray_icon(img, light);
                    let used = adapted.as_ref().unwrap_or(img);
                    if !surf.ensure_texture(key, used, mipmap) {
                        return;
                    }
                }
                dl.push_textured_quad(key, px, py, rw, rh, [1.0, 1.0, 1.0, alpha], 0.0);
            }
        }
    }

    /// A row that lights up under the mouse (macOS menu bar extra item); returns whether it is hovered.
    pub fn row(&mut self, id: u32, x: f32, y: f32, w: f32, h: f32) -> bool {
        let hov = self.hit(id, x, y, w, h);
        if hov {
            let fill = self.subtle_fill(if self.light_glass { 0x16 } else { 0x1C });
            self.fill(x, y, w, h, 8.0, fill);
        }
        hov
    }

    /// An image drawn into (x, y, w, h), clipped to the rounded box `clip` (x, y, w, h) with radius r.
    pub fn image_rounded(&mut self, img: &Pixmap, x: f32, y: f32, w: f32, h: f32, clip: (f32, f32, f32, f32), r: f32) {
        let s = self.s;
        if let UiTarget::Gpu { .. } = self.target {
            let key = gpu_ui::premul_pixmap_key(img, 0x494D_4752);
            let (rx, ry, rw, rh) = self.xform_rect(x, y, w, h);
            let (cx, cy, cw, ch) = self.xform_rect(clip.0, clip.1, clip.2, clip.3);
            let rr = self.xform_scale(r);
            let alpha = self.layer_alpha;
            if let UiTarget::Gpu { surf, dl } = &mut self.target {
                if surf.ensure_texture(key, img, true) {
                    dl.push_rounded_image_quad(key, rx * s, ry * s, rw * s, rh * s, [cx * s, cy * s, cw * s, ch * s], rr * s, alpha);
                }
            }
        }
    }

    /// macOS switch, 36x20 at (x, y).
    pub fn switch(&mut self, id: u32, x: f32, y: f32, on: bool) {
        self.hit(id, x, y, 36.0, 20.0);
        let track = if on {
            (ACCENT.0, ACCENT.1, ACCENT.2, 255)
        } else {
            self.subtle_fill(if self.light_glass { 0x38 } else { 0x40 })
        };
        self.fill(x, y, 36.0, 20.0, 10.0, track);
        let kx = if on { x + 36.0 - 18.0 } else { x + 2.0 };
        self.circle(kx + 8.0, y + 11.0, 8.0, (0, 0, 0, 0x30));
        self.circle(kx + 8.0, y + 10.0, 8.0, white(255));
    }

    /// Height of one text line at this size.
    pub fn line_h(&self, size: f32, weight: i32) -> f32 {
        let f = self.font(size, weight, false);
        crate::dwrite::measure_px("Ag", f)
            .map(|(_, h)| h / self.fs)
            .unwrap_or_else(|| gfx::measure("Ag", f).1 as f32 / self.fs)
    }

    pub fn wrapped_lines(&self, s: &str, size: f32, weight: i32, max_w: f32) -> Vec<String> {
        let mut lines = Vec::new();
        let mut cur = String::new();
        for word in s.split_whitespace() {
            let next = if cur.is_empty() { word.to_string() } else { format!("{cur} {word}") };
            if self.text_w(&next, size, weight) <= max_w {
                cur = next;
                continue;
            }
            if !cur.is_empty() {
                lines.push(std::mem::take(&mut cur));
            }
            // Chinese sentences can span several lines without a space.
            for ch in word.chars() {
                let prev = cur.len();
                cur.push(ch);
                if prev > 0 && self.text_w(&cur, size, weight) > max_w {
                    cur.truncate(prev);
                    lines.push(std::mem::take(&mut cur));
                    cur.push(ch);
                }
            }
        }
        if !cur.is_empty() {
            lines.push(cur);
        }
        lines
    }

    /// Word-wrapped text; returns the height used.
    pub fn text_wrap(&mut self, x: f32, y: f32, s: &str, size: f32, weight: i32, c: (u8, u8, u8, u8), max_w: f32) -> f32 {
        let lh = self.line_h(size, weight);
        let lines = self.wrapped_lines(s, size, weight, max_w);
        for (i, l) in lines.iter().enumerate() {
            self.text(x, y + i as f32 * lh, l, size, weight, c, 0.0);
        }
        lines.len() as f32 * lh
    }

    pub fn wifi(&mut self, x: f32, y: f32, w: f32, h: f32, bars: u8, off: bool) {
        let s = self.s;
        if let UiTarget::Gpu { .. } = self.target {
            let tw = (w * s).ceil().max(1.0) as u32;
            let th = (h * s).ceil().max(1.0) as u32;
            let key = wifi_tex_key(w, h, bars, off, s);
            let (rx, ry, rw, rh) = self.xform_rect(x, y, w, h);
            let alpha = self.layer_alpha;
            if let UiTarget::Gpu { surf, dl } = &mut self.target {
                if !surf.has_texture(key) {
                    let Some(mut pm) = Pixmap::new(tw, th) else { return };
                    crate::menubar::draw_wifi(&mut pm, 0.0, 0.0, w * s, h * s, bars, off);
                    if !surf.ensure_texture(key, &pm, false) {
                        return;
                    }
                    record_tex_size(key, tw, th);
                }
                if self.layer_zoom.is_some() {
                    dl.push_textured_quad(key, rx * s, ry * s, rw * s, rh * s, [1.0, 1.0, 1.0, alpha], 0.0);
                } else {
                    dl.push_crisp_quad(key, (rx * s).round(), (ry * s).round(), tw as f32, th as f32, [1.0, 1.0, 1.0, alpha]);
                }
            }
        }
    }
}

/// One extra's body.
pub trait Content {
    /// A fixed-height panel can skip the full scratch surface and measure pass.
    fn fixed_height(&self)->Option<f32>{None}
    fn panel_fill(&self)->(u8,u8,u8,u8){PANEL_FILL}
    fn sync_settings(&mut self,_:&crate::config::Config){}
    /// Window width in DIPs, the 13 px shadow margin on both sides included (as Flyout.cs).
    fn width(&self) -> f32;
    /// Panel padding (left/right, top/bottom).
    fn padding(&self) -> (f32, f32) {
        (14.0, 14.0)
    }
    /// Paint everything; return the content height.
    fn draw(&mut self, ui: &mut Ui) -> f32;
    /// Screen coordinates of the lower-left corner of the clicked control, for anchored menus.
    fn click_at(&mut self, id: u32, fx: f32, _owner: HWND, _anchor: (i32, i32)) -> Cmd {
        self.click(id, fx)
    }
    fn click(&mut self, _id: u32, _fx: f32) -> Cmd {
        Cmd::None
    }
    fn right_click(&mut self, _id: u32) -> Cmd {
        Cmd::None
    }
    /// A press started on this spot (sliders follow the mouse from here).
    fn press(&mut self, _id: u32, _fx: f32) {}
    fn drag(&mut self, _id: u32, _fx: f32) -> Cmd {
        Cmd::None
    }
    fn release(&mut self, _id: u32, _fx: f32) {}
    fn drop_on(&mut self, _from:u32, _to:u32) {}
    /// Mouse over a spot changed (the tray forwards it to the app).
    fn hover(&mut self, _id: Option<u32>) {}
    fn wheel(&mut self, _delta: i32) {}
    /// Redraw on every mouse move. A panel whose look under the mouse only changes when the spot under it
    /// changes says no, so moving across it costs nothing (Settings on a 1080p iGPU laptop, issue #7).
    fn redraw_on_move(&self) -> bool {
        true
    }
    fn hwheel(&mut self, _delta: i32) {}
    fn char(&mut self, _c: char) -> Cmd {
        Cmd::None
    }
    fn key(&mut self, _vk: u32) -> Cmd {
        Cmd::None
    }
    /// Timer period (0 = none) and what to do on it.
    fn period_ms(&self) -> u32 {
        0
    }
    fn tick(&mut self) {}
    /// Whether `FlyEv::Tick` actually changed visible UI and requires a GPU redraw.
    fn needs_redraw_on_tick(&self) -> bool {
        true
    }
    /// A worker posted WM_FLY_DATA: pick up its results.
    fn data(&mut self) {}
    /// Screen rects of spots, for apps that anchor their popups to a tray icon.
    fn placed(&mut self, _spots: &[Spot], _origin: (i32, i32), _dpi: f32) {}
    fn closing(&mut self) {}
    /// The window exists (workers post WM_FLY_DATA to it).
    fn opened(&mut self, _hwnd: isize) {}
    /// Window panels: a press here (not on a spot) drags the window, like a title bar.
    fn drag_area(&self, _x: f32, _y: f32) -> bool {
        false
    }
    /// Something is moving (a page sliding): keep ticking at the frame rate.
    fn animating(&self) -> bool {
        false
    }
    /// false when Reduce motion is on: no zoom on open.
    fn motion(&self) -> bool {
        true
    }
    /// A floating Liquid Glass window (the Apps window) of this fixed content height in DIPs: centred on the
    /// screen over a lens of what is behind it, springing in when it opens.
    fn glass(&self) -> Option<f32> {
        None
    }
    fn centered_work_area(&self) -> Option<(windows::Win32::Foundation::RECT, f64)> {
        None
    }
    /// A glass window that grows downward as it fills (Spotlight): its top at this fraction of the screen
    /// height, and the tallest it gets. The window is that tall from the start; the glass follows the content.
    fn glass_top(&self) -> Option<(f32, f32)> {
        None
    }
    /// Opt into Apple macOS 26 Tahoe Clear Liquid Glass optics (clamped micro-blur + adaptive light/dark ink).
    fn clear_glass(&self) -> bool {
        false
    }
    /// Floating modular Clear Liquid Glass cards with transparent gaps (no outer container box).
    fn floating_cards(&self) -> bool {
        false
    }
    /// Clamped micro-blur radius in DIPs when `clear_glass()` is enabled.
    fn blur_dip(&self) -> f32 {
        3.8
    }
    /// Esc: close, unless the panel has something to undo first (a search).
    fn escape(&mut self) -> Cmd {
        Cmd::Close
    }
}

unsafe extern "system" fn wndproc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let (x, y) = ((lp.0 & 0xFFFF) as i16 as i32, ((lp.0 >> 16) & 0xFFFF) as i16 as i32);
    match msg {
        WM_PAINT => {
            let _ = windows::Win32::Graphics::Gdi::ValidateRect(h, None);
            return LRESULT(0);
        }
        WM_ERASEBKGND => return LRESULT(1),
        WM_NCHITTEST => {
            let hit = HIT_BOUNDS.with(|m| m.borrow().get(&(h.0 as isize)).copied());
            if let Some(rect) = hit {
                let mut wr = windows::Win32::Foundation::RECT::default();
                if GetWindowRect(h, &mut wr).is_ok() {
                    return LRESULT(if nchittest_client(rect, x - wr.left, y - wr.top) { HTCLIENT as isize } else { HTTRANSPARENT as isize });
                }
            }
            return LRESULT(HTCLIENT as isize);
        }
        WM_MOUSEMOVE => push(Ev::Fly(h.0 as isize, FlyEv::Move(x, y))),
        WM_MOUSELEAVE => push(Ev::Fly(h.0 as isize, FlyEv::Leave)),
        WM_LBUTTONDOWN => {
            let _ = windows::Win32::UI::Input::KeyboardAndMouse::SetCapture(h);
            push(Ev::Fly(h.0 as isize, FlyEv::Down(x, y)));
        }
        WM_LBUTTONUP => {
            let _ = windows::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture();
            push(Ev::Fly(h.0 as isize, FlyEv::Up(x, y)));
        }
        WM_RBUTTONUP => push(Ev::Fly(h.0 as isize, FlyEv::RightUp(x, y))),
        WM_MOUSEWHEEL => push(Ev::Fly(h.0 as isize, FlyEv::Wheel(((wp.0 >> 16) & 0xFFFF) as i16 as i32))),
        WM_MOUSEHWHEEL => {
            push(Ev::Fly(h.0 as isize, FlyEv::HWheel(((wp.0 >> 16) & 0xFFFF) as i16 as i32)));
            return LRESULT(1); // handled, so the driver doesn't fall back to other messages
        }
        WM_CHAR => {
            if let Some(c) = char::from_u32(wp.0 as u32) {
                push(Ev::Fly(h.0 as isize, FlyEv::Char(c)));
            }
            return LRESULT(0);
        }
        WM_KEYDOWN => push(Ev::Fly(h.0 as isize, FlyEv::Key(wp.0 as u32))),
        WM_ACTIVATE if (wp.0 & 0xFFFF) == 0 => push(Ev::Fly(h.0 as isize, FlyEv::Deactivated)),
        WM_TIMER if wp.0==TIMER_EXIT => {fade_tick(h);return LRESULT(0);}
        WM_NCDESTROY => {
            HIT_BOUNDS.with(|m| m.borrow_mut().remove(&(h.0 as isize)));
            EXIT.with(|cell| {
                let clear = cell.borrow().as_ref().is_some_and(|e| e.hwnd == h);
                if clear {
                    *cell.borrow_mut() = None;
                }
            });
        }
        WM_TIMER if wp.0==crate::backdrop::PANEL_TIMER => push(Ev::Fly(h.0 as isize, FlyEv::Glass)),
        WM_TIMER if wp.0==TIMER_TRAY_MENU => push(Ev::Fly(h.0 as isize, FlyEv::TrayCheck)),
        WM_TIMER if wp.0==TIMER_TICK => push(Ev::Fly(h.0 as isize, FlyEv::Tick)),
        // back from minimized (Alt+Tab, the taskbar): paint the DirectComposition surface again
        WM_SIZE if wp.0 as u32 == SIZE_RESTORED => push(Ev::Fly(h.0 as isize, FlyEv::Tick)),
        WM_DPICHANGED => {
            let new_dpi = (wp.0 & 0xFFFF) as u32;
            let suggested = if lp.0 != 0 {
                *(lp.0 as *const windows::Win32::Foundation::RECT)
            } else {
                windows::Win32::Foundation::RECT::default()
            };
            push(Ev::Fly(h.0 as isize, FlyEv::DpiChanged(new_dpi, suggested)));
            return LRESULT(0);
        }
        WM_DISPLAYCHANGE => push(Ev::Fly(h.0 as isize, FlyEv::DisplayChanged)),
        WM_FLY_DATA => push(Ev::Fly(h.0 as isize, FlyEv::Data)),
        _ => {}
    }
    DefWindowProcW(h, msg, wp, lp)
}

fn create_window(window: bool) -> HWND {
    unsafe {
        let hinst = GetModuleHandleW(None).unwrap();
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: hinst.into(),
            lpszClassName: w!("MacDockFlyout"),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            ..Default::default()
        };
        RegisterClassW(&wc);
        // a window panel (Settings) is a normal app window: in Alt+Tab, minimizable, not always on top
        let settings_title = crate::shell::wide(crate::i18n::t("Dock Settings"));
        let (ex, title) = if window {
            (WS_EX_NOREDIRECTIONBITMAP | WS_EX_APPWINDOW, windows::core::PCWSTR(settings_title.as_ptr()))
        } else {
            (WS_EX_NOREDIRECTIONBITMAP | WS_EX_TOOLWINDOW | WS_EX_TOPMOST, w!("MacDock Flyout"))
        };
        CreateWindowExW(ex, w!("MacDockFlyout"), title, WS_POPUP | WS_MINIMIZEBOX, 0, 0, 1, 1, HWND::default(), HMENU::default(), hinst, None)
        .unwrap()
    }
}

#[test]
fn gpu_panel_reveal_animation_is_premultiplied_and_monotonic() {
    let (w, h) = (160u32, 128u32);
    let mut surf = GpuSurface::new_offscreen("FlyoutRevealTest", w, h).unwrap();
    let mut bd = Pixmap::new(w, h).unwrap();
    bd.fill(Color::from_rgba8(32, 90, 120, 255));
    surf.upload_backdrop(1, &bd);
    surf.blur_backdrop(12.0, false);
    let mut prev_center_a = 0u8;
    for t in [0.05f32, 0.33, 0.75, 1.0] {
        let e = gfx::reveal(t);
        let z = 0.96 + 0.04 * e;
        let mut dl = GpuDrawList::new();
        dl.push_plate(PlateSpec {
            rect: [13.0, 13.0, 134.0, 102.0],
            radius: 18.0,
            dpi: 1.0,
            style: PlateStyle::FrostedPanel,
            alpha: 1.0,
            ..Default::default()
        });
        let opts = FrameOpts {
            anchor: [w as f32 - 13.0, 13.0],
            scale: z,
            opacity: e,
            bd_xform: [0.0, 0.0, 1.0 / w as f32, 1.0 / h as f32],
            ..Default::default()
        };
        let pm = surf.render_offscreen(&mut dl, opts, w, h).unwrap();
        assert!(pm.data().chunks_exact(4).all(|c| c[..3].iter().all(|&v| v <= c[3])));
        let center_a = pm.data()[((64 * w + 80) * 4 + 3) as usize];
        assert!(center_a >= prev_center_a, "center alpha regressed at t={t}: {center_a} < {prev_center_a}");
        prev_center_a = center_a;
    }
    assert!(prev_center_a >= 240);
}

pub struct Flyout {
    pub hwnd: HWND,
    pub kind: crate::menubar::Extra,
    origin: Option<(HWND,u32)>,
    content: Box<dyn Content>,
    dpi: f32,
    right_px: i32, // the anchor's right edge
    top_px: i32,
    work_area: windows::Win32::Foundation::RECT,
    notice_area:Option<windows::Win32::Foundation::RECT>,
    pos: (i32, i32),
    win_rect: Option<(i32, i32, u32, u32)>,
    mouse: Option<(f32, f32)>, // content coordinates
    hot: Option<u32>,
    press: Option<u32>,
    spots: Vec<Spot>,
    gpu: Option<GpuSurface>,
    last_gpu_gen: u64,
    draw_list: GpuDrawList,
    under: Option<Pixmap>,
    under_gen: u64,
    under_size: (u32, u32),
    under_blur_key: Option<(u64, u32, bool)>,
    light_glass: bool,
    last_ch: Option<f32>,
    last_overflow: bool,
    feed: crate::backdrop::PanelFeed,
    tracking: bool,
    pub stay_open: bool,
    tray_menu: Option<MenuWatch>,
    /// a window panel: stays open, can be dragged, minimized and zoomed to fill the screen
    window: bool,
    /// where the user dragged the window to (screen px of its top-left), if anywhere
    moved: Option<(i32, i32)>,
    /// scale and content origin (DIPs) of the last render, for mapping the mouse
    view: (f32, f32, f32),
    resume_ms:f32,
    born: std::time::Instant,
    anim_timer: bool,
    /// a panel taller than the screen scrolls: how far (DIPs), and how far it can
    scroll: f32,
    overflow: f32,
    #[cfg(test)]
    frames_rendered: u64,
}

impl Flyout {
    pub fn active_origin(&self)->Option<(HWND,u32)> {
        self.origin.filter(|_|unsafe{GetForegroundWindow()==self.hwnd})
    }

    pub fn restore_focus(&self) {
        let Some((h,pid))=self.active_origin() else{return};
        unsafe {
            if pid!=0 && crate::shell::window_pid(h)==pid && IsWindowVisible(h).as_bool()
                && !IsIconic(h).as_bool() && windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled(h).as_bool() {
                let _=SetForegroundWindow(h);
            }
        }
    }
    /// Open under the menu bar item whose right edge is `right_px`; `top_px` is the bar's bottom.
    pub fn open(kind: crate::menubar::Extra, content: Box<dyn Content>, right_px: i32, top_px: i32, dpi: f64) -> Flyout {
        let notice = (kind == crate::menubar::Extra::Notifications).then(crate::display::cursor_work_area);
        let notice_area = notice.map(|v| v.0);
        let (work_area, resolved_dpi) = if let Some((r, scale)) = notice {
            (r, scale)
        } else if let Some((r, scale)) = content.centered_work_area() {
            (r, scale)
        } else if kind.centred() {
            crate::display::cursor_work_area()
        } else if right_px != 0 || top_px != 0 {
            let (r, scale) = crate::display::work_at(windows::Win32::Foundation::POINT { x: right_px, y: top_px.max(0) });
            (r, if dpi > 0.0 { dpi } else { scale })
        } else {
            crate::display::cursor_work_area()
        };
        let dpi = resolved_dpi;
        let top_px = notice_area.map_or(top_px, |r| r.top + (10.0 * dpi) as i32);
        let window = kind.is_window();
        let prior = unsafe { GetForegroundWindow() };
        let origin = (!kind.centred() && !prior.0.is_null()).then(|| (prior, crate::shell::window_pid(prior)));
        let resume_ms = finish_exit(Some(kind));
        let hwnd = create_window(window);
        let mut f = Flyout {
            hwnd, kind, content, notice_area, origin, dpi: dpi as f32, right_px, top_px, work_area,
            pos: (0, 0), win_rect: None, mouse: None, hot: None, press: None, spots: Vec::new(),
            gpu: None, last_gpu_gen: 0, draw_list: GpuDrawList::new(), under: None, under_gen: 0, under_size: (0, 0),
            under_blur_key: None, light_glass: false, last_ch: None, last_overflow: false,
            feed: Default::default(), tracking: false, stay_open: window, tray_menu: None, window, moved: None,
            view: (dpi as f32, 0.0, 0.0), resume_ms, born: std::time::Instant::now(), anim_timer: false,
            scroll: 0.0, overflow: 0.0,
            #[cfg(test)]
            frames_rendered: 0,
        };
        f.content.opened(hwnd.0 as isize);
        // the animation starts once it can be seen: setting up the content can take a while (Control Center)
        f.born = std::time::Instant::now()-std::time::Duration::from_secs_f32(resume_ms/1000.);
        f.render();
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = SetForegroundWindow(hwnd);
            let _ = SetFocus(hwnd);
            if !f.kind.centred() { crate::backdrop::PanelFeed::arm(hwnd); }
            let p = f.content.period_ms();
            if p > 0 {
                SetTimer(hwnd, TIMER_TICK, p, None);
            }
        }
        f
    }

    fn surface_name(&self) -> &'static str {
        use crate::menubar::Extra;
        match self.kind {
            Extra::ControlCenter => "ControlCenter",
            Extra::Launchpad => "Launchpad",
            Extra::Spotlight => "Spotlight",
            Extra::Notifications => "Notifications",
            Extra::Clipboard => "Clipboard",
            Extra::SysMon => "SysMon",
            Extra::Tray => "Tray",
            Extra::Settings => "Settings",
        }
    }

    /// Close immediately with no exit-fade timer (used after Snip captures the live screen on top).
    pub fn close_immediate(&mut self) {
        unsafe {
            let _ = KillTimer(self.hwnd, TIMER_TRAY_MENU);
            let _ = KillTimer(self.hwnd, TIMER_TICK);
            let _ = KillTimer(self.hwnd, crate::backdrop::PANEL_TIMER);
        }
        self.content.closing();
        PANEL_CLOSED.with(|t| t.set(Some(std::time::Instant::now())));
        self.feed = Default::default();
        self.anim_timer = false;
        self.under = None;
        self.under_blur_key = None;
        if let Some(g) = self.gpu.as_mut() {
            g.release_transient();
        }
        self.gpu = None;
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }

    pub fn close(&mut self) {
        unsafe { let _ = KillTimer(self.hwnd, TIMER_TRAY_MENU); }
        self.content.closing();
        PANEL_CLOSED.with(|t|t.set(Some(std::time::Instant::now())));
        unsafe { let _ = KillTimer(self.hwnd,crate::backdrop::PANEL_TIMER); }
        self.feed = Default::default();
        self.anim_timer = false;
        self.under = None;
        self.under_blur_key = None;
        unsafe {
            if !motion() || IsIconic(self.hwnd).as_bool() {
                if let Some(g) = self.gpu.as_mut() {
                    g.release_transient();
                }
                self.gpu = None;
                let _ = DestroyWindow(self.hwnd);
                return;
            }
            finish_exit(None);
            let _=KillTimer(self.hwnd,TIMER_TICK);
            let ex=GetWindowLongW(self.hwnd,GWL_EXSTYLE);
            SetWindowLongW(self.hwnd,GWL_EXSTYLE,ex|WS_EX_TRANSPARENT.0 as i32);
            let opacity=gfx::reveal(self.born.elapsed().as_secs_f32()*1000./PANEL_IN_MS);
            if let Some(g) = self.gpu.as_mut() {
                g.clear_backdrop();
                g.trim_textures(0);
                let _ = g.set_opacity(opacity);
            }
            let gpu = self.gpu.take();
            EXIT.with(|c| *c.borrow_mut() = Some(Exit { hwnd: self.hwnd, kind: self.kind, began: std::time::Instant::now(), opacity, gpu }));
            if SetTimer(self.hwnd,TIMER_EXIT,10,None)==0 {finish_exit(None);}
        }
    }

    fn to_content(&self, x: i32, y: i32) -> (f32, f32) {
        let (s, ox, oy) = self.view;
        (x as f32 / s - ox, y as f32 / s - oy)
    }

    pub fn sync_settings(&mut self,c:&crate::config::Config){self.content.sync_settings(c);self.render();}

    /// Start a title-bar drag: Windows moves the window until the button comes up.
    fn drag_window(&mut self) {
        unsafe {
            let _ = windows::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture();
            SendMessageW(self.hwnd, WM_NCLBUTTONDOWN, WPARAM(HTCAPTION as usize), LPARAM(0));
            let mut r = windows::Win32::Foundation::RECT::default();
            if GetWindowRect(self.hwnd, &mut r).is_ok() {
                self.moved = Some((r.left, r.top));
            }
        }
    }

    fn spot_at(&self, p: (f32, f32)) -> Option<Spot> {
        // last drawn wins: rows first, buttons inside them after
        self.spots.iter().rev().find(|s| p.0 >= s.x && p.0 < s.x + s.w && p.1 >= s.y && p.1 < s.y + s.h).copied()
    }

    fn frac(s: &Spot, p: (f32, f32)) -> f32 {
        ((p.0 - s.x) / s.w.max(1.0)).clamp(0.0, 1.0)
    }

    /// Returns true when the flyout should close (and the Cmd to run after).
    pub fn handle(&mut self, e: FlyEv) -> Option<Cmd> {
        let mut cmd = Cmd::None;
        match e {
            FlyEv::Move(x, y) => {
                if !self.tracking {
                    let mut t = TRACKMOUSEEVENT { cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: self.hwnd, dwHoverTime: 0 };
                    unsafe {
                        let _ = TrackMouseEvent(&mut t);
                    }
                    self.tracking = true;
                }
                let p = self.to_content(x, y);
                self.mouse = Some(p);
                if let Some(id) = self.press {
                    if let Some(s) = self.spots.iter().find(|s| s.id == id).copied() {
                        cmd = self.content.drag(id, Self::frac(&s, p));
                    }
                }
                let hot = self.spot_at(p).map(|s| s.id);
                let changed = hot != self.hot;
                if changed {
                    self.hot = hot;
                    self.content.hover(hot);
                }
                // Coalesce high-rate pointer events at the existing display tick. Never
                // delay slider writes or schedule a radio/media poll for light movement.
                if self.pointer_light() {
                    self.anim_timer=true;
                    return None;
                }
                if !changed && self.press.is_none() && !self.content.redraw_on_move() {
                    return None; // nothing under the mouse looks different
                }
            }
            FlyEv::Leave => {
                self.tracking = false;
                self.mouse = None;
                if self.hot.take().is_some() {
                    self.content.hover(None);
                }
            }
            FlyEv::Down(x, y) => {
                let p = self.to_content(x, y);
                if let Some(s) = self.spot_at(p) {
                    self.press = Some(s.id);
                    self.content.press(s.id, Self::frac(&s, p));
                } else if self.window && self.content.drag_area(p.0, p.1) {
                    self.drag_window();
                }
            }
            FlyEv::Up(x, y) => {
                let p = self.to_content(x, y);
                if let Some(id) = self.press.take() {
                    if let Some(s) = self.spots.iter().find(|s| s.id == id).copied() {
                        self.content.release(id, Self::frac(&s, p));
                    }
                    if let Some(target)=self.spot_at(p).map(|s|s.id).filter(|v|*v!=id){
                        self.content.drop_on(id,target);
                    }
                    if self.spot_at(p).is_some_and(|s| s.id == id) {
                        let s = self.spot_at(p).unwrap();
                        let (scale, ox, oy) = self.view;
                        let anchor = (self.pos.0 + ((ox + s.x) * scale).round() as i32,
                                      self.pos.1 + ((oy + s.y + s.h) * scale).round() as i32);
                        cmd = self.content.click_at(id, Self::frac(&s, p), self.hwnd, anchor);
                    }
                }
            }
            FlyEv::RightUp(x, y) => {
                if let Some(s) = self.spot_at(self.to_content(x, y)) {
                    cmd = self.content.right_click(s.id);
                }
            }
            FlyEv::Wheel(d) if self.overflow > 0.0 && self.content.glass().is_none() => {
                // a panel cut to the screen's height: the wheel (or two fingers) scrolls it
                let before = self.scroll;
                self.scroll = (self.scroll - d as f32 / 120.0 * 56.0).clamp(0.0, self.overflow);
                if let Some(m) = self.mouse.as_mut() {
                    m.1 += self.scroll - before;
                }
                self.hot = self.mouse.and_then(|p| self.spot_at(p)).map(|s| s.id);
            }
            FlyEv::Wheel(d) => self.content.wheel(d),
            FlyEv::HWheel(d) => self.content.hwheel(d),
            FlyEv::Char(c) => cmd = self.content.char(c),
            FlyEv::Key(0x1B) => {
                cmd=self.content.escape();
                if matches!(cmd,Cmd::Close) {self.restore_focus();}
            }
            FlyEv::Key(vk) => cmd = self.content.key(vk),
            FlyEv::Deactivated => {
                if !self.stay_open && self.tray_menu.is_none() {
                    cmd = Cmd::Close;
                }
            }
            FlyEv::TrayCheck => {
                // No redraw or focus stealing while another process runs its menu loop.
                return self.tray_menu.as_mut()
                    .and_then(|m| m.dismiss(self.hwnd).then_some(Cmd::Close));
            }
            FlyEv::Glass => {
                let (bw, bh) = self.gpu.as_ref().map(|g| g.size()).unwrap_or(self.under_size);
                if bw == 0 || bh == 0 { return None; }
                let pm = self.feed.frame(self.hwnd, self.pos, bw, bh, self.under.as_ref())?;
                if self.content.clear_glass() {
                    let s = self.dpi;
                    let pad = (MARGIN * s).round() as i32;
                    let luma = gfx::backdrop_luma(
                        &pm,
                        pad,
                        pad,
                        (pm.width() as i32 - 2 * pad).max(1),
                        (pm.height() as i32 - 2 * pad).max(1),
                    );
                    self.light_glass = if self.light_glass { luma > 0.48 } else { luma > 0.58 };
                }
                self.under_size = (pm.width(), pm.height());
                self.under_gen = self.under_gen.wrapping_add(1).max(1);
                self.under = Some(pm);
                self.under_blur_key = None;
            }
            FlyEv::Tick => {
                self.content.tick();
                if !self.content.needs_redraw_on_tick() {
                    self.keep_ticking();
                    return None;
                }
            }
            FlyEv::Data => self.content.data(),
            FlyEv::DpiChanged(dpi_u32, suggested) => {
                let new_s = (dpi_u32 as f32 / 96.0).clamp(1.0, 4.0);
                // Guard against recursive SetWindowPos DPI oscillation
                if (new_s - self.dpi).abs() < 0.005 {
                    return None;
                }
                self.dpi = new_s;
                let pt = if suggested.right > suggested.left {
                    windows::Win32::Foundation::POINT {
                        x: (suggested.left + suggested.right) / 2,
                        y: (suggested.top + suggested.bottom) / 2,
                    }
                } else {
                    windows::Win32::Foundation::POINT { x: self.pos.0 + 16, y: self.pos.1 + 16 }
                };
                self.work_area = crate::display::work_at(pt).0;
                if self.window && suggested.right > suggested.left {
                    self.moved = Some((suggested.left, suggested.top));
                }
                self.under = None;
                self.under_blur_key = None;
                self.win_rect = None;
            }
            FlyEv::DisplayChanged => {
                let pt = windows::Win32::Foundation::POINT { x: self.pos.0 + 16, y: self.pos.1 + 16 };
                let (wa, mon_dpi) = crate::display::work_at(pt);
                self.work_area = wa;
                self.dpi = (mon_dpi as f32).clamp(1.0, 4.0);
                self.under = None;
                self.under_blur_key = None;
                self.win_rect = None;
            }
        }
        match cmd {
            Cmd::None => {}
            Cmd::TrayMenu(owner) => unsafe {
                if SetTimer(self.hwnd, TIMER_TRAY_MENU, 16, None) != 0 {
                    self.tray_menu = Some(MenuWatch::new(owner));
                }
            },
            Cmd::Emit(ev) => {
                push(ev);
            }
            cmd => return Some(cmd),
        }
        self.render();
        None
    }

    pub fn render(&mut self) {
        // A minimized window panel is not drawn: UpdateLayeredWindow with a position puts it back on screen while
        // Windows still has it minimized, a picture that takes no clicks (Settings "froze" after the yellow
        // light, #33). Back from minimized, WM_SIZE (SIZE_RESTORED) draws it again.
        if unsafe { IsIconic(self.hwnd).as_bool() } {
            self.anim_timer = false; // and no frames for it meanwhile
            return;
        }
        self.render_panel();
        self.keep_ticking();
    }

    /// Whether the open zoom or the content is moving: then the main loop ticks this flyout once per screen
    /// refresh (`animating`, `anim_tick`). A 15 ms timer used to: it runs at 64 Hz, which skips a few steps a
    /// second on a 60 Hz screen and is under half the frames at 144 Hz.
    fn pointer_light(&self) -> bool {
        use crate::menubar::Extra;
        matches!(self.kind, Extra::ControlCenter | Extra::Notifications | Extra::Tray)
    }

    fn is_opening(&self) -> bool {
        let dur = if self.content.glass().is_some() { GLASS_IN_MS } else { PANEL_IN_MS };
        motion() && self.content.motion() && self.born.elapsed().as_secs_f32() * 1000.0 < dur + 40.0 // one frame past the end, so the last one is whole
    }

    fn keep_ticking(&mut self) {
        self.anim_timer = self.is_opening() || self.content.animating();
    }

    pub fn animating(&self) -> bool {
        self.anim_timer
    }

    /// One animation frame, from the main loop (called once per refresh via DwmFlush).
    pub fn anim_tick(&mut self) {
        // Animation frames must not launch radio, battery or media queries.
        // Their real WM_TIMER and data notifications still go through handle().
        if self.pointer_light() {
            if self.kind == crate::menubar::Extra::Notifications && self.content.animating() {
                self.content.tick();
            }
            self.render();
        } else if self.is_opening() {
            self.content.tick();
            self.render();
        } else {
            let _ = self.handle(FlyEv::Tick);
        }
    }

    fn raw_under(x:i32,y:i32,pw:u32,ph:u32)->Option<Pixmap> {
        gfx::capture_screen(x, y, pw, ph).or_else(|| {
            let mut p = Pixmap::new(pw, ph)?;
            p.fill(Color::from_rgba8(0x30, 0x30, 0x34, 0xFF));
            Some(p)
        })
    }

    fn ensure_gpu_created(&mut self) -> Option<&mut GpuSurface> {
        if self.gpu.is_none() {
            let name = self.surface_name();
            self.gpu = GpuSurface::new(self.hwnd, name).ok();
            if let Some(g) = self.gpu.as_ref() {
                self.last_gpu_gen = g.generation();
            }
        }
        if let Some(g) = self.gpu.as_mut() {
            let gen = g.generation();
            if gen != self.last_gpu_gen {
                self.last_gpu_gen = gen;
                self.under_blur_key = None;
            }
            return Some(g);
        }
        None
    }

    fn ensure_gpu(&mut self, pw: u32, ph: u32) -> Option<&mut GpuSurface> {
        if self.gpu.is_none() {
            let name = self.surface_name();
            self.gpu = GpuSurface::new(self.hwnd, name).ok();
            if let Some(g) = self.gpu.as_ref() {
                self.last_gpu_gen = g.generation();
            }
        }
        if let Some(g) = self.gpu.as_mut() {
            let gen = g.generation();
            if gen != self.last_gpu_gen {
                self.last_gpu_gen = gen;
                self.under_blur_key = None;
            }
            if g.resize(pw, ph).is_ok() {
                return Some(g);
            }
        }
        None
    }

    fn place_window(&mut self, x: i32, y: i32, pw: u32, ph: u32, hit_rect: (i32, i32, i32, i32)) {
        HIT_BOUNDS.with(|m| m.borrow_mut().insert(self.hwnd.0 as isize, hit_rect));
        let rect = (x, y, pw, ph);
        if self.win_rect != Some(rect) {
            unsafe {
                let _ = SetWindowPos(
                    self.hwnd,
                    HWND::default(),
                    x,
                    y,
                    pw as i32,
                    ph as i32,
                    SWP_NOACTIVATE | SWP_NOZORDER,
                );
            }
            self.win_rect = Some(rect);
        }
    }

    fn ensure_gpu_backdrop(&mut self, blur_px: f32, clamp_edge: bool) -> [f32; 4] {
        let Some(bg) = self.under.as_ref() else {
            return [0.0; 4];
        };
        let (bw, bh) = (bg.width(), bg.height());
        let tag = self.under_gen.max(1);
        let blur_key = (tag, (blur_px * 10.0).round() as u32, clamp_edge);
        if let Some(gpu) = self.gpu.as_mut() {
            let gen = gpu.generation();
            if gen != self.last_gpu_gen {
                self.last_gpu_gen = gen;
                self.under_blur_key = None;
            }
            if gpu.upload_backdrop(tag, bg) && self.under_blur_key != Some(blur_key) {
                if gpu.blur_backdrop(blur_px, clamp_edge) {
                    self.under_blur_key = Some(blur_key);
                }
            }
        }
        [0.0, 0.0, 1.0 / bw.max(1) as f32, 1.0 / bh.max(1) as f32]
    }

    fn render_glass(&mut self, ch: f32) {
        let w = self.content.width() - 2.0 * MARGIN;
        let (padx, pady) = self.content.padding();
        let s = self.dpi;
        let panel_h = ch + 2.0 * pady;
        let top = self.content.glass_top();
        let full_h = top.map_or(panel_h, |t| t.1 + 2.0 * pady);
        let (pw, ph) = (((w + 2.0 * MARGIN) * s).ceil() as u32, ((full_h + 2.0 * MARGIN) * s).ceil() as u32);
        let wa = self.content.centered_work_area().map_or(self.work_area, |(r, _)| r);
        let mon_w = (wa.right - wa.left).max(1);
        let mon_h = (wa.bottom - wa.top).max(1);
        let x = wa.left + (mon_w - pw as i32) / 2;
        let min_y = if self.top_px >= wa.top && self.top_px < wa.bottom {
            (self.top_px - (40.0 * s) as i32).max(wa.top)
        } else {
            wa.top
        };
        let y = if self.content.centered_work_area().is_some() {
            wa.top + (mon_h - ph as i32) / 2
        } else {
            match top {
                // a fixed top, growing down
                Some((f, _)) => (wa.top + (mon_h as f32 * f) as i32 - (MARGIN * s) as i32).max(min_y),
                // centred, a little above the middle as macOS places it, and never under the menu bar
                None => (wa.top + (mon_h - ph as i32) / 2 - (24.0 * s) as i32).max(min_y),
            }
        };
        self.pos = (x, y);
        let m_px = (MARGIN * s).round() as i32;
        let hit_rect = (m_px, m_px, m_px + (w * s).round() as i32, m_px + (panel_h * s).round() as i32);
        self.place_window(x, y, pw, ph, hit_rect);

        if self.under.is_none() || self.under_size != (pw, ph) {
            self.under = Self::raw_under(x, y, pw, ph);
            self.under_size = (pw, ph);
            self.under_gen = self.under_gen.wrapping_add(1).max(1);
            self.under_blur_key = None;
        }
        let first_gpu = self.gpu.is_none();
        if self.ensure_gpu(pw, ph).is_none() {
            return;
        }
        let bd_xform = self.ensure_gpu_backdrop(17.0 * s, false);
        if first_gpu {
            self.born = std::time::Instant::now() - std::time::Duration::from_secs_f32(self.resume_ms / 1000.0);
        }

        let (ox, oy) = (MARGIN + padx, MARGIN + pady);
        let mut spots = Vec::new();
        let t = if motion() && self.content.motion() { self.born.elapsed().as_secs_f32() } else { 1.0 };
        let opening = t * 1000.0 < GLASS_IN_MS;

        let dl = &mut self.draw_list;
        dl.clear();
        dl.push_plate(PlateSpec {
            rect: [MARGIN * s, MARGIN * s, w * s, panel_h * s],
            radius: GLASS_R * s,
            dpi: s,
            style: PlateStyle::FrostedPanel,
            bevel_band: 16.0 * s,
            shadow_alpha: 0x70 as f32 / 255.0,
            shadow_radius: 12.0 * s,
            shadow_drop: 5.0 * s,
            rim_alpha: 1.0,
            alpha: 1.0,
            ..Default::default()
        });
        dl.push_offset((ox * s).round(), (oy * s).round());
        if let Some(gpu) = self.gpu.as_mut() {
            let mut ui = Ui {
                target: UiTarget::Gpu { surf: gpu, dl },
                s,
                ox: 0.0,
                oy: 0.0,
                mouse: self.mouse,
                pressed: self.press,
                spots: &mut spots,
                w: w - 2.0 * padx,
                fs: s,
                still: true,
                light_glass: false,
                layer_alpha: 1.0,
                layer_zoom: None,
            };
            self.content.draw(&mut ui);
        }
        dl.pop_offset();

        self.spots = spots;
        self.view = (s, ox, oy);
        self.content.placed(&self.spots, (x + (ox * s) as i32, y + (oy * s) as i32), s);

        let opts = if opening {
            let u = crate::gfx::reveal(t * 1000.0 / GLASS_IN_MS);
            let z = 0.935 + 0.065 * u;
            let a = crate::gfx::reveal(t / 0.16);
            FrameOpts {
                anchor: [pw as f32 / 2.0, (MARGIN + panel_h / 2.0) * s],
                scale: z,
                opacity: a,
                bd_xform,
                ..Default::default()
            }
        } else {
            FrameOpts { bd_xform, ..Default::default() }
        };
        let mut device_recovered = false;
        if let Some(gpu) = self.gpu.as_mut() {
            if gpu.render(&mut self.draw_list, opts).is_ok() {
                #[cfg(test)]
                {
                    self.frames_rendered += 1;
                }
            }
            let gen = gpu.generation();
            if gen != self.last_gpu_gen {
                self.last_gpu_gen = gen;
                self.under_blur_key = None;
                device_recovered = true;
            }
        }
        if device_recovered {
            self.ensure_gpu_backdrop(17.0 * s, false);
            push(Ev::Fly(self.hwnd.0 as isize, FlyEv::Tick));
        }
    }

    fn render_panel(&mut self) {
        if let Some(ch) = self.content.glass() {
            return self.render_glass(ch);
        }
        let w = self.content.width() - 2.0 * MARGIN; // the width includes the shadow margin, as in Flyout.cs
        let (padx, pady) = self.content.padding();
        let s = self.dpi;
        let cw = w - 2.0 * padx;
        let max_h = 1000.0;
        let pw = ((w + 2.0 * MARGIN) * s).ceil() as u32;
        let (ox, oy) = (MARGIN + padx, MARGIN + pady);

        use crate::menubar::Extra;
        let control = !self.kind.centred();
        let clear = control && self.content.clear_glass();
        let floating = clear && self.content.floating_cards();
        let blur_dip = self.content.blur_dip();
        let ptr_light = self.pointer_light();

        let wa = self.notice_area.unwrap_or(self.work_area);
        let base_top = if self.kind.centred() {
            if self.top_px >= wa.top && self.top_px < wa.bottom {
                self.top_px - (7.0 * s) as i32
            } else {
                wa.top + (28.0 * s) as i32
            }
        } else {
            self.top_px - (7.0 * s) as i32
        };
        let top_y = self.moved.map_or(base_top, |m| m.1);
        let room = (wa.bottom - top_y) as f32 / s - 2.0 * MARGIN;
        let win_w = pw as i32;
        let x = if self.kind.centred() {
            wa.left + (wa.right - wa.left - win_w) / 2
        } else {
            self.right_px + (MARGIN * s) as i32 - win_w
        };
        let min_x = wa.left + (8.0 * s) as i32;
        let max_x = (wa.right - win_w - (4.0 * s) as i32).max(min_x);
        let x = x.clamp(min_x, max_x);
        let x = self.notice_area.map_or(x, |r| (r.right - win_w - (4.0 * s) as i32).max(r.left));
        let y = base_top;
        let (x, y) = self.moved.unwrap_or((x, y));

        if control && self.under.is_none() && self.gpu.is_none() {
            let max_px = ((room.max(160.).min(if matches!(self.kind, Extra::Notifications) { 1000. } else { 680. }) + 2. * MARGIN) * s).ceil() as u32;
            let seed_h = match self.kind {
                Extra::Tray => max_px.min((340. * s).ceil() as u32).max((180. * s).ceil() as u32),
                _ => max_px.max((490. * s).ceil() as u32),
            };
            self.under = Self::raw_under(x, y, pw, seed_h);
            self.under_size = (pw, seed_h);
            self.under_gen = self.under_gen.wrapping_add(1).max(1);
            self.under_blur_key = None;
            if clear {
                if let Some(bg) = self.under.as_ref() {
                    let pad = (MARGIN * s).round() as i32;
                    let luma = gfx::backdrop_luma(bg, pad, pad, (bg.width() as i32 - 2 * pad).max(1), (bg.height() as i32 - 2 * pad).max(1));
                    self.light_glass = if self.light_glass { luma > 0.48 } else { luma > 0.58 };
                }
            }
        }

        let first_gpu = self.gpu.is_none();
        if self.ensure_gpu_created().is_none() {
            return;
        }
        let mut bd_xform = if control {
            self.ensure_gpu_backdrop(if clear { blur_dip * s } else { 17.0 * s }, clear)
        } else {
            [0.0; 4]
        };

        let mut est_ch = self.content.fixed_height().or(self.last_ch).unwrap_or(380.0);
        let mut panel_h = (est_ch + 2.0 * pady).min(max_h).min(room.max(160.0));
        let mut spots = Vec::new();
        let mut eff_oy = oy;

        for pass in 0..2 {
            self.overflow = (est_ch + 2.0 * pady - panel_h).max(0.0);
            self.scroll = self.scroll.clamp(0.0, self.overflow);
            eff_oy = oy - self.scroll;
            spots.clear();

            let dl = &mut self.draw_list;
            dl.clear();
            if !floating {
                if control {
                    let style = if clear {
                        if self.light_glass { PlateStyle::ClearLight } else { PlateStyle::ClearDark }
                    } else {
                        PlateStyle::FrostedPanel
                    };
                    dl.push_plate(PlateSpec {
                        rect: [MARGIN * s, MARGIN * s, w * s, panel_h * s],
                        radius: GLASS_R * s,
                        dpi: s,
                        style,
                        bevel_band: if clear { 10.0 * s } else { 16.0 * s },
                        shadow_alpha: if clear {
                            if self.light_glass { 22.0 / 255.0 } else { 52.0 / 255.0 }
                        } else {
                            0x70 as f32 / 255.0
                        },
                        shadow_radius: if clear { 7.0 * s } else { 12.0 * s },
                        shadow_drop: if clear { 2.6 * s } else { 5.0 * s },
                        rim_alpha: 1.0,
                        alpha: 1.0,
                        ..Default::default()
                    });
                } else {
                    let fill = self.content.panel_fill();
                    dl.push_plate(PlateSpec {
                        rect: [MARGIN * s, MARGIN * s, w * s, panel_h * s],
                        radius: 16.0 * s,
                        dpi: s,
                        style: PlateStyle::ClearDark,
                        tint_rgba: gpu_ui::rgba8_f32(fill),
                        shadow_alpha: 0.5,
                        shadow_radius: 13.0 * s,
                        shadow_drop: 6.0 * s,
                        rim_alpha: 0.0,
                        alpha: 1.0,
                        ..Default::default()
                    });
                    dl.push_rrect_outlined(
                        MARGIN * s,
                        MARGIN * s,
                        w * s,
                        panel_h * s,
                        16.0 * s,
                        gpu_ui::rgba8_f32(fill),
                        1.0 * s,
                        gpu_ui::rgba8_f32(white(0x2A)),
                    );
                }
            }

            dl.push_offset((ox * s).round(), (eff_oy * s).round());
            let measured_ch = if let Some(h) = self.content.fixed_height() {
                h
            } else if let Some(gpu) = self.gpu.as_mut() {
                let mut ui = Ui {
                    target: UiTarget::Gpu { surf: gpu, dl },
                    s,
                    ox: 0.0,
                    oy: 0.0,
                    mouse: self.mouse,
                    pressed: self.press,
                    spots: &mut spots,
                    w: cw,
                    fs: s,
                    still: true,
                    light_glass: clear && self.light_glass,
                    layer_alpha: 1.0,
                    layer_zoom: None,
                };
                let ch = if self.overflow > 0.0 {
                    let (sc, ov) = (self.scroll, self.overflow);
                    let fade = [if sc > 0.5 { 18.0 } else { 0.0 }, if sc < ov - 0.5 { 18.0 } else { 0.0 }, 0.0, 0.0];
                    let content = &mut self.content;
                    let mut out_h = 0.0;
                    ui.layer(-padx, sc - pady + 1.0, w, panel_h - 2.0, 1.0, 1.0, fade, |ui| {
                        out_h = content.draw(ui);
                    });
                    out_h
                } else {
                    self.content.draw(&mut ui)
                };
                if ptr_light && !floating {
                    ui.panel_light(padx, pady, ch);
                }
                ch
            } else {
                est_ch
            };
            dl.pop_offset();

            let next_panel_h = (measured_ch + 2.0 * pady).min(max_h).min(room.max(160.0));
            let next_overflow = (measured_ch + 2.0 * pady - next_panel_h).max(0.0) > 0.0;
            let mismatch = self.last_ch.is_none()
                || (panel_h - next_panel_h).abs() > 0.25
                || (self.overflow > 0.0) != next_overflow;
            self.last_ch = Some(measured_ch);
            self.last_overflow = next_overflow;
            est_ch = measured_ch;
            panel_h = next_panel_h;
            if pass == 0 && mismatch && (!floating || next_overflow) {
                continue;
            }
            break;
        }

        let total_h = ((panel_h + 2.0 * MARGIN) * s).ceil() as u32;
        if control && total_h > self.under_size.1 {
            self.under = Self::raw_under(x, y, pw, total_h);
            self.under_size = (pw, total_h);
            self.under_gen = self.under_gen.wrapping_add(1).max(1);
            self.under_blur_key = None;
            bd_xform = self.ensure_gpu_backdrop(if clear { blur_dip * s } else { 17.0 * s }, clear);
        }

        self.spots = spots;
        self.view = (s, ox, eff_oy);
        self.pos = (x, y);
        let m_px = (MARGIN * s).round() as i32;
        let hit_rect = (m_px, m_px, m_px + (w * s).round() as i32, m_px + (panel_h * s).round() as i32);
        self.place_window(x, y, pw, total_h, hit_rect);
        self.content.placed(&self.spots, (x + (ox * s) as i32, y + (eff_oy * s) as i32), s);

        if first_gpu {
            self.born = std::time::Instant::now() - std::time::Duration::from_secs_f32(self.resume_ms / 1000.0);
        }
        let t = if motion() && self.moved.is_none() {
            (self.born.elapsed().as_secs_f32() * 1000.0 / PANEL_IN_MS).min(1.0)
        } else {
            1.0
        };
        let opts = if t < 1.0 {
            let e = crate::gfx::reveal(t);
            let z = 0.96 + 0.04 * e;
            let ax = if self.kind.centred() { pw as f32 / 2.0 } else { pw as f32 - MARGIN * s };
            let ay = if self.kind.centred() { total_h as f32 / 2.0 } else { MARGIN * s };
            FrameOpts { anchor: [ax, ay], scale: z, opacity: e, bd_xform, ..Default::default() }
        } else {
            FrameOpts { bd_xform, ..Default::default() }
        };

        let mut device_recovered = false;
        if let Some(gpu) = self.gpu.as_mut() {
            if gpu.resize(pw, total_h).is_ok() {
                if gpu.render(&mut self.draw_list, opts).is_ok() {
                    #[cfg(test)]
                    {
                        self.frames_rendered += 1;
                    }
                }
                let gen = gpu.generation();
                if gen != self.last_gpu_gen {
                    self.last_gpu_gen = gen;
                    self.under_blur_key = None;
                    device_recovered = true;
                }
            }
        }
        if device_recovered && control {
            self.ensure_gpu_backdrop(if clear { blur_dip * s } else { 17.0 * s }, clear);
            push(Ev::Fly(self.hwnd.0 as isize, FlyEv::Tick));
        }
    }

}

/// Render a single `Content` panel offscreen via D3D11 readback and write `{name}.png` to `out_dir`.
pub fn render_content_sample(
    name: &str,
    content: &mut dyn Content,
    control: bool,
    out_dir: &std::path::Path,
) -> Result<(String, gpu_ui::SurfaceTelemetry), String> {
    let _ = std::fs::create_dir_all(out_dir);
    let s = 1.5f32;

    let make_backdrop = |pw: u32, ph: u32| -> Pixmap {
        let mut bd = Pixmap::new(pw, ph).unwrap();
        let d = bd.data_mut();
        for py in 0..ph {
            for px in 0..pw {
                let o = ((py * pw + px) * 4) as usize;
                let u = px as f32 / pw.max(1) as f32;
                let v = py as f32 / ph.max(1) as f32;
                let r = (36.0 + 92.0 * u + 44.0 * (1.0 - v)).clamp(0.0, 255.0) as u8;
                let g = (52.0 + 70.0 * v + 32.0 * u).clamp(0.0, 255.0) as u8;
                let b = (96.0 + 110.0 * (1.0 - u) + 30.0 * v).clamp(0.0, 255.0) as u8;
                d[o] = b;
                d[o + 1] = g;
                d[o + 2] = r;
                d[o + 3] = 255;
            }
        }
        bd
    };

    let w = content.width() - 2.0 * MARGIN;
    let (padx, pady) = content.padding();
    let cw = w - 2.0 * padx;
    let is_glass = content.glass().is_some();
    let clear = control && content.clear_glass();
    let floating = clear && content.floating_cards();
    let blur_dip = if is_glass || !clear { 17.0 } else { content.blur_dip() };

    let mut spots = Vec::new();
    let ch = if let Some(h) = content.glass().or_else(|| content.fixed_height()) {
        h
    } else {
        let mut ui = Ui {
            target: UiTarget::Measure,
            s, ox: MARGIN + padx, oy: MARGIN + pady, mouse: None, pressed: None, spots: &mut spots,
            w: cw, fs: s, still: true, light_glass: false, layer_alpha: 1.0, layer_zoom: None,
        };
        content.draw(&mut ui)
    };
    let panel_h = (ch + 2.0 * pady).min(860.0);
    let full_h = content.glass_top().map_or(panel_h, |t| t.1.min(panel_h + 60.0));
    let pw = ((w + 2.0 * MARGIN) * s).ceil() as u32;
    let ph = ((full_h + 2.0 * MARGIN) * s).ceil() as u32;

    let mut surf = GpuSurface::new_offscreen(name, pw, ph).map_err(|e| format!("{name}: GpuSurface::new_offscreen: {e}"))?;
    let bd = make_backdrop(pw, ph);
    surf.upload_backdrop(1, &bd);
    surf.blur_backdrop(blur_dip * s, clear);
    let bd_xform = [0.0, 0.0, 1.0 / pw.max(1) as f32, 1.0 / ph.max(1) as f32];

    let mut dl = GpuDrawList::new();
    if is_glass {
        dl.push_plate(PlateSpec {
            rect: [MARGIN * s, MARGIN * s, w * s, panel_h * s],
            radius: GLASS_R * s,
            dpi: s,
            style: PlateStyle::FrostedPanel,
            bevel_band: 16.0 * s,
            shadow_alpha: 0x70 as f32 / 255.0,
            shadow_radius: 12.0 * s,
            shadow_drop: 5.0 * s,
            rim_alpha: 1.0,
            alpha: 1.0,
            ..Default::default()
        });
    } else if !floating {
        if control {
            dl.push_plate(PlateSpec {
                rect: [MARGIN * s, MARGIN * s, w * s, panel_h * s],
                radius: GLASS_R * s,
                dpi: s,
                style: if clear { PlateStyle::ClearDark } else { PlateStyle::FrostedPanel },
                bevel_band: if clear { 10.0 * s } else { 16.0 * s },
                shadow_alpha: if clear { 52.0 / 255.0 } else { 0x70 as f32 / 255.0 },
                shadow_radius: if clear { 7.0 * s } else { 12.0 * s },
                shadow_drop: if clear { 2.6 * s } else { 5.0 * s },
                rim_alpha: 1.0,
                alpha: 1.0,
                ..Default::default()
            });
        } else {
            let fill = content.panel_fill();
            dl.push_plate(PlateSpec {
                rect: [MARGIN * s, MARGIN * s, w * s, panel_h * s],
                radius: 16.0 * s,
                dpi: s,
                style: PlateStyle::ClearDark,
                tint_rgba: gpu_ui::rgba8_f32(fill),
                shadow_alpha: 0.5,
                shadow_radius: 13.0 * s,
                shadow_drop: 6.0 * s,
                rim_alpha: 0.0,
                alpha: 1.0,
                ..Default::default()
            });
            dl.push_rrect_outlined(
                MARGIN * s, MARGIN * s, w * s, panel_h * s, 16.0 * s,
                gpu_ui::rgba8_f32(fill), 1.0 * s, gpu_ui::rgba8_f32(white(0x2A)),
            );
        }
    }
    dl.push_offset(((MARGIN + padx) * s).round(), ((MARGIN + pady) * s).round());
    spots.clear();
    {
        let mut ui = Ui {
            target: UiTarget::Gpu { surf: &mut surf, dl: &mut dl },
            s, ox: 0.0, oy: 0.0, mouse: None, pressed: None, spots: &mut spots,
            w: cw, fs: s, still: true, light_glass: false, layer_alpha: 1.0, layer_zoom: None,
        };
        content.draw(&mut ui);
    }
    dl.pop_offset();

    let pm = surf.render_offscreen(&mut dl, FrameOpts { bd_xform, ..Default::default() }, pw, ph)
        .map_err(|e| format!("{name}: render_offscreen: {e}"))?;
    let png_path = out_dir.join(format!("{name}.png"));
    if !GpuSurface::write_png(&pm, &png_path) {
        return Err(format!("{name}: write_png failed for {}", png_path.display()));
    }
    let tel = gpu_ui::snapshot_telemetry()
        .into_iter()
        .find(|t| t.name == name)
        .ok_or_else(|| format!("{name}: missing telemetry"))?;
    Ok((name.to_string(), tel))
}

/// Test aid: a glass window rendered through the production GPU pipeline over a mid-grey backdrop.
#[cfg(test)]
pub fn snapshot_glass(content: &mut dyn Content, s: f32) -> (u32, u32, Vec<u8>) {
    let w = content.width() - 2.0 * MARGIN;
    let (padx, pady) = content.padding();
    let panel_h = content.glass().unwrap() + 2.0 * pady;
    let (pw, ph) = (((w + 2.0 * MARGIN) * s).ceil() as u32, ((panel_h + 2.0 * MARGIN) * s).ceil() as u32);
    let mut surf = GpuSurface::new_offscreen("SnapshotGlass", pw, ph).expect("SnapshotGlass offscreen");
    let mut bd = Pixmap::new(pw, ph).unwrap();
    bd.fill(Color::from_rgba8(0x80, 0x80, 0x80, 255));
    surf.upload_backdrop(1, &bd);
    surf.blur_backdrop(17.0 * s, false);
    let bd_xform = [0.0, 0.0, 1.0 / pw.max(1) as f32, 1.0 / ph.max(1) as f32];
    let mut dl = GpuDrawList::new();
    dl.push_plate(PlateSpec {
        rect: [MARGIN * s, MARGIN * s, w * s, panel_h * s],
        radius: GLASS_R * s,
        dpi: s,
        style: PlateStyle::FrostedPanel,
        bevel_band: 16.0 * s,
        shadow_alpha: 0x70 as f32 / 255.0,
        shadow_radius: 12.0 * s,
        shadow_drop: 5.0 * s,
        rim_alpha: 1.0,
        alpha: 1.0,
        ..Default::default()
    });
    dl.push_offset(((MARGIN + padx) * s).round(), ((MARGIN + pady) * s).round());
    let mut spots = Vec::new();
    {
        let mut ui = Ui {
            target: UiTarget::Gpu { surf: &mut surf, dl: &mut dl },
            s, ox: 0.0, oy: 0.0, mouse: None, pressed: None, spots: &mut spots, w: w - 2.0 * padx, fs: s, still: true,
            light_glass: false, layer_alpha: 1.0, layer_zoom: None,
        };
        content.draw(&mut ui);
    }
    dl.pop_offset();
    let pm = surf.render_offscreen(&mut dl, FrameOpts { bd_xform, ..Default::default() }, pw, ph).unwrap();
    let mut out = Pixmap::new(pw, ph).unwrap();
    out.fill(Color::from_rgba8(0x80, 0x80, 0x80, 255));
    out.draw_pixmap(0, 0, pm.as_ref(), &PixmapPaint::default(), Transform::identity(), None);
    (pw, ph, out.data().to_vec())
}

#[cfg(test)]
#[test]
fn smooth_labels_measure_the_text_that_is_drawn() {
    for s in [1.0, 1.25, 1.5, 2.0] {
        let mut spots = Vec::new();
        let mut ui = Ui {
            target: UiTarget::Measure,
            s, ox: 0.0, oy: 0.0, mouse: None, pressed: None, spots: &mut spots, w: 200.0, fs: s, still: true,
            light_glass: false, layer_alpha: 1.0, layer_zoom: None,
        };
        let chip = "开发工具";
        assert_eq!(ui.smooth_label_mid(8.0, 14.0, chip, 14.0, white(255), None), ui.smooth_label_width(chip, 14.0));
        let limit = ui.smooth_label_width("应用 A…", 17.0);
        assert_eq!(ui.smooth_label_mid(0.0, 14.0, "应用 ABCDEFG", 17.0, white(255), Some(limit)), limit);
    }
}

#[cfg(test)]
#[test]
fn nchittest_bounds_distinguish_panels_and_spotlight_collapsed_vs_expanded() {
    let s = 1.5f32;
    let m = (MARGIN * s).round() as i32;
    // Collapsed Spotlight bar (e.g., 660x52 DIP) inside a full MAX_H window
    let collapsed = (m, m, m + (660.0 * s).round() as i32, m + (52.0 * s).round() as i32);
    assert!(nchittest_client(collapsed, m + 10, m + 10));
    assert!(!nchittest_client(collapsed, 2, m + 10), "shadow margin must pass through");
    assert!(!nchittest_client(collapsed, m + 100, m + (120.0 * s).round() as i32), "below collapsed bar must pass through");

    // Expanded Spotlight (52 + 200 DIP) accepts clicks in results area
    let expanded = (m, m, m + (660.0 * s).round() as i32, m + (252.0 * s).round() as i32);
    assert!(nchittest_client(expanded, m + 100, m + (120.0 * s).round() as i32));
    assert!(!nchittest_client(expanded, m + 100, m + (260.0 * s).round() as i32));
}

#[cfg(test)]
#[test]
fn gpu_ui_swipe_card_and_offscreen_samples_render_cleanly() {
    let mut surf = GpuSurface::new_offscreen("FlyoutSwipeTest", 320, 160).unwrap();
    let mut dl = GpuDrawList::new();
    let mut spots = Vec::new();
    dl.push_offset(10.0, 10.0);
    {
        let mut ui = Ui {
            target: UiTarget::Gpu { surf: &mut surf, dl: &mut dl },
            s: 1.0, ox: 0.0, oy: 0.0, mouse: None, pressed: None, spots: &mut spots,
            w: 300.0, fs: 1.0, still: true, light_glass: false, layer_alpha: 1.0, layer_zoom: None,
        };
        ui.swipe_card_ret(12.0, 84.0, 48.0, |ui| {
            ui.glass_card(0.0, 12.0, 300.0, 84.0, 22.0, true);
            let _ = ui.hit(77, 10.0, 20.0, 60.0, 30.0);
            ui.heading(16.0, 34.0, "Swipe Notice", 14.0, Some(220.0));
        });
    }
    dl.pop_offset();
    assert_eq!(spots.len(), 1);
    let pm = surf.render_offscreen(&mut dl, FrameOpts::default(), 320, 160).unwrap();
    assert!(pm.data().chunks_exact(4).any(|p| p[3] > 180));
}

#[cfg(test)]
#[test]
fn tray_menu_click_does_not_become_an_outside_click_when_the_menu_disappears() {
    let mut watch = MenuWatch::new(5);
    for _ in 0..3 {
        assert!(!watch.outside_press(true, || true));
        assert!(!watch.outside_press(true, || false));
        assert!(!watch.outside_press(false, || false));
    }
    assert!(watch.outside_press(true, || false));
}

#[cfg(test)]
#[test]
fn opening_anim_tick_renders_apps_and_spotlight_even_when_tick_dirty_is_false() {
    use crate::menubar::Extra;
    set_motion(true);
    let make_hidden = |kind: Extra, content: Box<dyn Content>| -> Flyout {
        let hwnd = create_window(false);
        Flyout {
            hwnd,
            kind,
            content,
            notice_area: None,
            origin: None,
            dpi: 1.0,
            right_px: 0,
            top_px: 0,
            work_area: windows::Win32::Foundation::RECT { left: 0, top: 0, right: 1280, bottom: 720 },
            pos: (0, 0),
            win_rect: None,
            mouse: None,
            hot: None,
            press: None,
            spots: Vec::new(),
            gpu: None,
            last_gpu_gen: 0,
            draw_list: GpuDrawList::new(),
            under: Some(Pixmap::new(64, 64).unwrap()),
            under_gen: 1,
            under_size: (64, 64),
            under_blur_key: None,
            light_glass: false,
            last_ch: None,
            last_overflow: false,
            feed: Default::default(),
            tracking: false,
            stay_open: false,
            tray_menu: None,
            window: false,
            moved: None,
            view: (1.0, 0.0, 0.0),
            resume_ms: 0.0,
            born: std::time::Instant::now(),
            anim_timer: true,
            scroll: 0.0,
            overflow: 0.0,
            frames_rendered: 0,
        }
    };

    for (kind, name, content) in [
        (Extra::Launchpad, "Launchpad", Box::new(crate::apps::Apps::new(true)) as Box<dyn Content>),
        (Extra::Spotlight, "Spotlight", Box::new(crate::spotlight::Spotlight::new(true)) as Box<dyn Content>),
    ] {
        let mut f = make_hidden(kind, content);
        assert!(f.is_opening());
        assert!(!f.content.needs_redraw_on_tick());
        f.anim_tick();
        assert_eq!(f.frames_rendered, 1, "{name}: opening anim_tick must render frame 1");
        assert!(gpu_ui::snapshot_telemetry().iter().any(|t| t.name == name && t.frames_presented >= 1));

        // Second opening tick while tick_dirty is still false must still advance the reveal
        // (refresh `born` so heavy parallel test contention during frame-1 setup doesn't exhaust 300ms)
        f.born = std::time::Instant::now();
        assert!(f.is_opening());
        assert!(!f.content.needs_redraw_on_tick());
        f.anim_tick();
        assert_eq!(f.frames_rendered, 2, "{name}: opening anim_tick must keep advancing 260ms reveal");

        // Once reveal completes and idle caret hasn't blinked, FlyEv::Tick skips redundant redraw
        f.born = std::time::Instant::now() - std::time::Duration::from_millis(500);
        assert!(!f.is_opening());
        assert!(f.handle(FlyEv::Tick).is_none());
        assert_eq!(f.frames_rendered, 2, "{name}: idle tick without caret flip must not redraw");

        unsafe { let _ = DestroyWindow(f.hwnd); }
    }
}

#[cfg(test)]
#[test]
fn mid_open_close_fade_opacity_starts_at_captured_opacity_and_decreases_monotonically() {
    let initial = gfx::reveal(40.0 / PANEL_IN_MS);
    assert!(initial > 0.1 && initial < 0.8, "expected mid-open opacity, got {initial}");
    let mut prev = exit_opacity(initial, 0.0);
    assert!((prev - initial).abs() < 1e-6, "fade must start at e.opacity ({initial}), got {prev}");
    for ms in (10..=PANEL_OUT_MS).step_by(10) {
        let cur = exit_opacity(initial, ms as f32);
        assert!(cur <= initial + 1e-6, "fade jumped above e.opacity at {ms}ms: {cur} > {initial}");
        assert!(cur <= prev + 1e-6, "fade was not monotonic at {ms}ms: {cur} > {prev}");
        prev = cur;
    }
    assert_eq!(exit_opacity(initial, PANEL_OUT_MS as f32), 0.0);
}

