//! macOS-style popup menu (port of MenuStyle.xaml): dark rounded panel, blue highlight, check marks and
//! shortcut hints. `popup` is modal like TrackPopupMenu: it runs its own message loop and returns the
//! chosen entry. The window holds the mouse capture, so a click anywhere else closes it.

use std::cell::RefCell;

use tiny_skia::{Color, FillRule, Paint, Pixmap, PixmapPaint, Stroke, Transform};
use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetCapture, ReleaseCapture, SetCapture, SetFocus, VK_DOWN, VK_ESCAPE, VK_RETURN, VK_UP};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::gfx::{self, Font, Surface};

pub enum Entry {
    Item { text: String, gesture: String, enabled: bool, checked: bool, symbol: Option<&'static str>, danger: bool },
    Sep,
}

impl Entry {
    pub fn item(text: impl Into<String>) -> Entry {
        // every menu shows in the interface language; strings without a translation stay English
        let text: String = text.into();
        Self::named(crate::i18n::t(&text))
    }
    /// A filename or window title supplied by the user or another application.
    pub fn named(text: impl Into<String>) -> Entry {
        let text = text.into();
        Entry::Item { text, gesture: String::new(), enabled: true, checked: false, symbol: None, danger: false }
    }
    pub fn gesture(mut self, g: &str) -> Entry {
        if let Entry::Item { gesture, .. } = &mut self {
            *gesture = g.into();
        }
        self
    }
    pub fn checked(mut self, on: bool) -> Entry {
        if let Entry::Item { checked, .. } = &mut self {
            *checked = on;
        }
        self
    }
    pub fn enabled(mut self, on: bool) -> Entry {
        if let Entry::Item { enabled, .. } = &mut self {
            *enabled = on;
        }
        self
    }
}

/// Where the menu goes, in screen pixels.
#[derive(Clone, Copy)]
pub enum Anchor {
    /// top-left at the point (the pointer)
    Point(i32, i32),
    /// centred on x, its bottom edge at y (above a dock icon)
    Above(i32, i32),
    /// left edge at x, top at y (under a menu bar item)
    Below(i32, i32),
    /// beside a side-dock icon: the near edge at x, vertically centred on y.
    /// `rightward` opens to the right (a left dock); otherwise to the left.
    Beside { x: i32, y: i32, rightward: bool },
}

const MARGIN: f64 = 14.0; // room for the shadow around the panel
const PAD: f64 = 7.0;
const MENU_RADIUS:f32=20.;
const ITEM_H: f64 = 28.0;
const SEP_H: f64 = 9.0;
const MIN_W: f64 = 222.0;

struct State {
    hover: Option<usize>,
    pointer:Option<(i32,i32)>,
    result: Option<Option<usize>>, // Some(_) once the menu is done
    rows: Vec<(f64, f64, bool)>,    // (top, height, selectable) per entry, DIPs inside the panel's content
    dpi: f64,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

fn with<R>(f: impl FnOnce(&mut State) -> R) -> Option<R> {
    STATE.with(|s| s.try_borrow_mut().ok().and_then(|mut b| b.as_mut().map(f)))
}

fn row_at(st: &State, x: i32, y: i32, w: f64) -> Option<usize> {
    let (x, y) = (x as f64 / st.dpi - MARGIN - PAD, y as f64 / st.dpi - MARGIN - PAD);
    if x < 0.0 || x > w {
        return None;
    }
    st.rows.iter().position(|&(t, h, sel)| sel && y >= t && y < t + h)
}

unsafe extern "system" fn wndproc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let (x, y) = ((lp.0 & 0xFFFF) as i16 as i32, ((lp.0 >> 16) & 0xFFFF) as i16 as i32);
    let mut rc = windows::Win32::Foundation::RECT::default();
    let _ = GetClientRect(h, &mut rc);
    let inside = x >= 0 && y >= 0 && x < rc.right && y < rc.bottom;
    let content_w = |st: &State| rc.right as f64 / st.dpi - 2.0 * (MARGIN + PAD);
    match msg {
        WM_MOUSEMOVE => {
            with(|st| {
                st.hover = row_at(st, x, y, content_w(st));
                st.pointer=st.hover.map(|_|(x/4*4,y/4*4));
            });
        }
        WM_LBUTTONDOWN | WM_RBUTTONDOWN if !inside => {
            with(|st| st.result = Some(None));
        }
        WM_LBUTTONUP | WM_RBUTTONUP if inside => {
            with(|st| {
                if let Some(i) = row_at(st, x, y, content_w(st)) {
                    st.result = Some(Some(i));
                }
            });
        }
        WM_KEYDOWN => {
            let k = wp.0 as u16;
            with(|st| {
                let sel: Vec<usize> = st.rows.iter().enumerate().filter(|r| r.1 .2).map(|r| r.0).collect();
                if sel.is_empty() {
                    if k == VK_ESCAPE.0 {
                        st.result = Some(None);
                    }
                    return;
                }
                let cur = st.hover.and_then(|h| sel.iter().position(|&i| i == h));
                if k == VK_DOWN.0 {
                    st.hover = Some(sel[cur.map(|c| (c + 1) % sel.len()).unwrap_or(0)]);
                } else if k == VK_UP.0 {
                    st.hover = Some(sel[cur.map(|c| (c + sel.len() - 1) % sel.len()).unwrap_or(sel.len() - 1)]);
                } else if k == VK_RETURN.0 {
                    if let Some(h) = st.hover {
                        st.result = Some(Some(h));
                    }
                } else if k == VK_ESCAPE.0 {
                    st.result = Some(None);
                }
            });
        }
        WM_CAPTURECHANGED | WM_CANCELMODE => {
            with(|st| {
                if st.result.is_none() {
                    st.result = Some(None);
                }
            });
        }
        WM_ACTIVATE if (wp.0 & 0xFFFF) == 0 => {
            with(|st| {
                if st.result.is_none() {
                    st.result = Some(None);
                }
            });
        }
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        _ => {}
    }
    DefWindowProcW(h, msg, wp, lp)
}

fn register() {
    use std::sync::Once;
    static ONCE: Once = Once::new();
    ONCE.call_once(|| unsafe {
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: GetModuleHandleW(None).unwrap().into(),
            lpszClassName: w!("MacDockMenu"),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            ..Default::default()
        };
        RegisterClassW(&wc);
    });
}

pub enum MenuResult {
    Chosen(usize),
    BarClick(i32),
    Step(bool),
    Dismissed,
}

pub fn popup(owner: HWND, entries: &[Entry], at: Anchor, dpi: f64) -> Option<usize> {
    match track(owner, entries, at, dpi, None) {
        MenuResult::Chosen(i) => Some(i),
        _ => None,
    }
}

pub fn bar_popup(owner: HWND, entries: &[Entry], left: i32, top: i32, dpi: f64, neighbour: &dyn Fn(i32)->bool) -> MenuResult {
    track(owner, entries, Anchor::Below(left, top), dpi, Some(neighbour))
}

fn track(owner: HWND, entries: &[Entry], at: Anchor, dpi: f64, neighbour: Option<&dyn Fn(i32)->bool>) -> MenuResult {
    crate::flyout::finish_exit(None);
    let from_bar=neighbour.is_some();
    if entries.is_empty() {
        return MenuResult::Dismissed;
    }
    register();
    let (texts,rows,content_w,pw,ph)=layout(entries,dpi,from_bar);
    let (wpx, hpx) = ((pw * dpi).ceil() as i32, (ph * dpi).ceil() as i32);

    // place it, kept on the monitor's work area
    let m = (MARGIN * dpi).round() as i32;
    let (mut x, mut yy) = match at {
        Anchor::Point(x, y) => (x - m, y - m),
        Anchor::Above(cx, bottom) => (cx - wpx / 2, bottom - hpx + m),
        Anchor::Below(left, top) => (left - m, top - m),
        Anchor::Beside { x: edge, y, rightward } => {
            let left = if rightward { edge - m } else { edge - wpx + m };
            (left, y - hpx / 2)
        }
    };
    let point = match at {
        Anchor::Point(x, y) | Anchor::Above(x, y) | Anchor::Below(x, y) | Anchor::Beside { x, y, .. } => POINT { x, y },
    };
    unsafe {
        // The provisional top left can be on a neighbouring monitor.
        let mon = MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        if GetMonitorInfoW(mon, &mut mi).as_bool() {
            let r = mi.rcMonitor;
            x = x.clamp(r.left - m, (r.right - wpx + m).max(r.left - m));
            if let Anchor::Point(..) = at {
                if yy + hpx - m > r.bottom {
                    yy -= hpx - 2 * m; // open upwards from the pointer
                }
            }
            yy = yy.clamp(r.top - m, (r.bottom - hpx + m).max(r.top - m));
        }
    }

    STATE.with(|s| *s.borrow_mut() = Some(State { hover: None, pointer:None,result: None, rows, dpi }));
    let mut surface = Surface::new(wpx as u32, hpx as u32);
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOPMOST | WS_EX_TOOLWINDOW, w!("MacDockMenu"), w!("MacDock Menu"), WS_POPUP,
            x, yy, wpx, hpx, HWND::default(), HMENU::default(), GetModuleHandleW(None).unwrap(), None,
        )
    };
    let Ok(hwnd) = hwnd else {
        STATE.with(|s| *s.borrow_mut() = None);
        return MenuResult::Dismissed;
    };
    let mut drawn_hover = None;
        let mut drawn_pointer=None;
    let mut result = MenuResult::Dismissed;
    unsafe {
        let mut seed = surface.as_ref().and_then(|sf| gfx::capture_screen(x, yy, sf.w, sf.h));
        let mut background = surface.as_mut().map(|sf| {
            let under = if crate::backdrop::PANEL_LIVE.load(std::sync::atomic::Ordering::Relaxed) {seed.clone()} else {seed.take()};
            paint_panel(sf, dpi, under);
            sf.bytes().to_vec()
        });
        let check = gfx::smooth_text("✓", Font { face: gfx::ui_face(), px: (12.0 * dpi).round() as i32, weight: 400 });
        let draw = |surface: &mut Option<Surface>, hover: Option<usize>, background:&Option<Vec<u8>>| {
            if let Some(sf) = surface.as_mut() {
                if let Some(bg) = &background { sf.bytes().copy_from_slice(bg); }
                paint(sf, entries, &texts, hover, content_w, dpi, check.as_ref());

            }
        };
        draw(&mut surface, None, &background);
        // Keep hit targets fixed. Only scale the cached pixels until the first input.
        let mut opening = if crate::flyout::motion() && wpx as i64*hpx as i64 <= 1_400_000 {
            surface.as_mut().and_then(|sf| Pixmap::from_vec(if from_bar {background.clone()?} else {sf.bytes().to_vec()},
                tiny_skia::IntSize::from_wh(wpx as u32,hpx as u32)?))
        } else { None };
        let began = std::time::Instant::now();
        let show = |sf: &mut Surface, image: Option<&Pixmap>, t: f32| {
            if let Some(img) = image.filter(|_| t<1.) {
                let remain = 1. - crate::gfx::reveal(t);
                let scale = 1.-remain*if from_bar {0.018} else {0.036};
                // Hold the actual trigger steady even after monitor clamping,
                // upward flips and side-Dock placement.
                let dx = (point.x-x).clamp(0,wpx) as f32*(1.-scale);
                let dy = (point.y-yy).clamp(0,hpx) as f32*(1.-scale);
                sf.bytes().fill(0);
                sf.pixmap().draw_pixmap(0,0,img.as_ref(),&PixmapPaint { quality:tiny_skia::FilterQuality::Bilinear, ..Default::default() },
                    Transform::from_row(scale,0.,0.,scale,dx,dy),None);
                if from_bar {paint(sf,entries,&texts,None,content_w,dpi,check.as_ref());}
                sf.present_alpha(hwnd,x,yy,(255.-remain*115.) as u8);
            } else {
                if let Some(img) = image {
                    sf.bytes().copy_from_slice(img.data());
                    if from_bar {paint(sf,entries,&texts,None,content_w,dpi,check.as_ref());}
                }
                sf.present(hwnd,x,yy);
            }
        };
        if opening.is_some() && SetTimer(hwnd,1,15,None)==0 { opening=None; }
        if let Some(sf)=surface.as_mut() { show(sf,opening.as_ref(),0.); }
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        let previous = GetForegroundWindow();
        let _ = SetForegroundWindow(hwnd);
        let _ = SetFocus(hwnd);
        SetCapture(hwnd);
        let mut pressed_bar = false;
        let mut last_pointer = POINT::default();
        let _ = GetCursorPos(&mut last_pointer);
        let mut feed = crate::backdrop::PanelFeed::default();
        crate::backdrop::PanelFeed::arm(hwnd);
        let mut msg = MSG::default();
        loop {
            if let Some(r) = with(|st| st.result).flatten() {
                if let Some(i) = r { result = MenuResult::Chosen(i); }
                break;
            }
            if GetCapture() != hwnd {
                // something took the capture without telling us (a shell popup): treat as dismiss
                break;
            }
            if !GetMessageW(&mut msg, HWND::default(), 0, 0).as_bool() {
                PostQuitMessage(msg.wParam.0 as i32);
                break;
            }
            // A synthetic move after a keyboard switch must not switch back.
            if from_bar && msg.hwnd==hwnd && msg.message==WM_MOUSEMOVE && msg.pt!=last_pointer {
                last_pointer=msg.pt;
                let mut bar = windows::Win32::Foundation::RECT::default();
                if !pressed_bar && msg.wParam.0 & 1 == 0 && GetWindowRect(owner,&mut bar).is_ok()
                    && msg.pt.y>=bar.top && msg.pt.y<bar.bottom
                    && neighbour.is_some_and(|accept|accept(msg.pt.x-bar.left)) {
                    result=MenuResult::BarClick(msg.pt.x-bar.left);
                    break;
                }
            }
            // The popup owns capture, including over its shadow and neighbouring bar titles.
            if from_bar && msg.hwnd == hwnd && matches!(msg.message, WM_LBUTTONDOWN | WM_LBUTTONUP) {
                let mut bar = windows::Win32::Foundation::RECT::default();
                let over_bar = GetWindowRect(owner, &mut bar).is_ok()
                    && msg.pt.x >= bar.left && msg.pt.x < bar.right && msg.pt.y >= bar.top && msg.pt.y < bar.bottom;
                if msg.message == WM_LBUTTONDOWN && over_bar {
                    pressed_bar = true;
                    continue;
                }
                if msg.message == WM_LBUTTONUP && pressed_bar {
                    if over_bar { result = MenuResult::BarClick(msg.pt.x - bar.left); }
                    break;
                }
            }
            // keys go to the menu even if the owner still has focus
            if msg.message == WM_KEYDOWN {
                use windows::Win32::UI::Input::KeyboardAndMouse::{VK_LEFT, VK_RIGHT, VK_HOME, VK_END};
                let k = msg.wParam.0 as u16;
                let enabled = |e: &Entry| matches!(e, Entry::Item { enabled: true, .. });
                if k == VK_HOME.0 || k == VK_END.0 {
                    with(|s| s.hover = if k == VK_HOME.0 { entries.iter().position(enabled) } else { entries.iter().rposition(enabled) });
                    msg.message = WM_NULL;
                }
                if k == VK_RIGHT.0 || k == VK_LEFT.0 {
                    let row = if k == VK_LEFT.0 { Some(0) } else { with(|s| s.hover).flatten() };
                    if let Some(i) = row {
                        let arrow = if k == VK_LEFT.0 { "‹" } else { "›" };
                        if matches!(entries.get(i), Some(Entry::Item { gesture, enabled: true, .. }) if gesture == arrow) {
                            result = MenuResult::Chosen(i);
                            break;
                        }
                    }
                    if from_bar { result = MenuResult::Step(k == VK_RIGHT.0); break; }
                }
                msg.hwnd = hwnd;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
            let hover = with(|st| st.hover).flatten();
            let mut refreshed = false;
            if msg.hwnd==hwnd && msg.message==WM_TIMER && msg.wParam.0==crate::backdrop::PANEL_TIMER {
                if let Some(sf)=surface.as_mut() {
                    if let Some(pm)=feed.frame(hwnd,(x,yy),sf.w,sf.h,seed.as_ref()) {
                        paint_panel(sf,dpi,Some(pm));
                        if let Some(bg)=background.as_mut(){bg.copy_from_slice(sf.bytes());}
                        refreshed=true;
                    }
                }
            }
            let point_light=if from_bar {with(|st|st.pointer).flatten()}else{None};
            if refreshed || hover != drawn_hover || point_light!=drawn_pointer {
                drawn_pointer=point_light;
                drawn_hover = hover;
                if opening.take().is_some() { let _ = KillTimer(hwnd,1); }
                draw(&mut surface, hover, &background);
                if let Some(sf)=surface.as_ref() { sf.present(hwnd,x,yy); }
            } else if opening.is_some() && msg.hwnd == hwnd && msg.message == WM_TIMER {
                let t = (began.elapsed().as_secs_f32()/0.115).min(1.);
                if let Some(sf)=surface.as_mut() { show(sf,opening.as_ref(),t); }
                if t>=1. { opening=None; let _ = KillTimer(hwnd,1); }
            }
        }
        STATE.with(|s| *s.borrow_mut() = None);
        let _ = ReleaseCapture();
        // Destroying an active unowned popup lets Windows select an unrelated app.
        if from_bar && GetForegroundWindow() == hwnd && IsWindow(previous).as_bool() {
            let _ = SetForegroundWindow(previous);
        }
        let _ = DestroyWindow(hwnd);
        if !owner.0.is_null() {
            crate::ensure_no_activate(owner);
        }
    }
    result
}

#[test]
fn menu_glass_keeps_rounded_transparency_and_fallback() {
    for dpi in [1., 1.5, 2.] {
        let mut sf = Surface::new(460,320).unwrap();
        for c in [None,Some(0),Some(255)] {
            let under = c.map(|v| {
                let mut p = Pixmap::new(460,320).unwrap();
                p.fill(Color::from_rgba8(v,v,v,255));
                p
            });
            paint_panel(&mut sf,dpi,under);
            let bytes = sf.bytes();
            assert!(bytes[3] < 20);
            let center = (460*160+230)*4;
            assert!(bytes[center+3] >= 220 && bytes[center] < 150);
            assert!(bytes.chunks_exact(4).all(|p| p[..3].iter().all(|&v|v<=p[3])));
        }
    }
}

type Labels=Vec<Option<(Pixmap,Option<Pixmap>)>>;
fn layout(entries:&[Entry],dpi:f64,from_bar:bool)->(Labels,Vec<(f64,f64,bool)>,f64,f64,f64) {
    let font = Font { face: gfx::ui_face(), px: (if from_bar {14.5} else {14.0} * dpi).round() as i32, weight: 500 };
    let label=|s:&str|gfx::panel_text(s,Font{px:font.px*2,..font},(255,255,255));
    // texts first: their widths size the panel
    let mut texts: Vec<Option<(Pixmap, Option<Pixmap>)>> = Vec::new();
    let mut rows = Vec::new();
    let (mut y, mut text_w, mut gest_w) = (0.0, 0.0f64, 0.0f64);
    for e in entries {
        match e {
            Entry::Item { text, gesture, enabled, danger, .. } => {
                let t = if *danger {gfx::panel_text(text,Font{px:font.px*2,..font},(255,132,132))}else{label(text)};
                let g = if gesture.is_empty() { None } else { label(gesture) };
                text_w = text_w.max((if matches!(e,Entry::Item{symbol:Some(_),..}) {12.} else {0.}) + t.as_ref().map(|p| p.width() as f64 / dpi).unwrap_or(0.0));
                gest_w = gest_w.max(g.as_ref().map(|p| p.width() as f64 / dpi + 28.0).unwrap_or(0.0));
                texts.push(t.map(|t| (t, g)));
                rows.push((y, ITEM_H, *enabled));
                y += ITEM_H;
            }
            Entry::Sep => {
                texts.push(None);
                rows.push((y, SEP_H, false));
                y += SEP_H;
            }
        }
    }
    let content_w = (6.0 + 18.0 + text_w + gest_w + 12.0).max(if from_bar { 238. } else if entries.iter().any(|e|matches!(e,Entry::Item{symbol:Some(_),..})) {172.} else { MIN_W }).ceil();
    let (pw, ph) = (content_w + 2.0 * (PAD + MARGIN), y + 2.0 * (PAD + MARGIN));
    (texts,rows,content_w,pw,ph)
}

fn paint_panel(sf: &mut Surface, dpi: f64, under: Option<Pixmap>) {
    let (pw, ph) = (sf.w as f64 / dpi - 2.0 * MARGIN, sf.h as f64 / dpi - 2.0 * MARGIN);
    let mut pm = sf.pixmap();
    pm.fill(Color::TRANSPARENT);
    let base = Transform::from_scale(dpi as f32, dpi as f32);
    let Some(panel) = gfx::rrect(MARGIN as f32, MARGIN as f32, pw as f32, ph as f32, MENU_RADIUS) else { return };
    // shadow: blur 20, 5 down, 45% black
    if let Some(sp) = panel.clone().transform(base.pre_translate(0.0, 5.0)) {
        if let Some((sh, ox, oy)) = gfx::shadow(&sp, (20.0 * dpi) as f32 / 2.0, (0, 0, 0, 0x73)) {
            pm.draw_pixmap(ox.round() as i32, oy.round() as i32, sh.as_ref(), &PixmapPaint::default(), Transform::identity(), None);
        }
    }
    let mut paint = Paint::default();
    paint.anti_alias = true;
    // knock the shadow out under the panel so the translucent fill shows the desktop, not the shadow
    paint.blend_mode = tiny_skia::BlendMode::Clear;
    pm.fill_path(&panel, &paint, FillRule::Winding, base, None);
    paint.blend_mode = tiny_skia::BlendMode::SourceOver;
    let s = dpi as f32;
    let glass = under.and_then(|mut pixels| {
        gfx::blur(&mut pixels, 18.*s);
        let pad = MARGIN as f32*s;
        gfx::panel_glass(&pixels,pad,pad,pw as f32*s,ph as f32*s,MENU_RADIUS*s,14.*s)
    });
    if let Some((layer, gx, gy)) = glass {
        gfx::blit_over(&mut pm,&layer,gx,gy);
        gfx::panel_sheen(&mut pm,MARGIN as f32*s,MARGIN as f32*s,pw as f32*s,ph as f32*s,MENU_RADIUS*s);
    } else {
        paint.set_color(Color::from_rgba8(0x30, 0x2D, 0x2C, 0xE7));
        pm.fill_path(&panel, &paint, FillRule::Winding, base, None);
    }
    gfx::dock_edge(&mut pm,base,(MARGIN as f32,MARGIN as f32,pw as f32,ph as f32),MENU_RADIUS,s);
    paint.set_color(Color::from_rgba8(255, 255, 255, 0x21));
    pm.stroke_path(&panel, &paint, &Stroke { width: 0.8, ..Default::default() }, base, None);

}
fn paint(sf: &mut Surface, entries: &[Entry], texts: &[Option<(Pixmap, Option<Pixmap>)>], hover: Option<usize>, cw: f64, dpi: f64, check: Option<&Pixmap>) {
    let base = Transform::from_scale(dpi as f32, dpi as f32);
    let mut pm = sf.pixmap();
    let mut paint = Paint::default();
    paint.anti_alias = true;
    let (left, top) = (MARGIN + PAD, MARGIN + PAD);
    let mut y = top;
    for (i, e) in entries.iter().enumerate() {
        match e {
            Entry::Sep => {
                if let Some(r) = tiny_skia::Rect::from_xywh((left + 10.0) as f32, (y + 4.0) as f32, (cw - 20.0) as f32, 1.0 / dpi as f32) {
                    paint.set_color(Color::from_rgba8(255, 255, 255, 0x2E));
                    pm.fill_rect(r, &paint, base, None);
                }
                y += SEP_H;
            }
            Entry::Item { enabled, checked, symbol, danger, .. } => {
                let op = if *enabled { 1.0 } else { 0.4 };
                if hover == Some(i) && *enabled {
                    if let Some(hl) = gfx::rrect(left as f32, y as f32, cw as f32, ITEM_H as f32, 12.0) {
                        paint.set_color(Color::from_rgba8(255, 108, 6, 246));
                        if let Some(shader) = tiny_skia::LinearGradient::new(
                            tiny_skia::Point::from_xy(0.,y as f32),tiny_skia::Point::from_xy(0.,(y+ITEM_H) as f32),
                            vec![tiny_skia::GradientStop::new(0.,Color::from_rgba8(255,133,21,250)),
                                 tiny_skia::GradientStop::new(1.,Color::from_rgba8(238,87,5,247))],
                            tiny_skia::SpreadMode::Pad,Transform::identity()) { paint.shader=shader; }
                        if symbol.is_some() {
                            paint.set_color(if *danger {Color::from_rgba8(36,38,166,105)} else {Color::from_rgba8(255,255,255,38)});
                        }
                        pm.fill_path(&hl, &paint, FillRule::Winding, base, None);
                        if let Some((x,py))=with(|st|st.pointer).flatten(){
                            gfx::glass_light(&mut pm,base,(left as f32,y as f32,cw as f32,ITEM_H as f32),
                                12.,(x as f32/dpi as f32,py as f32/dpi as f32),92.,(212,237,255,59),171);
                        }
                    }
                }
                if let Some((t, g)) = &texts[i] {
                    let ty = ((y + (ITEM_H - t.height() as f64 / dpi) / 2.0) * dpi).round() as f32;
                    let pp = PixmapPaint { opacity: op, ..Default::default() };
                    let inset=if symbol.is_some(){36.}else{24.};
                    if let Some(s)=symbol {
                        let rgb=if *danger {(255,132,132)}else{(246,248,255)};
                        if let Some(icon)=gfx::panel_text(s,Font{face:"Segoe MDL2 Assets",px:(28.*dpi).round() as i32,weight:400},rgb) {
                            let x=((left+18.)*dpi-icon.width() as f64/2.).round() as f32;
                            let y=((y+ITEM_H/2.)*dpi-icon.height() as f64/2.).round() as f32;
                            pm.draw_pixmap(0,0,icon.as_ref(),&pp,Transform::from_translate(x,y),None);
                        }
                    }
                    pm.draw_pixmap(0, 0, t.as_ref(), &pp, Transform::from_translate(((left + inset) * dpi).round() as f32, ty), None);
                    if let Some(g) = g {
                        let gx = ((left + cw - 12.0) * dpi).round() as f32 - g.width() as f32;
                        let gp = PixmapPaint { opacity: op * if hover==Some(i){1.}else{0.70}, ..Default::default() };
                        pm.draw_pixmap(0, 0, g.as_ref(), &gp, Transform::from_translate(gx, ty), None);
                    }
                    if *checked {
                        if let Some(c) = check {
                            let cx = ((left + 6.0 + 9.0) * dpi).round() as f32 - c.width() as f32 / 2.0;
                            let cy = ((y + ITEM_H / 2.0) * dpi).round() as f32 - c.height() as f32 / 2.0;
                            pm.draw_pixmap(0, 0, c.as_ref(), &pp, Transform::from_translate(cx, cy), None);
                        }
                    }
                }
                y += ITEM_H;
            }
        }
    }
}
