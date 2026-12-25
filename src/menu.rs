//! macOS-style popup menu (port of MenuStyle.xaml): dark rounded panel, blue highlight, check marks and
//! shortcut hints. `popup` is modal like TrackPopupMenu: it runs its own message loop and returns the
//! chosen entry. The window holds the mouse capture, so a click anywhere else closes it.

use std::cell::RefCell;

#[cfg(test)]
use tiny_skia::{Color, FillRule, Paint, PixmapPaint, Stroke, Transform};
use tiny_skia::Pixmap;
use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Dwm::DwmFlush;
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetCapture, ReleaseCapture, SetCapture, SetFocus, VK_DOWN, VK_ESCAPE, VK_RETURN, VK_UP};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::gfx::{self, Font};
#[cfg(test)]
use crate::gfx::Surface;
use crate::gpu_ui::{self, FrameOpts, GpuDrawList, GpuSurface, PlateSpec, PlateStyle};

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
        WM_PAINT => {
            let _ = windows::Win32::Graphics::Gdi::ValidateRect(h, None);
            return LRESULT(0);
        }
        WM_ERASEBKGND => return LRESULT(1),
        WM_NCHITTEST => {
            let mut wr = windows::Win32::Foundation::RECT::default();
            if GetWindowRect(h, &mut wr).is_ok() {
                let (cx, cy) = (x - wr.left, y - wr.top);
                let dpi = with(|st| st.dpi).unwrap_or(1.0);
                let m = (MARGIN * dpi).round() as i32;
                let w = wr.right - wr.left;
                let ht = wr.bottom - wr.top;
                let in_panel = cx >= m && cx < w - m && cy >= m && cy < ht - m;
                return LRESULT(if in_panel { HTCLIENT as isize } else { HTTRANSPARENT as isize });
            }
            return LRESULT(HTCLIENT as isize);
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

    STATE.with(|s| *s.borrow_mut() = Some(State { hover: None, pointer: None, result: None, rows, dpi }));
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_NOREDIRECTIONBITMAP | WS_EX_TOPMOST | WS_EX_TOOLWINDOW, w!("MacDockMenu"), w!("MacDock Menu"), WS_POPUP,
            x, yy, wpx, hpx, HWND::default(), HMENU::default(), GetModuleHandleW(None).unwrap(), None,
        )
    };
    let Ok(hwnd) = hwnd else {
        STATE.with(|s| *s.borrow_mut() = None);
        return MenuResult::Dismissed;
    };
    let mut gpu = GpuSurface::new(hwnd, "Menu").ok();
    let mut last_gpu_gen = gpu.as_ref().map_or(0, |g| g.generation());
    if let Some(g) = gpu.as_mut() {
        let _ = g.resize(wpx as u32, hpx as u32);
    }
    let mut dl = GpuDrawList::new();
    let mut drawn_hover = None;
    let mut drawn_pointer = None;
    let mut result = MenuResult::Dismissed;
    unsafe {
        let mut seed = gfx::capture_screen(x, yy, wpx as u32, hpx as u32);
        let mut has_backdrop = false;
        let mut bd_gen = 1u64;
        let upload_bg = |g: &mut GpuSurface, bg: Option<&Pixmap>, gen: u64| -> bool {
            if let Some(pm) = bg {
                if g.upload_backdrop(gen, pm) {
                    return g.blur_backdrop(18.0 * dpi as f32, false);
                }
            }
            false
        };
        if let Some(g) = gpu.as_mut() {
            has_backdrop = upload_bg(g, seed.as_ref(), bd_gen);
            if !crate::backdrop::PANEL_LIVE.load(std::sync::atomic::Ordering::Relaxed) {
                seed = None;
            }
        }
        let check = crate::dwrite::rasterize("✓", Font { face: gfx::ui_face(), px: (12.0 * dpi).round() as i32, weight: 500 }, true);
        let syms: Vec<Option<(crate::dwrite::GlyphMask, [f32; 4])>> = entries
            .iter()
            .map(|e| match e {
                Entry::Item { symbol: Some(s), danger, .. } => {
                    let col = if *danger {
                        gpu_ui::rgba8_f32((255, 132, 132, 255))
                    } else {
                        gpu_ui::rgba8_f32((246, 248, 255, 255))
                    };
                    crate::dwrite::rasterize(s, Font { face: "Segoe MDL2 Assets", px: (14.0 * dpi).round() as i32, weight: 400 }, true)
                        .map(|m| (m, col))
                }
                _ => None,
            })
            .collect();
        if let Some(g) = gpu.as_mut() {
            upload_menu_textures(g, &texts, &syms, check.as_ref());
        }

        let bd_xform = [0.0, 0.0, 1.0 / (wpx.max(1) as f32), 1.0 / (hpx.max(1) as f32)];
        let render_menu = |gpu: &mut Option<GpuSurface>,
                           last_gen: &mut u64,
                           dl: &mut GpuDrawList,
                           hover: Option<usize>,
                           pointer: Option<(i32, i32)>,
                           has_bd: &mut bool,
                           bd_src: Option<&Pixmap>,
                           bd_tag: u64,
                           opts: FrameOpts| {
            let Some(g) = gpu.as_mut() else { return };
            let cur_gen = g.generation();
            if cur_gen != *last_gen {
                *last_gen = cur_gen;
                if let Some(pm) = bd_src {
                    *has_bd = upload_bg(g, Some(pm), bd_tag);
                }
                upload_menu_textures(g, &texts, &syms, check.as_ref());
            }
            build_menu_draw_list(
                dl,
                entries,
                &texts,
                &syms,
                hover,
                pointer,
                content_w,
                wpx as u32,
                hpx as u32,
                dpi,
                check.as_ref(),
                *has_bd,
            );
            let _ = g.render(dl, opts);
            let post_gen = g.generation();
            if post_gen != *last_gen {
                *last_gen = post_gen;
                if let Some(pm) = bd_src {
                    *has_bd = upload_bg(g, Some(pm), bd_tag);
                }
                upload_menu_textures(g, &texts, &syms, check.as_ref());
                build_menu_draw_list(
                    dl,
                    entries,
                    &texts,
                    &syms,
                    hover,
                    pointer,
                    content_w,
                    wpx as u32,
                    hpx as u32,
                    dpi,
                    check.as_ref(),
                    *has_bd,
                );
                let _ = g.render(dl, opts);
            }
        };

        let mut opening = crate::flyout::motion() && (wpx as i64) * (hpx as i64) <= 1_400_000;
        let began = std::time::Instant::now();
        let open_opts = |t: f32| -> FrameOpts {
            if t >= 1.0 {
                return FrameOpts { bd_xform, ..Default::default() };
            }
            let remain = 1.0 - crate::gfx::reveal(t);
            let scale = 1.0 - remain * if from_bar { 0.018 } else { 0.036 };
            let ax = (point.x - x).clamp(0, wpx) as f32;
            let ay = (point.y - yy).clamp(0, hpx) as f32;
            let opacity = ((255.0 - remain * 115.0) / 255.0).clamp(0.0, 1.0);
            FrameOpts { anchor: [ax, ay], scale, opacity, bd_xform, ..Default::default() }
        };

        render_menu(
            &mut gpu,
            &mut last_gpu_gen,
            &mut dl,
            None,
            None,
            &mut has_backdrop,
            seed.as_ref(),
            bd_gen,
            if opening { open_opts(0.0) } else { FrameOpts { bd_xform, ..Default::default() } },
        );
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

        // Handle one message; returns Some(true) to break with `result`, Some(false) on WM_QUIT, None to continue.
        let mut handle_msg = |msg: &mut MSG,
                              gpu: &mut Option<GpuSurface>,
                              last_gen: &mut u64,
                              dl: &mut GpuDrawList,
                              seed: &mut Option<Pixmap>,
                              result: &mut MenuResult,
                              opening: &mut bool,
                              has_backdrop: &mut bool,
                              bd_gen: &mut u64,
                              drawn_hover: &mut Option<usize>,
                              drawn_pointer: &mut Option<(i32, i32)>|
         -> Option<bool> {
            // Allow PrtSc / Win+Shift+S to capture the screen while this popup menu is open!
            if msg.hwnd.0.is_null() && msg.message == crate::win_takeover::WM_TAKEOVER_ACT {
                if msg.wParam.0 == crate::win_takeover::ACT_SNIP {
                    crate::snip::stage_capture();
                    crate::push(crate::Ev::StartSnip);
                    *result = MenuResult::Dismissed;
                    return Some(true);
                }
            }
            // A synthetic move after a keyboard switch must not switch back.
            if from_bar && msg.hwnd == hwnd && msg.message == WM_MOUSEMOVE && msg.pt != last_pointer {
                last_pointer = msg.pt;
                let mut bar = windows::Win32::Foundation::RECT::default();
                if !pressed_bar
                    && msg.wParam.0 & 1 == 0
                    && GetWindowRect(owner, &mut bar).is_ok()
                    && msg.pt.y >= bar.top
                    && msg.pt.y < bar.bottom
                    && neighbour.is_some_and(|accept| accept(msg.pt.x - bar.left))
                {
                    *result = MenuResult::BarClick(msg.pt.x - bar.left);
                    return Some(true);
                }
            }
            // The popup owns capture, including over its shadow and neighbouring bar titles.
            if from_bar && msg.hwnd == hwnd && matches!(msg.message, WM_LBUTTONDOWN | WM_LBUTTONUP) {
                let mut bar = windows::Win32::Foundation::RECT::default();
                let over_bar = GetWindowRect(owner, &mut bar).is_ok()
                    && msg.pt.x >= bar.left
                    && msg.pt.x < bar.right
                    && msg.pt.y >= bar.top
                    && msg.pt.y < bar.bottom;
                if msg.message == WM_LBUTTONDOWN && over_bar {
                    pressed_bar = true;
                    return None;
                }
                if msg.message == WM_LBUTTONUP && pressed_bar {
                    if over_bar {
                        *result = MenuResult::BarClick(msg.pt.x - bar.left);
                    }
                    return Some(true);
                }
            }
            // keys go to the menu even if the owner still has focus
            if msg.message == WM_KEYDOWN {
                use windows::Win32::UI::Input::KeyboardAndMouse::{VK_END, VK_HOME, VK_LEFT, VK_RIGHT};
                let k = msg.wParam.0 as u16;
                let enabled = |e: &Entry| matches!(e, Entry::Item { enabled: true, .. });
                if k == VK_HOME.0 || k == VK_END.0 {
                    with(|s| {
                        s.hover = if k == VK_HOME.0 {
                            entries.iter().position(enabled)
                        } else {
                            entries.iter().rposition(enabled)
                        }
                    });
                    msg.message = WM_NULL;
                }
                if k == VK_RIGHT.0 || k == VK_LEFT.0 {
                    let row = if k == VK_LEFT.0 { Some(0) } else { with(|s| s.hover).flatten() };
                    if let Some(i) = row {
                        let arrow = if k == VK_LEFT.0 { "‹" } else { "›" };
                        if matches!(entries.get(i), Some(Entry::Item { gesture, enabled: true, .. }) if gesture == arrow) {
                            *result = MenuResult::Chosen(i);
                            return Some(true);
                        }
                    }
                    if from_bar {
                        *result = MenuResult::Step(k == VK_RIGHT.0);
                        return Some(true);
                    }
                }
                msg.hwnd = hwnd;
            }
            let _ = TranslateMessage(msg);
            DispatchMessageW(msg);
            let hover = with(|st| st.hover).flatten();
            let mut refreshed = false;
            if msg.hwnd == hwnd && msg.message == WM_TIMER && msg.wParam.0 == crate::backdrop::PANEL_TIMER {
                if let Some(pm) = feed.frame(hwnd, (x, yy), wpx as u32, hpx as u32, seed.as_ref()) {
                    if let Some(g) = gpu.as_mut() {
                        *bd_gen = bd_gen.wrapping_add(1).max(1);
                        *has_backdrop = upload_bg(g, Some(&pm), *bd_gen);
                        *seed = Some(pm);
                        refreshed = true;
                    }
                }
            }
            let point_light = if from_bar { with(|st| st.pointer).flatten() } else { None };
            if refreshed || hover != *drawn_hover || point_light != *drawn_pointer {
                *drawn_pointer = point_light;
                *drawn_hover = hover;
                *opening = false;
                render_menu(gpu, last_gen, dl, hover, point_light, has_backdrop, seed.as_ref(), *bd_gen, FrameOpts { bd_xform, ..Default::default() });
            }
            None
        };

        // Phase 1: DwmFlush-paced PeekMessageW opening reveal (replaces SetTimer 15ms)
        let mut quit_loop = false;
        while opening {
            if let Some(r) = with(|st| st.result).flatten() {
                if let Some(i) = r {
                    result = MenuResult::Chosen(i);
                }
                quit_loop = true;
                break;
            }
            if GetCapture() != hwnd {
                quit_loop = true;
                break;
            }
            while PeekMessageW(&mut msg, HWND::default(), 0, 0, PM_REMOVE).as_bool() {
                if msg.message == WM_QUIT {
                    PostQuitMessage(msg.wParam.0 as i32);
                    quit_loop = true;
                    break;
                }
                if handle_msg(&mut msg, &mut gpu, &mut last_gpu_gen, &mut dl, &mut seed, &mut result, &mut opening, &mut has_backdrop, &mut bd_gen, &mut drawn_hover, &mut drawn_pointer).is_some() {
                    quit_loop = true;
                    break;
                }
                if !opening {
                    break;
                }
            }
            if quit_loop || !opening {
                break;
            }
            let t = (began.elapsed().as_secs_f32() / 0.115).min(1.0);
            render_menu(&mut gpu, &mut last_gpu_gen, &mut dl, drawn_hover, drawn_pointer, &mut has_backdrop, seed.as_ref(), bd_gen, open_opts(t));
            if t >= 1.0 {
                opening = false;
            } else {
                let _ = DwmFlush();
            }
        }

        // Phase 2: Idle blocking GetMessageW loop
        if !quit_loop {
            loop {
                if let Some(r) = with(|st| st.result).flatten() {
                    if let Some(i) = r {
                        result = MenuResult::Chosen(i);
                    }
                    break;
                }
                if GetCapture() != hwnd {
                    break;
                }
                if !GetMessageW(&mut msg, HWND::default(), 0, 0).as_bool() {
                    PostQuitMessage(msg.wParam.0 as i32);
                    break;
                }
                if handle_msg(&mut msg, &mut gpu, &mut last_gpu_gen, &mut dl, &mut seed, &mut result, &mut opening, &mut has_backdrop, &mut bd_gen, &mut drawn_hover, &mut drawn_pointer).is_some() {
                    break;
                }
            }
        }

        STATE.with(|s| *s.borrow_mut() = None);
        if let Some(g) = gpu.as_mut() {
            g.release_transient();
        }
        drop(gpu);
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

type Labels = Vec<Option<(crate::dwrite::GlyphMask, [f32; 4], Option<crate::dwrite::GlyphMask>)>>;
fn layout(entries:&[Entry],dpi:f64,from_bar:bool)->(Labels,Vec<(f64,f64,bool)>,f64,f64,f64) {
    let font = Font { face: gfx::ui_face(), px: (if from_bar {14.5} else {14.0} * dpi).round() as i32, weight: 500 };
    // texts first: their widths size the panel (DirectWrite native metrics & ClearType RGB masks)
    let mut texts: Labels = Vec::new();
    let mut rows = Vec::new();
    let (mut y, mut text_w, mut gest_w) = (0.0, 0.0f64, 0.0f64);
    for e in entries {
        match e {
            Entry::Item { text, gesture, enabled, danger, .. } => {
                let col = if *danger {
                    gpu_ui::rgba8_f32((255, 132, 132, 255))
                } else {
                    [1.0, 1.0, 1.0, 1.0]
                };
                let t = crate::dwrite::rasterize(text, font, false);
                let g = if gesture.is_empty() { None } else { crate::dwrite::rasterize(gesture, font, false) };
                text_w = text_w.max((if matches!(e,Entry::Item{symbol:Some(_),..}) {12.} else {0.}) + t.as_ref().map(|p| p.w as f64 / dpi).unwrap_or(0.0));
                gest_w = gest_w.max(g.as_ref().map(|p| p.w as f64 / dpi + 28.0).unwrap_or(0.0));
                texts.push(t.map(|t| (t, col, g)));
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

#[cfg(test)]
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

#[inline]
fn menu_tex_key(tag: u64, index: usize) -> u64 {
    tag ^ ((index as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15))
}

fn upload_menu_textures(
    surf: &mut GpuSurface,
    texts: &[Option<(crate::dwrite::GlyphMask, [f32; 4], Option<crate::dwrite::GlyphMask>)>],
    syms: &[Option<(crate::dwrite::GlyphMask, [f32; 4])>],
    check: Option<&crate::dwrite::GlyphMask>,
) {
    if let Some(c) = check {
        surf.ensure_texture_rgba(0x4D4E_5543, c.w, c.h, &c.bgra, false);
    }
    for (i, pair) in texts.iter().enumerate() {
        if let Some((t, _, g)) = pair {
            surf.ensure_texture_rgba(menu_tex_key(0x4D4E_5554, i), t.w, t.h, &t.bgra, false);
            if let Some(gp) = g {
                surf.ensure_texture_rgba(menu_tex_key(0x4D4E_5547, i), gp.w, gp.h, &gp.bgra, false);
            }
        }
    }
    for (i, sym) in syms.iter().enumerate() {
        if let Some((s, _)) = sym {
            surf.ensure_texture_rgba(menu_tex_key(0x4D4E_5553, i), s.w, s.h, &s.bgra, false);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn build_menu_draw_list(
    dl: &mut GpuDrawList,
    entries: &[Entry],
    texts: &[Option<(crate::dwrite::GlyphMask, [f32; 4], Option<crate::dwrite::GlyphMask>)>],
    syms: &[Option<(crate::dwrite::GlyphMask, [f32; 4])>],
    hover: Option<usize>,
    pointer: Option<(i32, i32)>,
    cw: f64,
    wpx: u32,
    hpx: u32,
    dpi: f64,
    check: Option<&crate::dwrite::GlyphMask>,
    has_backdrop: bool,
) {
    dl.clear();
    let s = dpi as f32;
    let pw = wpx as f32 / s - 2.0 * MARGIN as f32;
    let ph = hpx as f32 / s - 2.0 * MARGIN as f32;
    let m = MARGIN as f32 * s;

    dl.push_plate(PlateSpec {
        rect: [m, m, pw * s, ph * s],
        radius: MENU_RADIUS * s,
        dpi: s,
        style: PlateStyle::FrostedPanel,
        bevel_band: 14.0 * s,
        shadow_alpha: 0x73 as f32 / 255.0,
        shadow_radius: 10.0 * s,
        shadow_drop: 5.0 * s,
        tint_rgba: if has_backdrop { [0.0; 4] } else { gpu_ui::rgba8_f32((0x30, 0x2D, 0x2C, 0xE7)) },
        rim_alpha: 1.0,
        alpha: 1.0,
        ..Default::default()
    });
    dl.push_outline(
        m,
        m,
        pw * s,
        ph * s,
        MENU_RADIUS * s,
        0.8 * s,
        gpu_ui::rgba8_f32((255, 255, 255, 0x21)),
    );

    let left = (MARGIN + PAD) as f32;
    let mut y = (MARGIN + PAD) as f32;
    let cwf = cw as f32;
    for (i, e) in entries.iter().enumerate() {
        match e {
            Entry::Sep => {
                dl.push_rrect(
                    (left + 10.0) * s,
                    (y + 4.0) * s,
                    (cwf - 20.0) * s,
                    1.0,
                    0.0,
                    gpu_ui::rgba8_f32((255, 255, 255, 0x2E)),
                );
                y += SEP_H as f32;
            }
            Entry::Item { enabled, checked, symbol, danger, .. } => {
                let op = if *enabled { 1.0 } else { 0.4 };
                if hover == Some(i) && *enabled {
                    let rx = left * s;
                    let ry = y * s;
                    let rw = cwf * s;
                    let rh = ITEM_H as f32 * s;
                    if symbol.is_some() {
                        let col = if *danger { (166, 38, 36, 105) } else { (255, 255, 255, 38) };
                        dl.push_rrect(rx, ry, rw, rh, 12.0 * s, gpu_ui::rgba8_f32(col));
                    } else {
                        dl.push_gradient_rrect(
                            rx,
                            ry,
                            rw,
                            rh,
                            12.0 * s,
                            [0.0, ry],
                            [0.0, ry + rh],
                            gpu_ui::rgba8_f32((21, 133, 255, 250)),
                            gpu_ui::rgba8_f32((5, 87, 238, 247)),
                        );
                    }
                    if let Some((px, py)) = pointer {
                        dl.push_glass_light(
                            [rx, ry, rw, rh],
                            12.0 * s,
                            [px as f32, py as f32],
                            92.0 * s,
                            gpu_ui::rgba8_f32((212, 237, 255, 59)),
                            gpu_ui::rgba8_f32((212, 237, 255, 171)),
                            1.15 * s,
                        );
                    }
                }
                if let Some((t, col, g)) = &texts[i] {
                    let ty = ((y as f64 + (ITEM_H - t.h as f64 / dpi) / 2.0) * dpi).round() as f32;
                    let inset = if symbol.is_some() { 36.0 } else { 24.0 };
                    if let Some((icon, icol)) = syms.get(i).and_then(|v| v.as_ref()) {
                        let ix = ((left as f64 + 18.0) * dpi - icon.w as f64 / 2.0).round() as f32;
                        let iy = ((y as f64 + ITEM_H / 2.0) * dpi - icon.h as f64 / 2.0).round() as f32;
                        dl.push_dwrite_gray_text(menu_tex_key(0x4D4E_5553, i), ix, iy, icon.w as f32, icon.h as f32, [icol[0], icol[1], icol[2], icol[3] * op]);
                    }
                    dl.push_cleartype_text(
                        menu_tex_key(0x4D4E_5554, i),
                        ((left + inset) * s).round(),
                        ty,
                        t.w as f32,
                        t.h as f32,
                        [col[0], col[1], col[2], col[3] * op],
                    );
                    if let Some(gp) = g {
                        let gx = ((left + cwf - 12.0) * s).round() - gp.w as f32;
                        let gop = op * if hover == Some(i) { 1.0 } else { 0.72 };
                        dl.push_cleartype_text(
                            menu_tex_key(0x4D4E_5547, i),
                            gx,
                            ty,
                            gp.w as f32,
                            gp.h as f32,
                            [1.0, 1.0, 1.0, gop],
                        );
                    }
                    if *checked {
                        if let Some(c) = check {
                            let cx = (((left + 6.0 + 9.0) * s) - c.w as f32 / 2.0).round();
                            let cy = (((y as f64 + ITEM_H / 2.0) * dpi) - c.h as f64 / 2.0).round() as f32;
                            dl.push_dwrite_gray_text(0x4D4E_5543, cx, cy, c.w as f32, c.h as f32, [1.0, 1.0, 1.0, op]);
                        }
                    }
                }
                y += ITEM_H as f32;
            }
        }
    }
}

/// Render an offscreen GPU popup menu sample to `out_dir/Menu.png` and return its telemetry.
#[allow(dead_code)]
pub fn render_offscreen_sample(out_dir: &std::path::Path) -> Result<gpu_ui::SurfaceTelemetry, String> {
    let _ = std::fs::create_dir_all(out_dir);
    let dpi = 1.5f64;
    let entries = vec![
        Entry::item("New Window").gesture("Ctrl+N"),
        Entry::item("Open…").gesture("Ctrl+O"),
        Entry::Sep,
        Entry::item("Show Battery Percentage").checked(true),
        Entry::item("Dock Settings…"),
    ];
    let (texts, _, cw, pw, ph) = layout(&entries, dpi, true);
    let wpx = (pw * dpi).ceil() as u32;
    let hpx = (ph * dpi).ceil() as u32;
    let mut surf = GpuSurface::new_offscreen("Menu", wpx, hpx).map_err(|e| format!("Menu offscreen init: {e}"))?;

    let mut bd = Pixmap::new(wpx, hpx).ok_or_else(|| "Menu backdrop alloc failed".to_string())?;
    let d = bd.data_mut();
    for py in 0..hpx {
        for px in 0..wpx {
            let o = ((py * wpx + px) * 4) as usize;
            d[o] = ((px * 180 / wpx.max(1)) as u8).saturating_add(40);
            d[o + 1] = ((py * 140 / hpx.max(1)) as u8).saturating_add(50);
            d[o + 2] = 95;
            d[o + 3] = 255;
        }
    }
    surf.upload_backdrop(1, &bd);
    surf.blur_backdrop(18.0 * dpi as f32, false);

    let check = crate::dwrite::rasterize("✓", Font { face: gfx::ui_face(), px: (12.0 * dpi).round() as i32, weight: 500 }, true);
    let syms: Vec<Option<(crate::dwrite::GlyphMask, [f32; 4])>> = vec![None; entries.len()];
    upload_menu_textures(&mut surf, &texts, &syms, check.as_ref());

    let mut dl = GpuDrawList::new();
    build_menu_draw_list(
        &mut dl,
        &entries,
        &texts,
        &syms,
        Some(4),
        Some(((wpx / 2) as i32, (hpx * 3 / 4) as i32)),
        cw,
        wpx,
        hpx,
        dpi,
        check.as_ref(),
        true,
    );
    let bd_xform = [0.0, 0.0, 1.0 / wpx.max(1) as f32, 1.0 / hpx.max(1) as f32];
    let pm = surf.render_offscreen(&mut dl, FrameOpts { bd_xform, ..Default::default() }, wpx, hpx)
        .map_err(|e| format!("Menu offscreen render: {e}"))?;
    let png = out_dir.join("Menu.png");
    if !GpuSurface::write_png(&pm, &png) {
        return Err(format!("Menu write_png failed: {}", png.display()));
    }
    gpu_ui::snapshot_telemetry()
        .into_iter()
        .find(|t| t.name == "Menu")
        .ok_or_else(|| "Menu telemetry missing".to_string())
}

#[cfg(test)]
#[test]
fn menu_offscreen_sample_renders_via_gpu() {
    let dir = std::env::temp_dir().join(format!("macdock_menu_sample_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let tel = render_offscreen_sample(&dir).expect("menu::render_offscreen_sample");
    assert_eq!(tel.name, "Menu");
    assert_eq!(tel.backend, "d3d11_dcomp");
    assert!(tel.frames_presented >= 1);
    assert!(dir.join("Menu.png").is_file());
    let _ = std::fs::remove_dir_all(&dir);
}
