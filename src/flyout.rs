//! Menu bar extras (port of Flyout.cs): a dark rounded panel that drops from a menu bar item, takes focus while
//! open (so the Wi-Fi password field gets keys) and closes on Esc or when anything else is clicked.
//!
//! The panels draw themselves immediate-mode: every redraw a `Content` paints into a `Ui` and names the
//! clickable spots it drew, so hit-testing always matches what is on screen.

use std::collections::HashMap;

use tiny_skia::{Color, FillRule, LineCap, Paint, PathBuilder, Pixmap, PixmapPaint, Stroke, Transform};
use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{SetFocus, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::gfx::{self, Font, Surface};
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

#[derive(Clone,Copy)]
struct Exit {
    hwnd:HWND,
    kind:crate::menubar::Extra,
    began:std::time::Instant,
    opacity:f32,
}
thread_local! {
    static EXIT:std::cell::Cell<Option<Exit>>=const {std::cell::Cell::new(None)};
}

fn remaining(e:Exit)->f32 {
    1.-gfx::reveal(e.began.elapsed().as_secs_f32()*1000./PANEL_OUT_MS as f32)
}

fn resume_time(alpha:f32)->f32 {
    let (mut lo,mut hi)=(0.,1.);
    for _ in 0..14 {
        let mid=(lo+hi)*0.5;
        if gfx::reveal(mid)<alpha {lo=mid;} else {hi=mid;}
    }
    lo*PANEL_IN_MS
}

#[test]
fn interrupted_reveal_preserves_opacity() {
    for step in 0..=100 {
        let alpha=step as f32/100.;
        assert!((gfx::reveal(resume_time(alpha)/PANEL_IN_MS)-alpha).abs()<0.001);
    }
}

// Remove the retiring window before capturing glass for its successor.
// Never retain a bitmap, worker or delayed HWND post across panel switches.
pub(crate) fn finish_exit(next:Option<crate::menubar::Extra>)->f32 {
    let Some(e)=EXIT.take() else {return 0.};
    let resume=if Some(e.kind)==next && !e.kind.centred() {
        resume_time(e.opacity*remaining(e))
    } else {0.};
    unsafe {
        let _=KillTimer(e.hwnd,TIMER_EXIT);
        let _=DestroyWindow(e.hwnd);
    }
    resume
}

fn fade_tick(h:HWND) {
    let Some(e)=EXIT.get().filter(|e|e.hwnd==h) else {return};
    let opacity=remaining(e);
    if opacity<=0. || !motion() {finish_exit(None);}
    else {gfx::set_alpha(h,(opacity*255.).round() as u8);}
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
pub fn release_closed_panels(){
    PANEL_CLOSED.with(|last| {
        if last.get().is_some_and(|t|t.elapsed().as_secs()>=2) {
            last.set(None);
            gfx::release_idle_caches();
            crate::dock::release_unused_icons();
            crate::launchpad::trim_icons();
            LAST_COMPACT.with(|stamp| {
                if stamp.get().is_none_or(|t|t.elapsed().as_secs()>=30) {
                    stamp.set(Some(std::time::Instant::now()));
                    let _=crate::genie::release_free_heap();
                }
            });
        }
    });
    SCALED.with(|m|m.borrow_mut().clear());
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
}

/// What a panel asks for after an input.
pub enum Cmd {
    TrayMenu(u32),
    None,
    Close,
    /// close and open this target (ms-settings: page, app)
    Launch(String),
    /// Control Center's Wi-Fi row: swap to the Wi-Fi flyout
    OpenWifi,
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
}

thread_local! {
    /// Images already scaled to a size, keyed by the source's address, a sample of its pixels and the size:
    /// a full-screen Launchpad draws 35 icons a frame and scaling them each time was most of a frame.
    static SCALED: std::cell::RefCell<std::collections::HashMap<(usize, u64, u32, u32), std::rc::Rc<Pixmap>>> = Default::default();
}

fn scaled(img: &Pixmap, dw: u32, dh: u32) -> Option<std::rc::Rc<Pixmap>> {
    let d = img.data();
    // the address alone could be reused by another image after this one is dropped
    let mut sample = (img.width() as u64) << 32 | img.height() as u64;
    let step = (d.len() / 4 / 32).max(1) * 4;
    for i in (0..d.len().saturating_sub(3)).step_by(step) {
        sample = sample.rotate_left(7) ^ u32::from_le_bytes([d[i], d[i + 1], d[i + 2], d[i + 3]]) as u64;
    }
    let key = (d.as_ptr() as usize, sample, dw, dh);
    if let Some(p) = SCALED.with(|m| m.borrow().get(&key).cloned()) {
        return Some(p);
    }
    let small = if dw <= img.width() && dh <= img.height() && img.width() <= 512 && img.height() <= 512 {
        gfx::resize_area(img, dw, dh)?
    } else {
        let mut out = Pixmap::new(dw, dh)?;
        let tf = Transform::from_scale(dw as f32 / img.width() as f32, dh as f32 / img.height() as f32);
        let paint = PixmapPaint { quality: tiny_skia::FilterQuality::Bicubic, ..Default::default() };
        out.draw_pixmap(0, 0, img.as_ref(), &paint, tf, None);
        out
    };
    let small = std::rc::Rc::new(small);
    SCALED.with(|m| {
        let mut m = m.borrow_mut();
        let bytes=small.data().len();
        if bytes>512*1024 {return;}
        if m.len()>=200 || bytes+m.values().map(|p|p.data().len()).sum::<usize>()>3*1024*1024 {
            m.clear();
        }
        m.insert(key, small.clone());
    });
    Some(small)
}

/// Cached per-card Clear Liquid Glass layers (shadow + refractive lens + Fresnel rim), keyed by device rect & mode.
pub type CardCache = HashMap<(i32, i32, i32, i32, i32, bool), (Pixmap, i32, i32)>;

/// Drawing context, in DIPs relative to the panel's content box.
pub struct Ui<'a> {
    pm: &'a mut Pixmap,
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
    backdrop: Option<&'a Pixmap>,
    bd_ox: f32,
    bd_oy: f32,
    card_cache: Option<&'a mut CardCache>,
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
            (54, 64, 80, alpha)
        } else {
            (226, 234, 248, alpha)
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

    /// Render a floating Apple macOS 26 Tahoe Clear Liquid Glass card (grounded ambient shadow + curved refractive
    /// lens + 2D directional Fresnel rim + interactive cursor highlight), cached per backdrop generation.
    pub fn glass_card(&mut self, x: f32, y: f32, w: f32, h: f32, r: f32, hot: bool) {
        let r = r.min(w.min(h) * 0.5);
        let s = self.s;
        let light = self.light_glass;
        if let Some(bg) = self.backdrop {
            let gx = self.bd_ox + (self.ox + x) * s;
            let gy = self.bd_oy + (self.oy + y) * s;
            let gw = w * s;
            let gh = h * s;
            let gr = r * s;
            let key = (
                gx.round() as i32,
                gy.round() as i32,
                gw.round() as i32,
                gh.round() as i32,
                gr.round() as i32,
                light,
            );
            let cached = if let Some(cache) = self.card_cache.as_deref_mut() {
                if !cache.contains_key(&key) {
                    if cache.len() >= 48 {
                        cache.clear();
                    }
                    if let Some(built) = build_glass_card(bg, gx, gy, gw, gh, gr, s, light) {
                        cache.insert(key, built);
                    }
                }
                cache.get(&key)
            } else {
                None
            };
            let dst_ox = self.bd_ox.round() as i32;
            let dst_oy = self.bd_oy.round() as i32;
            if let Some((card_pm, cx, cy)) = cached {
                gfx::blit_over(&mut self.pm.as_mut(), card_pm, *cx - dst_ox, *cy - dst_oy);
            } else if let Some((card_pm, cx, cy)) = build_glass_card(bg, gx, gy, gw, gh, gr, s, light) {
                gfx::blit_over(&mut self.pm.as_mut(), &card_pm, cx - dst_ox, cy - dst_oy);
            }
            if hot {
                self.fill(x, y, w, h, r, self.subtle_fill(if light { 12 } else { 22 }));
            }
            if let Some(p) = self.mouse {
                let (col, rim) = if light {
                    ((255, 255, 255, if self.pressed.is_some() { 96 } else { 70 }), 126)
                } else {
                    ((226, 241, 255, if self.pressed.is_some() { 54 } else { 36 }), 164)
                };
                self.light((x, y, w, h), r, p, 92.0, col, rim);
            }
            return;
        }
        self.inset(x, y, w, h, light, hot);
    }

    // One pointer in content coordinates lights adjacent surfaces, including across gaps.
    pub fn light(&mut self, rect:(f32,f32,f32,f32), r:f32, center:(f32,f32),
                 radius:f32, color:(u8,u8,u8,u8), rim:u8) {
        let tf=self.tf();
        gfx::glass_light(&mut self.pm.as_mut(),tf,rect,r,center,radius,color,rim);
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
        use tiny_skia::{GradientStop,LinearGradient,Point,SpreadMode};
        let r=(h*0.5).min(19.);
        let Some(p)=gfx::rrect(x,y,w,h,r) else{return};
        if self.light_glass && !light {
            let (a, b) = if hot { (26, 16) } else { (14, 8) };
            if let Some(shader) = LinearGradient::new(
                Point::from_xy(x, y),
                Point::from_xy(x + w * 0.11, y + h),
                vec![
                    GradientStop::new(0.0, rgba((15, 23, 42, a))),
                    GradientStop::new(1.0, rgba((15, 23, 42, b))),
                ],
                SpreadMode::Pad,
                Transform::identity(),
            ) {
                let tf = self.tf();
                self.pm.fill_path(&p, &Paint { shader, anti_alias: true, ..Default::default() }, FillRule::Winding, tf, None);
            }
            let stroke = 1.0 / self.s.max(1.0);
            self.outline(x, y, w, h, (r - stroke * 0.5).max(0.0), stroke, (15, 23, 42, if hot { 44 } else { 28 }));
            return;
        }
        let (a,b)=match (light,hot) {
            (true,true)=>(192,121), (true,false)=>(149,74),
            (false,true)=>(65,33), (false,false)=>(38,14),
        };
        if let Some(shader)=LinearGradient::new(Point::from_xy(x,y),Point::from_xy(x+w*0.11,y+h),
            vec![GradientStop::new(0.,rgba(white(a))),GradientStop::new(1.,rgba((211,229,255,b)))],
            SpreadMode::Pad,Transform::identity()) {
            let tf=self.tf();
            self.pm.fill_path(&p,&Paint{shader,anti_alias:true,..Default::default()},FillRule::Winding,tf,None);
        }
        if let Some(p)=self.mouse {
            self.light((x,y,w,h),r,p,83.,(226,241,255,if self.pressed.is_some(){54}else{36}),174);
        }
        let stroke=1./self.s.max(1.);
        self.outline(x,y,w,h,(r-stroke*0.5).max(0.),stroke,white(if light{151}else if hot{82}else{43}));
    }

    pub fn symbol_button(&mut self,id:u32,cx:f32,cy:f32,glyph:char){
        let over=self.hit(id,cx-17.,cy-17.,34.,34.);
        self.inset(cx-16.,cy-16.,32.,32.,false,over);
        let ink = self.ink(242);
        self.glyph(cx,cy,glyph,if self.pressed==Some(id){13.}else{15.},ink);
    }
    fn tf(&self) -> Transform {
        Transform::from_row(self.s, 0.0, 0.0, self.s, self.ox * self.s, self.oy * self.s)
    }

    // Only a card being swiped needs its own clipped layer.
    pub fn swipe_card_ret<R>(&mut self, y: f32, h: f32, dx: f32, paint: impl FnOnce(&mut Ui) -> R) -> R {
        if dx <= 0.0 {
            return paint(self);
        }
        let mut out = None;
        self.layer(0.0, y, self.w, h, 1.0, 1.0, [0.0; 4], |ui| {
            ui.ox -= dx;
            out = Some(paint(ui));
        });
        out.expect("swipe_card_ret closure runs once")
    }

    /// Draw `f` into a layer clipped to (`x`, `y`, `w`, `h`), then put it down at `opacity`, scaled by `zoom`
    /// about its middle, its edges fading out over `fade` DIPs (top, bottom, left, right: a scroll view's soft
    /// edges). Spots outside the rect are dropped, and the mouse only counts inside it.
    #[allow(clippy::too_many_arguments)]
    pub fn layer(&mut self, x: f32, y: f32, w: f32, h: f32, opacity: f32, zoom: f32, fade: [f32; 4], f: impl FnOnce(&mut Ui)) {
        let s = self.s;
        let (dx0, dy0) = (((self.ox + x) * s).floor(), ((self.oy + y) * s).floor());
        let (dw, dh) = ((w * s).ceil() as u32 + 1, (h * s).ceil() as u32 + 1);
        let Some(mut pm) = Pixmap::new(dw, dh) else { return };
        let n0 = self.spots.len();
        let inside = |p: &(f32, f32)| p.0 >= x && p.0 < x + w && p.1 >= y && p.1 < y + h;
        {
            let mut ui = Ui {
                pm: &mut pm, s, ox: self.ox - dx0 / s, oy: self.oy - dy0 / s, mouse: self.mouse.filter(inside),
                pressed: self.pressed, spots: &mut *self.spots, w: self.w, fs: self.fs, still: self.still,
                light_glass: self.light_glass, backdrop: self.backdrop, bd_ox: self.bd_ox + dx0, bd_oy: self.bd_oy + dy0,
                card_cache: self.card_cache.as_deref_mut(),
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
        if opacity <= 0.0 {
            return;
        }
        // soft edges: scale whole rows and columns down (the data is premultiplied, so all four bytes)
        let smooth = |v: f32| v * v * (3.0 - 2.0 * v);
        let (fw, fh) = (dw as usize, dh as usize);
        let data = pm.data_mut();
        for (k, &f) in fade.iter().enumerate() {
            let n = (f * s).ceil() as usize;
            if n == 0 {
                continue;
            }
            for i in 0..n.min(if k < 2 { fh } else { fw }) {
                let a = smooth((i as f32 + 0.5) / n as f32);
                let m = (a * 256.0) as u32;
                if k < 2 {
                    let row = if k == 0 { i } else { fh - 1 - i };
                    for b in &mut data[row * fw * 4..(row + 1) * fw * 4] {
                        *b = ((*b as u32 * m) >> 8) as u8;
                    }
                } else {
                    let col = if k == 2 { i } else { fw - 1 - i };
                    for row in 0..fh {
                        let o = (row * fw + col) * 4;
                        for b in &mut data[o..o + 4] {
                            *b = ((*b as u32 * m) >> 8) as u8;
                        }
                    }
                }
            }
        }
        let quality = if (zoom - 1.0).abs() > 0.0005 { tiny_skia::FilterQuality::Bilinear } else { tiny_skia::FilterQuality::Nearest };
        let paint = PixmapPaint { opacity: opacity.min(1.0), quality, ..Default::default() };
        let (cx, cy) = (dw as f32 / 2.0, dh as f32 / 2.0);
        let tf = Transform::from_row(zoom, 0.0, 0.0, zoom, dx0 + cx - cx * zoom, dy0 + cy - cy * zoom);
        self.pm.draw_pixmap(0, 0, pm.as_ref(), &paint, tf, None);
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
        if let Some(p) = gfx::rrect(x, y, w, h, r) {
            let mut paint = Paint::default();
            paint.set_color(rgba(c));
            paint.anti_alias = true;
            let tf = self.tf();
            self.pm.fill_path(&p, &paint, FillRule::Winding, tf, None);
        }
    }

    pub fn outline(&mut self, x: f32, y: f32, w: f32, h: f32, r: f32, width: f32, c: (u8, u8, u8, u8)) {
        if let Some(p) = gfx::rrect(x + width / 2.0, y + width / 2.0, w - width, h - width, r) {
            let mut paint = Paint::default();
            paint.set_color(rgba(c));
            paint.anti_alias = true;
            let tf = self.tf();
            self.pm.stroke_path(&p, &paint, &Stroke { width, ..Default::default() }, tf, None);
        }
    }

    pub fn circle(&mut self, cx: f32, cy: f32, r: f32, c: (u8, u8, u8, u8)) {
        if let Some(p) = PathBuilder::from_circle(cx, cy, r) {
            let mut paint = Paint::default();
            paint.set_color(rgba(c));
            paint.anti_alias = true;
            let tf = self.tf();
            self.pm.fill_path(&p, &paint, FillRule::Winding, tf, None);
        }
    }

    pub fn line(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, width: f32, c: (u8, u8, u8, u8)) {
        let mut pb = PathBuilder::new();
        pb.move_to(x0, y0);
        pb.line_to(x1, y1);
        if let Some(p) = pb.finish() {
            let mut paint = Paint::default();
            paint.set_color(rgba(c));
            paint.anti_alias = true;
            let tf = self.tf();
            self.pm.stroke_path(&p, &paint, &Stroke { width, line_cap: LineCap::Round, ..Default::default() }, tf, None);
        }
    }

    fn font(&self, size: f32, weight: i32, icons: bool) -> Font {
        Font { face: if icons { gfx::ICONS } else { gfx::ui_face() }, px: (size * self.fs).round() as i32, weight }
    }

    pub fn text_w(&self, s: &str, size: f32, weight: i32) -> f32 {
        gfx::measure(s, self.font(size, weight, false)).0 as f32 / self.fs
    }

    /// Text with its line box's top at y; returns its width. `max_w` > 0 cuts it with an ellipsis.
    pub fn text(&mut self, x: f32, y: f32, s: &str, size: f32, weight: i32, c: (u8, u8, u8, u8), max_w: f32) -> f32 {
        let f = self.font(size, weight, false);
        let mut s = s.to_string();
        if max_w > 0.0 && gfx::measure(&s, f).0 as f32 / self.fs > max_w {
            while !s.is_empty() && gfx::measure(&format!("{s}…"), f).0 as f32 / self.fs > max_w {
                s.pop();
            }
            s.push('…');
        }
        self.draw_text(x, y, &s, f, c)
    }

    /// Rasterize small app labels at double resolution, then average each 2x2 block.
    pub fn app_label(&mut self, cx: f32, y: f32, label: &str, size: f32, color: (u8, u8, u8, u8), max_w: f32) {
        self.smooth_label(label, size, 400, color, Some(max_w), |w, _| (cx - w / 2.0, y));
    }

    pub fn smooth_label_width(&self, label: &str, size: f32) -> f32 {
        gfx::measure(label, self.font(size * 2.0, 400, false)).0 as f32 / (2.0 * self.s)
    }

    pub fn smooth_label_mid(&mut self, x: f32, cy: f32, label: &str, size: f32, color: (u8, u8, u8, u8), max_w: Option<f32>) -> f32 {
        self.smooth_label(label, size, 400, color, max_w, |_, h| (x, cy - h / 2.0))
    }

    pub fn heading(&mut self, x:f32, cy:f32, label:&str, size:f32, max_w:Option<f32>) -> f32 {
        let c = self.ink(250);
        self.smooth_label(label,size,600,c,max_w,|_,h|(x,cy-h/2.))
    }

    fn smooth_label(&mut self, label: &str, size: f32, weight:i32, color: (u8, u8, u8, u8), max_w: Option<f32>, position: impl FnOnce(f32, f32) -> (f32, f32)) -> f32 {
        let font = self.font(size * 2.0, weight, false);
        let mut text = std::borrow::Cow::Borrowed(label);
        if let Some(max_w) = max_w {
            let limit = (max_w * self.s * 2.0) as i32;
            if gfx::measure(label, font).0 > limit {
                if gfx::measure("…", font).0 > limit { return 0.0; }
                let shortened = text.to_mut();
                while shortened.pop().is_some() {
                    shortened.push('…');
                    if gfx::measure(shortened, font).0 <= limit { break; }
                    shortened.pop();
                }
            }
        }
        let Some(img) = gfx::panel_text(&text,font,(color.0,color.1,color.2)) else {return 0.};
        let width=gfx::measure(&text,font).0 as f32/(2.*self.s);
        let (x,y)=position(width,img.height() as f32/self.s);
        let px=((self.ox+x)*self.s).round() as i32;
        let py=((self.oy+y)*self.s).round() as i32;
        let paint=PixmapPaint{opacity:color.3 as f32/255.,..Default::default()};
        self.pm.draw_pixmap(px,py,img.as_ref(),&paint,Transform::identity(),None);
        width
    }

    /// Text vertically centred on cy.
    pub fn text_mid(&mut self, x: f32, cy: f32, s: &str, size: f32, weight: i32, c: (u8, u8, u8, u8), max_w: f32) -> f32 {
        let h = gfx::measure("Ag", self.font(size, weight, false)).1 as f32 / self.fs;
        self.text(x, cy - h / 2.0, s, size, weight, c, max_w)
    }

    /// Vector coordinates are in the same DIPs as the rest of the panel.
    pub fn mark(&mut self,path:tiny_skia::PathBuilder,c:(u8,u8,u8,u8),width:f32){
        if let Some(p)=path.finish(){
            let mut ink=Paint::default();
            ink.anti_alias=true;
            ink.set_color(rgba(c));
            let tf=self.tf();
            if width>0. {
                self.pm.stroke_path(&p,&ink,&Stroke{width,line_cap:LineCap::Round,line_join:tiny_skia::LineJoin::Round,..Default::default()},tf,None);
            } else {self.pm.fill_path(&p,&ink,FillRule::Winding,tf,None);}
        }
    }

    /// A Segoe Fluent Icons glyph centred on (cx, cy).
    pub fn glyph(&mut self, cx: f32, cy: f32, g: char, size: f32, c: (u8, u8, u8, u8)) {
        let f = self.font(size, 400, true);
        let s = g.to_string();
        let (w, h) = gfx::measure(&s, f);
        self.draw_text(cx - w as f32 / self.fs / 2.0, cy - h as f32 / self.fs / 2.0, &s, f, c);
    }

    fn draw_text(&mut self, x: f32, y: f32, s: &str, f: Font, c: (u8, u8, u8, u8)) -> f32 {
        let Some(t) = gfx::text_ex(s, f, (c.0, c.1, c.2)) else { return 0.0 };
        let w = (t.width() as f32 - 2.0) / self.fs;
        let paint = PixmapPaint { opacity: c.3 as f32 / 255.0, ..Default::default() };
        let px = ((self.ox + x) * self.s).round() as i32;
        let py = ((self.oy + y) * self.s).round() as i32;
        self.pm.draw_pixmap(px, py, t.as_ref(), &paint, Transform::identity(), None);
        w
    }

    /// An image (premultiplied BGRA) scaled into the box.
    pub fn image(&mut self, img: &Pixmap, x: f32, y: f32, w: f32, h: f32) {
        let (dw, dh) = ((w * self.s).round() as u32, (h * self.s).round() as u32);
        if dw == img.width() && dh == img.height() {
            let px = ((self.ox + x) * self.s).round() as i32;
            let py = ((self.oy + y) * self.s).round() as i32;
            self.pm.draw_pixmap(px, py, img.as_ref(), &PixmapPaint::default(), Transform::identity(), None);
            return;
        }
        if self.still && dw > 0 && dh > 0 && dw <= 512 && dh <= 512 {
            if let Some(small) = scaled(img, dw, dh) {
                let px = ((self.ox + x) * self.s).round() as i32;
                let py = ((self.oy + y) * self.s).round() as i32;
                self.pm.draw_pixmap(px, py, (*small).as_ref(), &PixmapPaint::default(), Transform::identity(), None);
                return;
            }
        }
        let sx = w * self.s / img.width() as f32;
        let sy = h * self.s / img.height() as f32;
        let tf = Transform::from_row(sx, 0.0, 0.0, sy, (self.ox + x) * self.s, (self.oy + y) * self.s);
        let quality = if self.still { tiny_skia::FilterQuality::Bicubic } else { tiny_skia::FilterQuality::Bilinear };
        let paint = PixmapPaint { quality, ..Default::default() };
        self.pm.draw_pixmap(0, 0, img.as_ref(), &paint, tf, None);
    }

    /// Crisp pixel-aligned tray icon centered at `(cx, cy)` DIP: blits native `SM_CXSMICON` bitmaps 1:1
    /// with zero fractional upscaling, integer-scales tiny 16 px icons on 200%+ displays, and area-downsamples
    /// oversized icons cleanly.
    pub fn image_tray(&mut self, img: &Pixmap, cx: f32, cy: f32, slot_dip: f32) {
        let adapted = gfx::adaptive_tray_icon(img, self.light_glass);
        let img = adapted.as_ref().unwrap_or(img);
        let (iw, ih) = (img.width(), img.height());
        if iw == 0 || ih == 0 {
            return;
        }
        let slot_px = (slot_dip * self.s).round().max(16.0) as u32;
        let max_side = iw.max(ih);
        let (tw, th, nearest) = if max_side <= slot_px {
            let factor = (slot_px / max_side).max(1);
            (iw * factor, ih * factor, factor > 1)
        } else {
            let scale = slot_px as f32 / max_side as f32;
            (((iw as f32 * scale).round() as u32).max(1), ((ih as f32 * scale).round() as u32).max(1), false)
        };
        let px = ((self.ox + cx) * self.s - tw as f32 * 0.5).round() as i32;
        let py = ((self.oy + cy) * self.s - th as f32 * 0.5).round() as i32;
        if tw == iw && th == ih {
            self.pm.draw_pixmap(px, py, img.as_ref(), &PixmapPaint::default(), Transform::identity(), None);
        } else if nearest {
            let tf = Transform::from_row(tw as f32 / iw as f32, 0.0, 0.0, th as f32 / ih as f32, px as f32, py as f32);
            let paint = PixmapPaint { quality: tiny_skia::FilterQuality::Nearest, ..Default::default() };
            self.pm.draw_pixmap(0, 0, img.as_ref(), &paint, tf, None);
        } else if let Some(small) = scaled(img, tw, th) {
            self.pm.draw_pixmap(px, py, (*small).as_ref(), &PixmapPaint::default(), Transform::identity(), None);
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
        let Some(mut mask) = tiny_skia::Mask::new(self.pm.width(), self.pm.height()) else { return };
        if let Some(p) = gfx::rrect((self.ox + clip.0) * s, (self.oy + clip.1) * s, clip.2 * s, clip.3 * s, r * s) {
            mask.fill_path(&p, FillRule::Winding, true, Transform::identity());
        }
        let sx = w * s / img.width() as f32;
        let sy = h * s / img.height() as f32;
        let tf = Transform::from_row(sx, 0.0, 0.0, sy, (self.ox + x) * s, (self.oy + y) * s);
        let paint = PixmapPaint { quality: tiny_skia::FilterQuality::Bicubic, ..Default::default() };
        self.pm.draw_pixmap(0, 0, img.as_ref(), &paint, tf, Some(&mask));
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
        gfx::measure("Ag", self.font(size, weight, false)).1 as f32 / self.fs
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
        crate::menubar::draw_wifi(self.pm, (self.ox + x) * s, (self.oy + y) * s, w * s, h * s, bars, off);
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
    fn drag(&mut self, _id: u32, _fx: f32) {}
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
        WM_NCDESTROY => {if EXIT.get().is_some_and(|e|e.hwnd==h){EXIT.set(None);}}
        WM_TIMER if wp.0==crate::backdrop::PANEL_TIMER => push(Ev::Fly(h.0 as isize, FlyEv::Glass)),
        WM_TIMER if wp.0==TIMER_TRAY_MENU => push(Ev::Fly(h.0 as isize, FlyEv::TrayCheck)),
        WM_TIMER if wp.0==TIMER_TICK => push(Ev::Fly(h.0 as isize, FlyEv::Tick)),
        // back from minimized (Alt+Tab, the taskbar): paint the layered surface again
        WM_SIZE if wp.0 as u32 == SIZE_RESTORED => push(Ev::Fly(h.0 as isize, FlyEv::Tick)),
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
            (WS_EX_LAYERED | WS_EX_APPWINDOW, windows::core::PCWSTR(settings_title.as_ptr()))
        } else {
            (WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_TOPMOST, w!("MacDock Flyout"))
        };
        CreateWindowExW(ex, w!("MacDockFlyout"), title, WS_POPUP | WS_MINIMIZEBOX, 0, 0, 1, 1, HWND::default(), HMENU::default(), hinst, None)
        .unwrap()
    }
}

/// The bottom of the primary monitor's work area in px: above the dock when it reserves its strip.
fn work_bottom_px() -> i32 {
    let mut r = windows::Win32::Foundation::RECT::default();
    let ok = unsafe { SystemParametersInfoW(SPI_GETWORKAREA, 0, Some(&mut r as *mut _ as *mut _), SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0)) }.is_ok();
    if ok && r.bottom > r.top {
        r.bottom
    } else {
        unsafe { GetSystemMetrics(SM_CYSCREEN) }
    }
}

/// Build a cached per-card Clear Liquid Glass layer (ambient shadow + lens refraction + 2D Fresnel rim).
#[allow(clippy::too_many_arguments)]
fn build_glass_card(
    bg: &Pixmap,
    gx: f32,
    gy: f32,
    gw: f32,
    gh: f32,
    gr: f32,
    s: f32,
    light: bool,
) -> Option<(Pixmap, i32, i32)> {
    if gw <= 1.0 || gh <= 1.0 {
        return None;
    }
    let pad = (11.0 * s).ceil() as i32;
    let x0 = gx.floor() as i32 - pad;
    let y0 = gy.floor() as i32 - pad;
    let x1 = (gx + gw).ceil() as i32 + pad;
    let y1 = (gy + gh).ceil() as i32 + pad + (5.0 * s).ceil() as i32;
    let cw = (x1 - x0).max(1) as u32;
    let ch = (y1 - y0).max(1) as u32;
    let mut pm = Pixmap::new(cw, ch)?;
    let lx = gx - x0 as f32;
    let ly = gy - y0 as f32;
    let sh_col = if light { (15, 23, 42, 42) } else { (0, 0, 0, 96) };
    if let Some((sh, sx, sy)) = gfx::rrect_shadow(lx, ly + 3.2 * s, gw, gh, gr, 8.5 * s, sh_col) {
        gfx::blit_over(&mut pm.as_mut(), &sh, sx.round() as i32, sy.round() as i32);
    }
    let band = (gw.min(gh) * 0.16).clamp(6.0 * s, 10.0 * s);
    let (g, px, py) = gfx::clear_glass(bg, gx, gy, gw, gh, gr, band, s, light)?;
    gfx::blit_over(&mut pm.as_mut(), &g, px - x0, py - y0);
    gfx::clear_glass_edge(
        &mut pm.as_mut(),
        Transform::from_scale(s, s),
        (lx / s, ly / s, gw / s, gh / s),
        gr / s,
        s,
        light,
    );
    Some((pm, x0, y0))
}

// Blend straight into the layered window's DIB. The old path allocated
// a full copy of the lens and another transformed frame on every tick.
fn compose_panel(sf:&mut Surface,glass:&Pixmap,labels:&Pixmap,s:f32,t:f32) {
    if t>=1. {
        sf.bytes().copy_from_slice(glass.data());
        gfx::blit_over(&mut sf.pixmap(),labels,0,0);
        return;
    }
    let e=gfx::reveal(t);
    let z=0.96+0.04*e;
    let ax=sf.w as f32-MARGIN*s;
    let ay=MARGIN*s;
    let mut dst=sf.pixmap();
    dst.fill(Color::TRANSPARENT);
    let paint=PixmapPaint{opacity:e,quality:tiny_skia::FilterQuality::Bilinear,..Default::default()};
    dst.draw_pixmap(0,0,glass.as_ref(),&paint,Transform::from_row(z,0.,0.,z,ax-ax*z,ay-ay*z),None);
    dst.draw_pixmap(0,0,labels.as_ref(),&PixmapPaint{opacity:e,..Default::default()},Transform::identity(),None);
}

/// Unified zoom-in composer for floating-card panels (cards + text scale together with zero desync).
fn compose_unified(sf: &mut Surface, backing: &Pixmap, layer: &Pixmap, s: f32, t: f32) {
    if t >= 1.0 {
        sf.bytes().copy_from_slice(backing.data());
        gfx::blit_over(&mut sf.pixmap(), layer, 0, 0);
        return;
    }
    let e = gfx::reveal(t);
    let z = 0.96 + 0.04 * e;
    let ax = sf.w as f32 - MARGIN * s;
    let ay = MARGIN * s;
    let mut dst = sf.pixmap();
    dst.fill(Color::TRANSPARENT);
    let paint = PixmapPaint { opacity: e, quality: tiny_skia::FilterQuality::Bilinear, ..Default::default() };
    dst.draw_pixmap(0, 0, layer.as_ref(), &paint, Transform::from_row(z, 0.0, 0.0, z, ax - ax * z, ay - ay * z), None);
}

#[test]
fn direct_panel_matches_two_buffer_animation() {
    for s in [1.,1.25,1.5,2.] {
        let mut glass=Pixmap::new(153,125).unwrap();
        glass.fill(Color::from_rgba8(32,90,120,220));
        let mut labels=Pixmap::new(153,150).unwrap();
        let glyph=gfx::smooth_text("12:45", Font{face:gfx::ui_face(),px:14,weight:400}).unwrap();
        gfx::blit_over(&mut labels.as_mut(),&glyph,19,36);
        let mut sf=Surface::new(153,125).unwrap();
        for t in [0.,0.33,0.75,1.] {
            let e=gfx::reveal(t);
            let z=0.96+0.04*e;
            let ax=153.-MARGIN*s;
            let ay=MARGIN*s;
            let mut reference=Pixmap::new(153,125).unwrap();
            if t<1. {
                let paint=PixmapPaint{opacity:e,quality:tiny_skia::FilterQuality::Bilinear,..Default::default()};
                reference.draw_pixmap(0,0,glass.as_ref(),&paint,Transform::from_row(z,0.,0.,z,ax-ax*z,ay-ay*z),None);
                reference.draw_pixmap(0,0,labels.as_ref(),&PixmapPaint{opacity:e,..Default::default()},Transform::identity(),None);
            } else {
                reference.data_mut().copy_from_slice(glass.data());
                gfx::blit_over(&mut reference.as_mut(),&labels,0,0);
            }
            sf.bytes().fill(255);
            compose_panel(&mut sf,&glass,&labels,s,t);
            assert!(sf.bytes()==reference.data(),"scale {s}, progress {t}");
        }
    }
}

pub struct Flyout {
    pub hwnd: HWND,
    pub kind: crate::menubar::Extra,
    origin: Option<(HWND,u32)>,
    content: Box<dyn Content>,
    dpi: f32,
    right_px: i32, // the anchor's right edge
    top_px: i32,
    screen_w_px: i32,
    notice_area:Option<windows::Win32::Foundation::RECT>,
    pos: (i32, i32),
    mouse: Option<(f32, f32)>, // content coordinates
    hot: Option<u32>,
    press: Option<u32>,
    spots: Vec<Spot>,
    surface: Option<Surface>,
    /// the Launchpad's frame: the backdrop with the content drawn straight over it
    // Reuse the unscaled foreground only during the 170ms reveal.
    opening_layer: Option<Pixmap>,
    /// the glass window's body (shadow, lens of the screen behind it, tint), built once when it opens
    glass: Option<Pixmap>,
    /// the blurred screen behind a growing glass window, and the panel height its glass was cut for
    under: Option<Pixmap>,
    under_blur: Option<Pixmap>,
    under_blur_dip: f32,
    light_glass: bool,
    card_cache: CardCache,
    glass_floating: bool,
    glass_h: f32,
    feed: crate::backdrop::PanelFeed,
    tracking: bool,
    pub stay_open: bool,
    tray_menu: Option<crate::fly_tray::MenuWatch>,
    /// a window panel: stays open, can be dragged, minimized and zoomed to fill the screen
    window: bool,
    /// where the user dragged the window to (screen px of its top-left), if anywhere
    moved: Option<(i32, i32)>,
    /// filling the screen (the green light)
    /// scale and content origin (DIPs) of the last render, for mapping the mouse
    view: (f32, f32, f32),
    resume_ms:f32,
    born: std::time::Instant,
    anim_timer: bool,
    last_anim: std::time::Instant,
    /// a panel taller than the screen scrolls: how far (DIPs), and how far it can
    scroll: f32,
    overflow: f32,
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
        let notice=(kind==crate::menubar::Extra::Notifications).then(crate::display::cursor_work_area);
        let notice_area=notice.map(|v|v.0);
        let dpi=notice.map_or_else(||content.centered_work_area().map_or(dpi,|(_,scale)|scale),|v|v.1);
        let top_px=notice_area.map_or(top_px,|r|r.top+(10.*dpi) as i32);
        let window = kind.is_window();
        let prior=unsafe { GetForegroundWindow() };
        let origin=(!kind.centred() && !prior.0.is_null()).then(||(prior,crate::shell::window_pid(prior)));
        let resume_ms=finish_exit(Some(kind));
        let hwnd = create_window(window);
        let screen_w_px = unsafe { GetSystemMetrics(SM_CXSCREEN) };
        let mut f = Flyout {
            hwnd, kind, content, notice_area, origin, dpi: dpi as f32, right_px, top_px, screen_w_px, pos: (0, 0), mouse: None, hot: None,
            press: None, spots: Vec::new(), surface: None, opening_layer: None, glass: None, under: None, under_blur: None, under_blur_dip: -1.0, light_glass: false, card_cache: HashMap::new(), glass_floating: false, feed: Default::default(), glass_h: 0.0, tracking: false, stay_open: window, tray_menu: None, window, moved: None,
            view: (dpi as f32, 0.0, 0.0), resume_ms, born: std::time::Instant::now(), anim_timer: false, last_anim: std::time::Instant::now(),
            scroll: 0.0, overflow: 0.0,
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

    pub fn close(&mut self) {
        unsafe { let _ = KillTimer(self.hwnd, TIMER_TRAY_MENU); }
        self.content.closing();
        PANEL_CLOSED.with(|t|t.set(Some(std::time::Instant::now())));
        unsafe { let _ = KillTimer(self.hwnd,crate::backdrop::PANEL_TIMER); }
        self.feed = Default::default();
        self.anim_timer = false;
        unsafe {
            if !motion() || IsIconic(self.hwnd).as_bool() {
                let _ = DestroyWindow(self.hwnd);
                return;
            }
            finish_exit(None);
            let _=KillTimer(self.hwnd,TIMER_TICK);
            let ex=GetWindowLongW(self.hwnd,GWL_EXSTYLE);
            SetWindowLongW(self.hwnd,GWL_EXSTYLE,ex|WS_EX_TRANSPARENT.0 as i32);
            let opacity=gfx::reveal(self.born.elapsed().as_secs_f32()*1000./PANEL_IN_MS);
            EXIT.set(Some(Exit{hwnd:self.hwnd,kind:self.kind,began:std::time::Instant::now(),opacity}));
            if SetTimer(self.hwnd,TIMER_EXIT,10,None)==0 {finish_exit(None);}
        }
    }

    fn to_content(&self, x: i32, y: i32) -> (f32, f32) {
        let (s, ox, oy) = self.view;
        (x as f32 / s - ox, y as f32 / s - oy)
    }

    /// Bring a minimized window panel back and to the front.
    pub fn sync_settings(&mut self,c:&crate::config::Config){self.content.sync_settings(c);self.render();}
    pub fn raise(&mut self) {
        unsafe {
            if IsIconic(self.hwnd).as_bool() {
                let _ = ShowWindow(self.hwnd, SW_RESTORE);
            }
            let _ = SetForegroundWindow(self.hwnd);
        }
        self.render();
    }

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
                        self.content.drag(id, Self::frac(&s, p));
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
                    self.opening_layer=None;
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
                let sf = self.surface.as_ref()?;
                let mut pm = self.feed.frame(self.hwnd,self.pos,sf.w,sf.h,self.under.as_ref())?;
                // Keep the last complete glass until its replacement succeeds.
                if self.content.clear_glass() {
                    let blur_dip = self.content.blur_dip();
                    let (blurred, light) = Self::prepare_backdrop(&pm, sf.w, sf.h, blur_dip, self.dpi, self.light_glass)?;
                    self.under_blur = Some(blurred);
                    self.under_blur_dip = blur_dip;
                    self.light_glass = light;
                    self.card_cache.clear();
                    let floating = self.content.floating_cards();
                    self.glass_floating = floating;
                    self.glass = if floating {
                        Self::floating_hit_backing(sf.w, sf.h, self.content.width() - 2.0 * MARGIN, self.glass_h, self.dpi)
                    } else {
                        Self::clear_glass_body(self.under_blur.as_ref()?, sf.w, sf.h, self.content.width() - 2.0 * MARGIN, self.glass_h, self.dpi, light)
                    };
                } else {
                    gfx::blur(&mut pm,17.*self.dpi);
                    self.glass = Some(Self::glass_body(&pm,sf.w,sf.h,self.content.width()-2.*MARGIN,self.glass_h,self.dpi)?);
                }
            }
            FlyEv::Tick => self.content.tick(),
            FlyEv::Data => self.content.data(),
        }
        match cmd {
            Cmd::None => {}
            Cmd::TrayMenu(owner) => unsafe {
                if SetTimer(self.hwnd, TIMER_TRAY_MENU, 16, None) != 0 {
                    self.tray_menu = Some(crate::fly_tray::MenuWatch::new(owner));
                }
            },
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

    fn keep_ticking(&mut self) {
        let dur = if self.content.glass().is_some() { GLASS_IN_MS } else { PANEL_IN_MS };
        let opening = motion() && self.content.motion() && self.born.elapsed().as_secs_f32() * 1000.0 < dur + 40.0; // one frame past the end, so the last one is whole
        self.anim_timer = opening || self.content.animating();
    }

    pub fn animating(&self) -> bool {
        self.anim_timer
    }

    /// One animation frame, from the main loop (called once per refresh). At most every 10 ms: every refresh at
    /// 60 Hz, every other one at 144-165 Hz, still in step with the screen but half the drawing.
    pub fn anim_tick(&mut self) {
        if self.last_anim.elapsed() < std::time::Duration::from_millis(10) {
            return;
        }
        self.last_anim = std::time::Instant::now();
        // Animation frames must not launch radio, battery or media queries.
        // Their real WM_TIMER and data notifications still go through handle().
        if let (Some(layer),Some(glass),Some(sf))=(&self.opening_layer,&self.glass,&mut self.surface) {
            let t=(self.born.elapsed().as_secs_f32()*1000./PANEL_IN_MS).min(1.);
            if self.glass_floating {
                compose_unified(sf, glass, layer, self.dpi, t);
            } else {
                compose_panel(sf,glass,layer,self.dpi,t);
            }
            sf.present(self.hwnd,self.pos.0,self.pos.1);
            if t>=1. {self.opening_layer=None; self.anim_timer=self.content.animating();}
            return;
        }
        if self.pointer_light() {
            self.render();
        } else {
            let _ = self.handle(FlyEv::Tick);
        }
    }

    /// The glass window: what is on screen behind it, blurred and bent at the rim like a lens, with a dark tint
    /// so the labels read on any wallpaper. Captured once, before the window first shows.
    #[allow(clippy::too_many_arguments)]
    fn build_glass(x: i32, y: i32, pw: u32, ph: u32, w: f32, panel_h: f32, s: f32) -> Option<Pixmap> {
        let under = Self::glass_under(x, y, pw, ph, s)?;
        Self::glass_body(&under, pw, ph, w, panel_h, s)
    }

    /// What is on screen where the window will be, blurred.
    fn glass_under(x: i32, y: i32, pw: u32, ph: u32, s: f32) -> Option<Pixmap> {
        let mut under=Self::raw_under(x,y,pw,ph)?;
        gfx::blur(&mut under,17.*s);
        Some(under)
    }

    fn raw_under(x:i32,y:i32,pw:u32,ph:u32)->Option<Pixmap> {
        gfx::capture_screen(x, y, pw, ph).or_else(|| {
            let mut p = Pixmap::new(pw, ph)?;
            p.fill(Color::from_rgba8(0x30, 0x30, 0x34, 0xFF));
            Some(p)
        })
    }

    fn prepare_backdrop(raw: &Pixmap, pw: u32, ph: u32, blur_dip: f32, s: f32, prev_light: bool) -> Option<(Pixmap, bool)> {
        let mut pm = Pixmap::new(pw, ph)?;
        pm.fill(Color::from_rgba8(48, 48, 52, 255));
        gfx::blit_over(&mut pm.as_mut(), raw, 0, 0);
        gfx::blur_clamped(&mut pm, blur_dip * s);
        let pad = (MARGIN * s).round() as i32;
        let luma = gfx::backdrop_luma(
            &pm,
            pad,
            pad,
            (pw as i32 - 2 * pad).max(1),
            (ph as i32 - 2 * pad).max(1),
        );
        let light = if prev_light { luma > 0.48 } else { luma > 0.58 };
        Some((pm, light))
    }

    fn clear_glass_body(under: &Pixmap, pw: u32, ph: u32, w: f32, panel_h: f32, s: f32, light: bool) -> Option<Pixmap> {
        let mut pm = Pixmap::new(pw, ph)?;
        let (gx, gy, gw, gh, r) = (MARGIN * s, MARGIN * s, w * s, panel_h * s, GLASS_R * s);
        let sh_col = if light { (15, 23, 42, 46) } else { (0, 0, 0, 108) };
        if let Some((sh, sx, sy)) = gfx::rrect_shadow(gx, gy + 4.5 * s, gw, gh, r, 11.0 * s, sh_col) {
            gfx::blit_over(&mut pm.as_mut(), &sh, sx.round() as i32, sy.round() as i32);
        }
        let (g, lx, ly) = gfx::clear_glass(under, gx, gy, gw, gh, r, 10.0 * s, s, light)?;
        gfx::blit_over(&mut pm.as_mut(), &g, lx, ly);
        gfx::clear_glass_edge(&mut pm.as_mut(), Transform::from_scale(s, s), (MARGIN, MARGIN, w, panel_h), GLASS_R, s, light);
        Some(pm)
    }

    /// Invisible `alpha = 1/255` hit-test backing across the logical panel rect so transparent gaps between
    /// floating glass cards never click-through or trigger `WM_MOUSELEAVE` flicker under `UpdateLayeredWindow`.
    fn floating_hit_backing(pw: u32, ph: u32, w: f32, panel_h: f32, s: f32) -> Option<Pixmap> {
        let mut pm = Pixmap::new(pw, ph)?;
        if let Some(path) = gfx::rrect(MARGIN * s, MARGIN * s, w * s, panel_h * s, GLASS_R * s) {
            let mut paint = Paint::default();
            paint.set_color(Color::from_rgba8(0, 0, 0, 1));
            pm.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
        }
        Some(pm)
    }

    fn glass_body(under: &Pixmap, pw: u32, ph: u32, w: f32, panel_h: f32, s: f32) -> Option<Pixmap> {
        let mut pm = Pixmap::new(pw, ph)?;
        let (gx, gy, gw, gh, r) = (MARGIN * s, MARGIN * s, w * s, panel_h * s, GLASS_R * s);
        if let Some((sh, sx, sy)) = gfx::rrect_shadow(gx, gy + 5.0 * s, gw, gh, r, 12.0 * s, (0, 0, 0, 0x70)) {
            // straight row blends (tiny-skia's general pipeline took several ms for these two big copies)
            gfx::blit_over(&mut pm.as_mut(), &sh, sx.round() as i32, sy.round() as i32);
        }
        let (g, lx, ly) = gfx::panel_glass(under,gx,gy,gw,gh,r,16.*s)?;
        gfx::blit_over(&mut pm.as_mut(), &g, lx, ly);
        gfx::panel_sheen(&mut pm.as_mut(),gx,gy,gw,gh,r);
        gfx::dock_edge(&mut pm.as_mut(),Transform::from_scale(s,s),(MARGIN,MARGIN,w,panel_h),GLASS_R,s);
        Some(pm)
    }

    fn render_glass(&mut self, ch: f32) {
        let w = self.content.width() - 2.0 * MARGIN;
        let (padx, pady) = self.content.padding();
        let s = self.dpi;
        let panel_h = ch + 2.0 * pady;
        let top = self.content.glass_top();
        let full_h = top.map_or(panel_h, |t| t.1 + 2.0 * pady);
        let (pw, ph) = (((w + 2.0 * MARGIN) * s).ceil() as u32, ((full_h + 2.0 * MARGIN) * s).ceil() as u32);
        let sh = unsafe { GetSystemMetrics(SM_CYSCREEN) };
        let x = (self.screen_w_px - pw as i32) / 2;
        let y = match top {
            // a fixed top, growing down
            Some((f, _)) => ((sh as f32 * f) as i32 - (MARGIN * s) as i32).max(self.top_px - (40.0 * s) as i32).max(0),
            // centred, a little above the middle as macOS places it, and never under the menu bar
            None => ((sh - ph as i32) / 2 - (24.0 * s) as i32).max(self.top_px - (40.0 * s) as i32).max(0),
        };
        let (x, y) = self.content.centered_work_area().map_or((x, y), |(r, _)| {
            (r.left + (r.right - r.left - pw as i32) / 2, r.top + (r.bottom - r.top - ph as i32) / 2)
        });
        self.pos = (x, y);
        let stale = self.glass.as_ref().is_none_or(|g| g.width() != pw || g.height() != ph);
        if top.is_none() {
            if stale {
                self.glass = Self::build_glass(x, y, pw, ph, w, panel_h, s);
            }
        } else if stale || (self.glass_h - panel_h).abs() > 0.25 {
            // the screen is captured once (before the window shows); only the glass is cut again as it grows
            if self.under.as_ref().is_none_or(|u| u.width() != pw || u.height() != ph) {
                self.under = Self::glass_under(x, y, pw, ph, s);
            }
            if let Some(u) = self.under.as_ref() {
                self.glass = Self::glass_body(u, pw, ph, w, panel_h, s);
                self.glass_h = panel_h;
            }
        }
        let Some(base) = self.glass.as_ref() else { return };
        let mut pm = base.clone();
        let (ox, oy) = (MARGIN + padx, MARGIN + pady);
        let mut spots = Vec::new();
        let t = if motion() && self.content.motion() { self.born.elapsed().as_secs_f32() } else { 1.0 };
        let opening = t * 1000.0 < GLASS_IN_MS;
        {
            let mut ui = Ui {
                pm: &mut pm, s, ox, oy, mouse: self.mouse, pressed: self.press, spots: &mut spots, w: w - 2.0 * padx, fs: s, still: true,
                light_glass: false, backdrop: None, bd_ox: 0.0, bd_oy: 0.0, card_cache: None,
            };
            self.content.draw(&mut ui);
        }
        self.spots = spots;
        self.view = (s, ox, oy);
        self.content.placed(&self.spots, (x + (ox * s) as i32, y + (oy * s) as i32), s);
        if opening {
            let u = crate::gfx::reveal(t * 1000.0 / GLASS_IN_MS);
            let z = 0.935 + 0.065 * u;
            let a = crate::gfx::reveal(t / 0.16);
            if let Some(mut out) = Pixmap::new(pw, ph) {
                let (ax, ay) = (pw as f32 / 2.0, (MARGIN + panel_h / 2.0) * s);
                let paint = PixmapPaint { opacity: a, quality: tiny_skia::FilterQuality::Bilinear, ..Default::default() };
                out.draw_pixmap(0, 0, pm.as_ref(), &paint, Transform::from_row(z, 0.0, 0.0, z, ax - ax * z, ay - ay * z), None);
                pm = out;
            }
        }
        if self.surface.as_ref().is_none_or(|sf| sf.w != pw || sf.h != ph) {
            self.surface = Surface::new(pw, ph);
        }
        if let Some(sf) = self.surface.as_mut() {
            sf.bytes().copy_from_slice(pm.data());
            sf.present(self.hwnd, x, y);
        }
    }

    fn render_panel(&mut self) {
        if let Some(ch) = self.content.glass() {
            return self.render_glass(ch);
        }
        let w = self.content.width() - 2.0 * MARGIN; // the width includes the shadow margin, as in Flyout.cs
        let (padx, pady) = self.content.padding();
        let s = self.dpi;
        // measure pass: draw into a scratch pixmap sized for the tallest panel, keep the height
        let cw = w - 2.0 * padx;
        let max_h = 1000.0; // the tallest a panel measures; a shorter screen cuts it further below
        let (pw, ph_max) = (((w + 2.0 * MARGIN) * s).ceil() as u32, ((max_h + 2.0 * MARGIN) * s).ceil() as u32);
        let (ox, oy) = (MARGIN + padx, MARGIN + pady);

        self.opening_layer=None;
        use crate::menubar::Extra;
        let control=!self.kind.centred();
        let clear = control && self.content.clear_glass();
        let floating = clear && self.content.floating_cards();
        let blur_dip = self.content.blur_dip();

        // Precompute anchor position & capture raw backdrop BEFORE drawing so frame 1 of Clear Liquid Glass
        // floating cards has the real blurred backdrop and exact adaptive light/dark ink immediately.
        let top_y = self.moved.map_or(self.top_px - (7.0 * s) as i32, |m| m.1);
        let room = (self.notice_area.map_or_else(work_bottom_px, |r| r.bottom) - top_y) as f32 / s - 2.0 * MARGIN;
        let win_w = pw as i32;
        let x = if self.kind.centred() {
            (self.screen_w_px - win_w) / 2
        } else {
            self.right_px + (MARGIN * s) as i32 - win_w
        };
        let x = x.min(self.screen_w_px - win_w - (4.0 * s) as i32).max((8.0 * s) as i32);
        let x = self.notice_area.map_or(x, |r| (r.right - win_w - (4. * s) as i32).max(r.left));
        let y = self.top_px - (7.0 * s) as i32;
        let (x, y) = self.moved.unwrap_or((x, y));

        if control && self.under.is_none() && self.surface.is_none() {
            let max_px = ((room.max(160.).min(if matches!(self.kind, Extra::Notifications) { 1000. } else { 680. }) + 2. * MARGIN) * s).ceil() as u32;
            let seed_h = match self.kind {
                Extra::Tray => max_px.min((340. * s).ceil() as u32).max((180. * s).ceil() as u32),
                _ => max_px.max((490. * s).ceil() as u32),
            };
            self.under = Self::raw_under(x, y, pw, seed_h);
        }
        if clear && (self.under_blur.is_none() || (self.under_blur_dip - blur_dip).abs() > 0.05) {
            if let Some(bg) = self.under.as_ref() {
                if let Some((blurred, light)) = Self::prepare_backdrop(bg, bg.width(), bg.height(), blur_dip, s, self.light_glass) {
                    self.under_blur = Some(blurred);
                    self.under_blur_dip = blur_dip;
                    self.light_glass = light;
                    self.card_cache.clear();
                    self.glass = None;
                }
            }
        }

        // Start at the visible height. A longer device list or session history
        // falls back to the original bound, with fresh hit regions.
        let hint = match self.kind {
            Extra::ControlCenter => 520.,
            _ => max_h + 2. * MARGIN,
        };
        let ptr_light = self.pointer_light();
        let mut rows=self.surface.as_ref().filter(|_|control).map_or((hint*s).ceil() as u32,|sf|sf.h).min(ph_max);
        let (foreground,ch,mut spots)=if let Some(h)=self.content.fixed_height(){
            (None,h,Vec::new())
        }else{loop {
            let Some(mut scratch)=Pixmap::new(pw,rows) else {return};
            let mut hits=Vec::new();
            let bd = if clear { self.under_blur.as_ref() } else { None };
            let mut ui=Ui{
                pm:&mut scratch,s,ox,oy,mouse:self.mouse,pressed:self.press,spots:&mut hits,w:cw,fs:s,still:true,
                light_glass: clear && self.light_glass,
                backdrop: bd,
                bd_ox: 0.0,
                bd_oy: 0.0,
                card_cache: if floating { Some(&mut self.card_cache) } else { None },
            };
            let ch=self.content.draw(&mut ui);
            if ptr_light && !floating {ui.panel_light(padx,pady,ch);}
            if rows<ph_max && ((ch+2.*oy)*s).ceil() as u32>rows {
                rows=ph_max;
                continue;
            }
            break ((!self.kind.centred()).then_some(scratch),ch,hits);
        }};
        // no taller than the room left between its top and the bottom of the work area (above the dock): at
        // 1080p and 150% the screen is 720 DIPs, so Settings is cut there and scrolls (issue #7)
        let panel_h = (ch + 2.0 * pady).min(max_h).min(room.max(160.0));
        self.overflow = (ch + 2.0 * pady - panel_h).max(0.0);
        self.scroll = self.scroll.clamp(0.0, self.overflow);
        let total_h = ((panel_h + 2.0 * MARGIN) * s).ceil() as u32;
        if control && (self.glass.is_none() || self.glass_h != panel_h || self.glass_floating != floating) {
            self.glass=None;
            if clear {
                if floating {
                    self.glass = Self::floating_hit_backing(pw, total_h, w, panel_h, s);
                } else if let Some(ub) = self.under_blur.as_ref() {
                    self.glass = Self::clear_glass_body(ub, pw, total_h, w, panel_h, s, self.light_glass);
                }
            } else {
                self.glass=self.under.as_ref().and_then(|bg|{
                    let mut pm=Pixmap::new(pw,total_h)?;
                    pm.fill(Color::from_rgba8(48,48,52,255));
                    gfx::blit_over(&mut pm.as_mut(),bg,0,0);
                    gfx::blur(&mut pm,17.*s);
                    Self::glass_body(&pm,pw,total_h,w,panel_h,s)
                });
            }
            self.glass_h = panel_h;
            self.glass_floating = floating;
            if self.surface.is_none() { self.born = std::time::Instant::now()-std::time::Duration::from_secs_f32(self.resume_ms/1000.); }
        }
        if control && self.overflow==0. {
            if let (Some(glass),Some(layer))=(&self.glass,&foreground) {
                if self.surface.as_ref().is_none_or(|sf|sf.w!=pw || sf.h!=total_h) {
                    self.surface=None;
                    self.surface=Surface::new(pw,total_h);
                }
                if let Some(sf)=&mut self.surface {
                    self.spots=spots;
                    self.pos=(x,y);
                    self.view=(s,ox,oy);
                    self.content.placed(&self.spots,(x+(ox*s) as i32,y+(oy*s) as i32),s);
                    let t=if motion() && self.moved.is_none() {(self.born.elapsed().as_secs_f32()*1000./PANEL_IN_MS).min(1.)} else {1.};
                    if floating {
                        compose_unified(sf, glass, layer, s, t);
                    } else {
                        compose_panel(sf,glass,layer,s,t);
                    }
                    sf.present(self.hwnd,x,y);
                    if t<1. && !self.content.animating() {self.opening_layer=foreground;}
                    return;
                }
            }
        }
        let Some(mut pm)=Pixmap::new(pw,total_h) else {return};
        if let Some(lens) = self.glass.as_ref().filter(|_|control) {
            pm.data_mut().copy_from_slice(lens.data());
        } else {
            // shadow + panel
            if let Some(path) = gfx::rrect(MARGIN * s, MARGIN * s, w * s, panel_h * s, 16.0 * s) {
                if let Some((sh, sx, sy)) = gfx::shadow(&path, 13.0 * s, (0, 0, 0, 0x80)) {
                    pm.draw_pixmap(sx.round() as i32, (sy + 6.0 * s).round() as i32, sh.as_ref(), &PixmapPaint::default(), Transform::identity(), None);
                }
                // clear the panel area so the translucent fill isn't darkened by the shadow under it
                let mut clear = Paint::default();
                clear.blend_mode = tiny_skia::BlendMode::Clear;
                pm.fill_path(&path, &clear, FillRule::Winding, Transform::identity(), None);
                let mut paint = Paint::default();
                paint.set_color(rgba(self.content.panel_fill()));
                paint.anti_alias = true;
                pm.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
            }
            if let Some(p) = gfx::rrect(MARGIN * s + 0.5 * s, MARGIN * s + 0.5 * s, w * s - s, panel_h * s - s, 15.5 * s) {
                let mut paint = Paint::default();
                paint.set_color(rgba(white(0x2A)));
                paint.anti_alias = true;
                pm.stroke_path(&p, &paint, &Stroke { width: s, ..Default::default() }, Transform::identity(), None);
            }
        }
        let oy = oy - self.scroll;
        let foreground=foreground.filter(|_|self.overflow==0.);
        if foreground.is_none() {
            spots.clear();
            let bd = if clear { self.under_blur.as_ref() } else { None };
            let mut ui = Ui {
                pm: &mut pm, s, ox, oy, mouse: self.mouse, pressed: self.press, spots: &mut spots, w: cw, fs: s, still: true,
                light_glass: clear && self.light_glass,
                backdrop: bd,
                bd_ox: 0.0,
                bd_oy: 0.0,
                card_cache: if floating { Some(&mut self.card_cache) } else { None },
            };
            if self.overflow > 0.0 {
                // clipped to the panel, its edges fading where more is to scroll to
                let (sc, ov) = (self.scroll, self.overflow);
                let fade = [if sc > 0.5 { 18.0 } else { 0.0 }, if sc < ov - 0.5 { 18.0 } else { 0.0 }, 0.0, 0.0];
                let content = &mut self.content;
                ui.layer(-padx, sc - pady + 1.0, w, panel_h - 2.0, 1.0, 1.0, fade, |ui| {
                    content.draw(ui);
                });
            } else {
                self.content.draw(&mut ui);
            }
        }
        self.spots = spots;
        self.view = (s, ox, oy);


        self.pos = (x, y);
        self.content.placed(&self.spots, (x + (ox * s) as i32, y + (oy * s) as i32), s);

        if self.surface.as_ref().is_none_or(|sf| sf.w != pw || sf.h != total_h) {
            self.surface = Surface::new(pw, total_h);
        }
        // opening: fade in and grow from 96% towards the menu bar item (or the middle, for centred panels)
        let t = if motion() && self.moved.is_none() { (self.born.elapsed().as_secs_f32() * 1000.0 / PANEL_IN_MS).min(1.0) } else { 1.0 };
        if t < 1.0 {
            let e = crate::gfx::reveal(t);
            let z = 0.96 + 0.04 * e;
            let ax = if self.kind.centred() { pw as f32 / 2.0 } else { pw as f32 - MARGIN * s };
            let ay = if self.kind.centred() { total_h as f32 / 2.0 } else { MARGIN * s };
            if let Some(mut out) = Pixmap::new(pw, total_h) {
                let paint = PixmapPaint { opacity: e, quality: tiny_skia::FilterQuality::Bilinear, ..Default::default() };
                out.draw_pixmap(0, 0, pm.as_ref(), &paint, Transform::from_row(z, 0.0, 0.0, z, ax - ax * z, ay - ay * z), None);
                pm = out;
            }
        }
        if let Some(sf) = self.surface.as_mut() {
            if let Some(layer)=foreground {
                if t<1. {
                    let paint=PixmapPaint{opacity:crate::gfx::reveal(t),..Default::default()};
                    pm.draw_pixmap(0,0,layer.as_ref(),&paint,Transform::identity(),None);
                } else {gfx::blit_over(&mut pm.as_mut(),&layer,0,0);}
            }
            let src = &pm.data()[..(pw * total_h * 4) as usize];
            sf.bytes().copy_from_slice(src);
            sf.present(self.hwnd, x, y);
        }
    }

}

/// Test aid: a glass window the way `render_glass` paints it, over what is on screen in the middle right now.
#[cfg(test)]
pub fn snapshot_glass(content: &mut dyn Content, s: f32) -> (u32, u32, Vec<u8>) {
    let w = content.width() - 2.0 * MARGIN;
    let (padx, pady) = content.padding();
    let panel_h = content.glass().unwrap() + 2.0 * pady;
    let (pw, ph) = (((w + 2.0 * MARGIN) * s).ceil() as u32, ((panel_h + 2.0 * MARGIN) * s).ceil() as u32);
    let (sw, sh) = unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
    let (x, y) = ((sw - pw as i32) / 2, (sh - ph as i32) / 2);
    let mut pm = Flyout::build_glass(x, y, pw, ph, w, panel_h, s).unwrap();
    let mut spots = Vec::new();
    let mut ui = Ui {
        pm: &mut pm, s, ox: MARGIN + padx, oy: MARGIN + pady, mouse: None, pressed: None, spots: &mut spots, w: w - 2.0 * padx, fs: s, still: true,
        light_glass: false, backdrop: None, bd_ox: 0.0, bd_oy: 0.0, card_cache: None,
    };
    content.draw(&mut ui);
    // on a mid-grey so the shadow and the rim show
    let mut out = Pixmap::new(pw, ph).unwrap();
    out.fill(Color::from_rgba8(0x80, 0x80, 0x80, 255));
    out.draw_pixmap(0, 0, pm.as_ref(), &PixmapPaint::default(), Transform::identity(), None);
    (pw, ph, out.data().to_vec())
}

#[cfg(test)]
#[test]
fn smooth_labels_measure_the_text_that_is_drawn() {
    for s in [1.0, 1.25, 1.5, 2.0] {
        let mut pm = Pixmap::new(500, 80).unwrap();
        let mut spots = Vec::new();
        let mut ui = Ui {
            pm: &mut pm, s, ox: 0.0, oy: 0.0, mouse: None, pressed: None, spots: &mut spots, w: 200.0, fs: s, still: true,
            light_glass: false, backdrop: None, bd_ox: 0.0, bd_oy: 0.0, card_cache: None,
        };
        let chip = "开发工具";
        assert_eq!(ui.smooth_label_mid(8.0, 14.0, chip, 14.0, white(255), None), ui.smooth_label_width(chip, 14.0));
        let limit = ui.smooth_label_width("应用 A…", 17.0);
        assert_eq!(ui.smooth_label_mid(0.0, 14.0, "应用 ABCDEFG", 17.0, white(255), Some(limit)), limit);
    }
}

