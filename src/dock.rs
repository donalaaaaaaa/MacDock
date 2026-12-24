//! The dock (port of DockWindow.cs): frosted plate, smooth magnification, launch and attention bounces,
//! running dots, unread badges, hover label, Trash, drag to reorder or remove, context menus, auto-hide and
//! an AppBar so maximized windows stop above it. One layered window that tiny-skia paints straight into.

#[path="dock_controls.rs"]
mod controls;
#[path="dock_groups.rs"]
mod groups;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tiny_skia::{
    Color, FillRule, FilterQuality, GradientStop, LinearGradient, Paint, Pattern, PathBuilder, Pixmap, PixmapPaint,
    Point, Rect, SpreadMode, Stroke, Transform,
};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use crate::display::Display;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT};
use windows::Win32::UI::Shell::{SHEmptyRecycleBinW, ABE_BOTTOM, ABE_LEFT, ABE_RIGHT, ABM_NEW, ABM_QUERYPOS, ABM_REMOVE, ABM_SETPOS, APPBARDATA};

use crate::config::DockEdge;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::badges;
use crate::config::{Config, APPS_ITEM};
use crate::gfx::{self, Font, Surface};
use crate::menu::{self, Anchor, Entry};
use crate::shell::{self, eq_ic, AppWindow, Shell};
use crate::{push, taskbar, tile, Ev};

// Bottom plate at 38 DIP: 47 pitch, 61 high, 12 DIP end caps before
// the transparent pixels of each icon. Leave space below for running dots.
const PAD: f64 = 9.0;
const RADIUS: f64 = 26.0;
const PAD_X: f64 = 12.0;
fn slot_gap(edge:DockEdge)->f64 {if edge.vertical(){0.175}else{0.24}}
fn icon_pad(edge:DockEdge)->f64 {if edge.vertical(){PAD}else{13.}}
fn plate_radius(edge:DockEdge)->f64 {if edge.vertical(){RADIUS}else{20.}}
fn thickness(edge:DockEdge,size:f64)->f64 {size+if edge.vertical(){PAD*2.}else{23.}}

#[test]
fn bottom_geometry_at_reference_size(){
    let e=DockEdge::Bottom;
    let b=38.;
    assert_eq!(b+(b*slot_gap(e)).floor(),47.);
    assert_eq!(thickness(e,b),61.);
    assert_eq!(crate::config::icon_cross(e,61.,icon_pad(e),b,0.),10.);
    assert_eq!(plate_radius(e),20.);
}
const CB_APPBAR: u32 = WM_APP + 1;
const TIMER_REFRESH: usize = 1;
const TIMER_DISPLAY: usize = 2;
const TIMER_EDGE: usize = 3;
const TIMER_TOASTS: usize = 4;
const TIMER_BACKDROP: usize = 5;
const TIMER_BACKDROP_RECHECK: usize = 6;
/// slideshows, Spotlight and live wallpapers change the desktop without telling anyone
const TIMER_WALLPAPER: usize = 7;
/// after a wallpaper change: look again while the new one fades in
const TIMER_WALLPAPER_SETTLE: usize = 8;
/// Christmas: a step of the brushed-off snow growing back
const TIMER_SNOW: usize = 9;
const TIMER_MUSIC: usize = 10;
/// changes behind the plate (video, a window dragged) repaint at most this often; hover and magnify stay at full rate
const BACKDROP_FPS: f64 = 20.0;
const ABN_POSCHANGED: usize = 1;
const ABN_FULLSCREENAPP: usize = 2;
const HSHELL_FLASH: usize = 0x8006;
const SPI_SETDESKWALLPAPER: usize = 0x14;
const TRASH: &str = "shell:RecycleBinFolder";
const WM_MOUSELEAVE: u32 = 0x02A3;
const ATTENTION_HOP: f64 = 0.5;
const ATTENTION_CYCLE: f64 = 1.1;
const LAUNCH_PERIOD: f64 = 0.62;
/// seconds the pointer rests on an app with several windows before they fan out
const FAN_DWELL: f64 = 0.4;
/// Files held over a running app's icon this long bring its window up, to drop them into it (#34).
const SPRING_DWELL: f64 = 0.8;
/// how often the bottom edge is looked at while the dock is slid away, in ms
const EDGE_MS: u32 = 60;
/// seconds the pointer has to rest on the bottom edge before the dock comes up over a full-screen app: long
/// enough that reaching for a video's seek bar or a game's bottom row does not bring it up by accident
const FS_DWELL: f64 = 0.25;
/// the most running dots an app gets (one per window up to this)
const MAX_DOTS: usize = 3;
/// centre to centre of two running dots, DIPs
const DOT_STEP: f64 = 6.5;

// ------------------------------------------------------------------ window messages → events
// The window procedure only queues events; the main loop handles them. That keeps re-entrant calls
// (UpdateLayeredWindow, ShowWindow… send messages synchronously) away from the dock's state.

pub enum DockEv {
    Wake,
    Down,
    Up,
    RightUp,
    /// the wheel button was let go: another window of the app under it
    MiddleUp,
    Refresh,
    DisplayChanged,
    DisplaySettled,
    Edge,
    Toasts,
    Wallpaper,
    WallpaperCheck,
    WallpaperSettle,
    Flash(isize),
    AppBar(usize, isize),
    /// something behind the plate changed (true: windows moved; false: a window drew)
    Backdrop(bool),
    BackdropFirst,
    BackdropTick,
    BackdropReady, // the capture worker finished new strips
    /// look again shortly after windows changed: a window opening is still cloaked during its animation
    BackdropRecheck,
    /// files are being dragged over the dock (true) or left / were dropped (false)
    DragFiles(bool),
    /// files dropped at screen px (x, y)
    DropFiles(Vec<String>, i32, i32),
    /// a card of the window fan was clicked: bring this window up
    FanPick(isize),
}

/// What the dock wants done by the app around it.
pub enum Act {
    Quit,
    Fullscreen,
    DockClick { front: HWND, wins: Vec<HWND>, active: bool },
    /// minimize these windows (the genie animates `fg` into its icon first)
    Minimize { fg: HWND, wins: Vec<HWND> },
    /// restore these minimized windows (back to front) and bring `front` forward
    Restore { front: HWND, minimized: Vec<HWND> },
    OpenSettings,
    OpenLaunchpad,
    RecallWeChat(crate::wechat::Session),
}

thread_local! {
    static TRACKING: std::cell::Cell<isize> = const { std::cell::Cell::new(0) };
    static PRIMARY_HWND: std::cell::Cell<isize> = const { std::cell::Cell::new(0) };
    static SHELLHOOK: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

fn fresh_used(layer: &Option<([u32; 6], Pixmap, i32, i32)>, key: &[u32; 6]) -> bool {
    layer.as_ref().is_some_and(|l| glass_matches(&l.0,key))
}

// The sum of overlapping lobes varies by about 0.09 logical px per slot.
// Compare both ends to the actual cached image, never the last request:
// small changes cannot accumulate and backdrop updates still invalidate it.
fn glass_matches(old:&[u32;6], new:&[u32;6])->bool {
    if old[4..]!=new[4..] {return false;}
    (0..2).all(|axis| {
        let start=old[axis] as i32 as i64-new[axis] as i32 as i64;
        let end=start+old[axis+2] as i64-new[axis+2] as i64;
        start.abs()<=3 && end.abs()<=3
    })
}

#[test]
fn glass_reuses_only_subpixel_motion_against_the_original() {
    let key=[(-16i32) as u32,80,16000,976,99,11];
    let mut next=key;
    next[0]+=2;
    next[2]-=4;
    assert!(glass_matches(&key,&next));
    next[5]+=1;
    assert!(!glass_matches(&key,&next));
    next[5]=key[5];
    next[2]-=2;
    assert!(!glass_matches(&key,&next));
    next[0]+=2;
    assert!(!glass_matches(&key,&next));
}

/// Quantize a glass-cache coordinate. `as u32` turns every negative into 0, so a left dock's slide
/// (the plate moves to negative x) reused one layer and the glass stayed while the icons left.
fn glass_key_px(v: f32) -> u32 {
    (v * 16.0).round() as i32 as u32
}


fn ev(h: HWND, e: DockEv) {
    push(Ev::Dock(h, e));
}

fn request_close(owner: HWND, wins: &[AppWindow]) {
    let mut rejected=false;
    for w in wins {
        if w.pid==0 || shell::window_pid(w.hwnd)!=w.pid {continue}
        // Use the system menu close path. Never synthesize global Alt+F4
        // or terminate a process if the target refuses the request.
        if unsafe { PostMessageW(w.hwnd,WM_SYSCOMMAND,WPARAM(SC_CLOSE as usize),LPARAM(0)) }.is_err() {
            rejected=true;
        }
    }
    if rejected {
        let msg=shell::wide(crate::i18n::t("Windows could not deliver the close request. Quit from the app instead."));
        unsafe {MessageBoxW(owner,PCWSTR(msg.as_ptr()),w!("Dock"),MB_OK|MB_ICONWARNING|MB_TOPMOST);}
    }
}

pub fn confirm_exit(owner: HWND) -> bool {
    let q = shell::wide(crate::i18n::t("Quit Dock and restore the Windows taskbar?"));
    unsafe { MessageBoxW(owner, PCWSTR(q.as_ptr()), w!("Dock"), MB_OKCANCEL | MB_ICONQUESTION | MB_TOPMOST | MB_DEFBUTTON2) == IDOK }
}

fn tab_app(exe: &str) -> bool {
    matches!(exe.rsplit(['/', '\\']).next().unwrap_or("").to_ascii_lowercase().as_str(),
        "chrome.exe" | "msedge.exe" | "firefox.exe" | "brave.exe" | "vivaldi.exe" | "opera.exe" |
        "code.exe" | "code - insiders.exe" | "cursor.exe" | "trae.exe" | "trae cn.exe" |
        "windsurf.exe" | "notepad++.exe" | "sublime_text.exe" | "zed.exe")
}

#[test]
fn tab_command_requires_known_executable() {
    assert!(tab_app(r"C:\Program Files\browser\CHROME.EXE"));
    assert!(tab_app("Code.exe"));
    assert!(!tab_app("fakechrome.exe"));
    assert!(!tab_app("explorer.exe"));
}

fn close_tab(h: HWND, pid: u32) {
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_SHIFT, VK_MENU, VK_CONTROL, VK_LWIN, VK_RWIN};
    if pid == 0 || shell::window_pid(h) != pid || unsafe { IsHungAppWindow(h) }.as_bool() { return; }
    shell::activate(h);
    // Never send Ctrl+Shift+W (close the entire window) or type into
    // another application when foreground activation was refused.
    unsafe {
        if [VK_SHIFT, VK_MENU, VK_CONTROL, VK_LWIN, VK_RWIN].iter().any(|k| GetAsyncKeyState(k.0 as i32) < 0) { return; }
        if GetForegroundWindow() == h && shell::window_pid(h) == pid && !IsIconic(h).as_bool() {
            use windows::Win32::UI::Input::KeyboardAndMouse::{SendInput, INPUT, INPUT_0, INPUT_KEYBOARD,
                KEYBDINPUT, KEYEVENTF_KEYUP, VIRTUAL_KEY};
            let stroke = |vk, up| INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 { ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(vk), dwFlags: if up { KEYEVENTF_KEYUP } else { Default::default() },
                    ..Default::default()
                }},
            };
            let key = b'W' as u16;
            let sequence = [stroke(VK_CONTROL.0, false), stroke(key, false), stroke(key, true), stroke(VK_CONTROL.0, true)];
            SendInput(&sequence, std::mem::size_of::<INPUT>() as i32);
        }
    }
}

pub fn confirm_close_all(owner: HWND, app: &str, windows: usize) -> bool {
    let q = crate::i18n::t("Close all {n} windows of {app}?").replace("{n}", &windows.to_string()).replace("{app}", app);
    let q = shell::wide(&q);
    unsafe { MessageBoxW(owner, PCWSTR(q.as_ptr()), w!("Dock"), MB_OKCANCEL | MB_ICONQUESTION | MB_TOPMOST | MB_DEFBUTTON2) == IDOK }
}

/// An app's windows are up above its icon: the picker's previews, or the fan of cards.
fn previews_open() -> bool {
    crate::picker::is_open() || crate::fan::is_open()
}

fn previews_hide() {
    crate::picker::hide();
    crate::fan::hide();
}

/// The pointer is the user's to point with: no button held, not hidden and not confined by the app in front.
fn pointer_free() -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON, VK_MBUTTON, VK_RBUTTON};
    unsafe {
        if [VK_LBUTTON, VK_RBUTTON, VK_MBUTTON].iter().any(|k| GetAsyncKeyState(k.0 as i32) < 0) {
            return false;
        }
        let mut ci = CURSORINFO { cbSize: std::mem::size_of::<CURSORINFO>() as u32, ..Default::default() };
        if GetCursorInfo(&mut ci).is_ok() && (ci.flags.0 & CURSOR_SHOWING.0 == 0 || ci.hCursor.is_invalid()) {
            return false;
        }
        let mut clip = windows::Win32::Foundation::RECT::default();
        if GetClipCursor(&mut clip).is_ok() {
            let (x, y) = (GetSystemMetrics(SM_XVIRTUALSCREEN), GetSystemMetrics(SM_YVIRTUALSCREEN));
            let (w, h) = (GetSystemMetrics(SM_CXVIRTUALSCREEN), GetSystemMetrics(SM_CYVIRTUALSCREEN));
            if clip.left > x || clip.top > y || clip.right < x + w || clip.bottom < y + h {
                return false;
            }
        }
        true
    }
}

fn top_corner(r: windows::Win32::Foundation::RECT, p: POINT) -> Option<bool> {
    if !(r.top..r.top + 3).contains(&p.y) || !(r.left..r.right).contains(&p.x) { return None; }
    if p.x < r.left + 3 { Some(false) } else if p.x >= r.right - 3 { Some(true) } else { None }
}

#[test]
fn corners_respect_screen_boundaries() {
    let r = windows::Win32::Foundation::RECT { left: -1920, top: -200, right: 0, bottom: 880 };
    for (x, side) in [(-1921, None), (-1920, Some(false)), (-100, None), (-1, Some(true)), (0, None)] {
        assert_eq!(top_corner(r, POINT { x, y: -200 }), side);
        assert_eq!(top_corner(r, POINT { x, y: -197 }), None);
    }
}

fn shift_down() -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_SHIFT};
    unsafe { GetAsyncKeyState(VK_SHIFT.0 as i32) < 0 }
}

unsafe extern "system" fn wndproc(h: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        crate::widget_data::WM_WIDGET_DATA => ev(h,DockEv::Wake),
        WM_MOUSEMOVE => {
            if TRACKING.get() != h.0 as isize {
                let mut t = TRACKMOUSEEVENT { cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32, dwFlags: TME_LEAVE, hwndTrack: h, dwHoverTime: 0 };
                let _ = TrackMouseEvent(&mut t);
                TRACKING.set(h.0 as isize);
            }
            ev(h, DockEv::Wake);
        }
        WM_MOUSELEAVE => {
            if TRACKING.get() == h.0 as isize { TRACKING.set(0); }
            ev(h, DockEv::Wake);
        }
        WM_LBUTTONDOWN => ev(h, DockEv::Down),
        WM_LBUTTONUP => ev(h, DockEv::Up),
        WM_RBUTTONUP => ev(h, DockEv::RightUp),
        WM_MBUTTONUP => ev(h, DockEv::MiddleUp),
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        WM_TIMER => match w.0 {
            TIMER_REFRESH => ev(h, DockEv::Refresh),
            TIMER_DISPLAY => ev(h, DockEv::DisplaySettled),
            TIMER_EDGE => ev(h, DockEv::Edge),
            TIMER_TOASTS => ev(h, DockEv::Toasts),
            TIMER_WALLPAPER => ev(h, DockEv::WallpaperCheck),
            TIMER_WALLPAPER_SETTLE => ev(h, DockEv::WallpaperSettle),
            TIMER_SNOW | TIMER_MUSIC => ev(h, DockEv::Wake),
            TIMER_BACKDROP_RECHECK => {
                let _ = KillTimer(h, TIMER_BACKDROP_RECHECK);
                ev(h, DockEv::BackdropRecheck);
            }
            TIMER_BACKDROP => {
                let _ = KillTimer(h, TIMER_BACKDROP);
                ev(h, DockEv::BackdropTick);
            }
            _ => {}
        },
        WM_DISPLAYCHANGE => ev(h, DockEv::DisplayChanged),
        WM_POWERBROADCAST if matches!(w.0, 7 | 18) => {
            ev(h, DockEv::DisplayChanged);
            return LRESULT(1);
        }
        // we size the window ourselves on every frame; don't let Windows apply its suggested rect
        WM_DPICHANGED => {
            ev(h, DockEv::DisplayChanged);
            return LRESULT(0);
        }
        WM_SETTINGCHANGE if w.0 == SPI_SETDESKWALLPAPER => ev(h, DockEv::Wallpaper),
        CB_APPBAR => ev(h, DockEv::AppBar(w.0, l.0)),
        crate::backdrop::WM_BACKDROP if w.0 == 3 => ev(h, DockEv::BackdropFirst),
        crate::backdrop::WM_BACKDROP if w.0 == 2 => ev(h, DockEv::BackdropReady),
        crate::backdrop::WM_BACKDROP => ev(h, DockEv::Backdrop(w.0 == 1)),
        crate::fan::WM_FAN_PICK => ev(h, DockEv::FanPick(w.0 as isize)),
        // the window picker closed a window: look at the windows again now, not at the next refresh
        crate::picker::WM_DOCK_REFRESH => ev(h, DockEv::Refresh),
        // the session is ending and we may not get another chance: put the taskbar back now
        WM_ENDSESSION if w.0 != 0 => {
            taskbar::restore(false);
            crate::genie::restore_system_animation();
        }
        WM_DESTROY => {
            crate::widget_data::dock_listen(h,false);
            crate::snow::dock_rim(h, None, None);
            if PRIMARY_HWND.get() == h.0 as isize { PostQuitMessage(0); }
        }
        // HSHELL_FLASH: an app flashes its taskbar button (FlashWindowEx) asking for attention. It is
        // HSHELL_REDRAW (6, the title changed) plus the high bit, so compare it whole: masked, every title change
        // of a window in the background bounced its icon (a terminal with a spinner in its title: forever).
        m if m != 0 && m == SHELLHOOK.get() => {
            if w.0 == HSHELL_FLASH {
                ev(h, DockEv::Flash(l.0));
            }
        }
        _ => {}
    }
    DefWindowProcW(h, msg, w, l)
}

pub fn create_window() -> HWND {
    unsafe {
        let hinst = GetModuleHandleW(None).unwrap();
        let class = w!("MacDockRs");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: hinst.into(),
            lpszClassName: class,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            ..Default::default()
        };
        RegisterClassW(&wc);
        CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_NOACTIVATE,
            class, w!("Dock"), WS_POPUP, 0, 0, 1, 1, HWND::default(), HMENU::default(), hinst, None,
        )
        .unwrap()
    }
}

// ------------------------------------------------------------------ dock items

// One reusable sample per item. Keep the same area filter across the entire
// hover wave, including fractional translations when size returns to 1x.
struct IconSample {
    source: std::rc::Weak<Pixmap>,
    key: (i32,i32,i32),
    pixels: Pixmap,
}

impl IconSample {
    fn draw(cache:&mut Option<Self>, dst:&mut tiny_skia::PixmapMut, src:&Rc<Pixmap>,
            x:f32, y:f32, size:f32)->bool {
        let n=src.width();
        if n!=src.height() || n>192 || size<4. || size>n as f32+0.01 {return false;}
        // Quantize only the cache key; the sampled footprint is subpixel.
        let (qx,qy)=((x*64.).round() as i32,(y*64.).round() as i32);
        let key=(qx.rem_euclid(64),qy.rem_euclid(64),(size.min(n as f32)*64.).round() as i32);
        // Allocate for the actual output footprint, with spare room for fractional edges.
        // Grow in buckets during hover and keep the source image at its native resolution.
        let needed=(key.2 as u32).div_ceil(64)+1;
        let side=needed.next_multiple_of(16).min(n+1);
        if cache.as_ref().is_none_or(|c| c.pixels.width()<needed) {
            let Some(pixels)=Pixmap::new(side,side) else {return false};
            *cache=Some(Self{source:std::rc::Weak::new(),key,pixels});
        }
        let Some(c)=cache.as_mut() else {return false};
        if c.source.as_ptr()!=Rc::as_ptr(src) || c.key!=key {
            gfx::sample_icon(src,&mut c.pixels,key.0 as f32/64.,key.1 as f32/64.,key.2 as f32/64.);
            c.key=key;
            c.source=Rc::downgrade(src);
        }
        gfx::blit_over(dst,&c.pixels,qx.div_euclid(64),qy.div_euclid(64));
        true
    }
}

struct Item {
    key: String,
    name: String,
    launch: Option<String>,
    aumid: Option<String>,
    profile_directory: Option<String>,
    exe: Option<String>,
    trash: bool,
    stack: bool,       // the Downloads stack
    batteries: bool,   // the wireless batteries tile (wireless.rs)
    /// a pinned folder (Documents): a click opens it in Explorer; it has no windows of its own
    folder: bool,
    /// width in icon widths: 1 for an icon, more for a dock widget (which does not magnify)
    wide: f64,
    sep_before: bool,  // a divider goes before this item
    icon: Option<Rc<Pixmap>>,
    reflection: Option<([u8; 3], usize)>,
    sample: Option<IconSample>,
    wins: Vec<AppWindow>,
    /// the app's windows in the order they turned up, which stays put (wins is by z-order and reshuffles with
    /// every focus change): what a click steps through and the order the picker shows them in
    ring: Vec<isize>,
    // animation state, DIPs
    scale: f64,
    scale_velocity: f64,
    presence_velocity: f64,
    shift_velocity: f64,
    displaced: bool,
    slot_x: f64,
    presence: f64,
    leaving: bool,
    x: f64,
    size: f64,
    bounce_t: f64,
    launching: bool,
    launch_started: Instant,
    wins_at_launch: usize,
    attention: bool,
    attention_bounce: bool,
    attention_started: Instant,
    /// the last flash of this app's request; a flash soon after its bounces ended is the same request
    attention_last: Option<Instant>,
    dot: f64,
    /// how many running dots are drawn, eased towards the window count (1.0 ..= MAX_DOTS)
    dots: f64,
    /// the running dot is drawn dark: the glass right under it is light
    dot_dark: bool,
    badge: u32,
    badge_text: Option<(u32, Pixmap)>,
}

impl Item {
    fn new(key: String, name: String, icon: Option<Rc<Pixmap>>, presence: f64) -> Item {
        Item {
            key, name, launch: None, aumid: None, profile_directory: None, exe: None, trash: false, stack: false, batteries: false, folder: false, wide: 1.0, sep_before: false, icon, reflection: None, sample:None, wins: Vec::new(), ring: Vec::new(),
            scale: 1.0, scale_velocity: 0., presence_velocity: 0., shift_velocity: 0., displaced: false, slot_x: 0., presence, leaving: false, x: 0.0, size: 0.0, bounce_t: 0.0,
            launching: false, launch_started: Instant::now(), wins_at_launch: 0,
            attention: false, attention_bounce: false, attention_started: Instant::now(), attention_last: None,
            dot: 0.0, dots: 1.0, dot_dark: false, badge: 0, badge_text: None,
        }
    }

    /// A real app (not the Trash, a stack, the batteries tile or the Apps item).
    fn is_app(&self) -> bool {
        !self.trash && !self.stack && !self.batteries && self.launch.as_deref() != Some(APPS_ITEM)
    }

    fn running(&self) -> bool {
        !self.wins.is_empty()
    }

    fn pinned(&self) -> bool {
        self.key.starts_with("pin:")
    }

    fn match_score(&self, w: &AppWindow) -> Option<u8> {
        let same_exe = self.exe.as_deref().zip(w.exe.as_deref())
            .is_some_and(|(a, b)| eq_ic(a, b) || launcher_of(a, b));
        if let Some(profile) = &self.profile_directory {
            if !same_exe { return None; }
            if let Some(actual) = &w.profile_directory {
                return eq_ic(profile, actual).then_some(4);
            }
            // Chromium also uses normalized profile directory names in window AppIDs.
            if let Some((_, suffix)) = w.window_aumid.as_deref().and_then(|s| s.rsplit_once('.')) {
                if eq_ic(&profile.replace(' ', ""), suffix) { return Some(4); }
            }
        }
        if let Some(pin) = &self.aumid {
            if w.window_aumid.as_deref().is_some_and(|id| eq_ic(pin, id)) { return Some(3); }
            if w.window_aumid.is_none() && w.aumid.as_deref().is_some_and(|id| eq_ic(pin, id)) { return Some(2); }
        }
        if self.profile_directory.is_some() && (w.window_aumid.is_some() || w.profile_directory.is_some()) { return None; }
        if same_exe { return Some(1); }
        None
    }

}

/// The Apps icon, drawn: nine coloured squares on a light tile, the way macOS 26 draws it. A full square at
/// 256 px, which `tile::make` shapes and shadows like every other icon.
fn apps_icon() -> Option<Pixmap> {
    let n = 256.0;
    let mut pm = Pixmap::new(256, 256)?;
    let mut bg = Paint::default();
    bg.shader = LinearGradient::new(
        Point::from_xy(0.0, 0.0),
        Point::from_xy(0.0, n),
        vec![GradientStop::new(0.0, Color::from_rgba8(0xFD, 0xFD, 0xFE, 255)), GradientStop::new(1.0, Color::from_rgba8(0xD6, 0xDA, 0xE2, 255))],
        SpreadMode::Pad,
        Transform::identity(),
    )?;
    pm.fill_rect(Rect::from_xywh(0.0, 0.0, n, n)?, &bg, Transform::identity(), None);
    const COLOURS: [(u8, u8, u8); 9] = [
        (0xFF, 0x45, 0x3A), (0xFF, 0x9F, 0x0A), (0xFF, 0xD6, 0x0A),
        (0x30, 0xD1, 0x58), (0x40, 0xC8, 0xE0), (0x0A, 0x84, 0xFF),
        (0x5E, 0x5C, 0xE6), (0xBF, 0x5A, 0xF2), (0xFF, 0x37, 0x5F),
    ];
    let (size, gap) = (50.0, 17.0);
    let start = (n - (3.0 * size + 2.0 * gap)) / 2.0;
    for (k, &(r, g, b)) in COLOURS.iter().enumerate() {
        let (x, y) = (start + (k % 3) as f32 * (size + gap), start + (k / 3) as f32 * (size + gap));
        let Some(path) = gfx::rrect(x, y, size, size, 14.0) else { continue };
        let mut p = Paint::default();
        p.anti_alias = true;
        // a little lighter at the top, like a lit glass chip (pixels are BGRA here, as Windows hands icons over)
        let lift = |c: u8| c.saturating_add(((255 - c) as f32 * 0.22) as u8);
        p.shader = LinearGradient::new(
            Point::from_xy(0.0, y),
            Point::from_xy(0.0, y + size),
            vec![GradientStop::new(0.0, Color::from_rgba8(lift(b), lift(g), lift(r), 255)), GradientStop::new(1.0, Color::from_rgba8(b, g, r, 255))],
            SpreadMode::Pad,
            Transform::identity(),
        )?;
        pm.fill_path(&path, &p, FillRule::Winding, Transform::identity(), None);
    }
    Some(pm)
}

/// Fallback monogram squircle for an existing app whose shell icon could not be decoded.
fn fallback_icon(name: &str, px: u32) -> Option<Pixmap> {
    let n = 128.0f32;
    let mut pm = Pixmap::new(128, 128)?;
    let mut bg = Paint::default();
    bg.shader = LinearGradient::new(
        Point::from_xy(0.0, 0.0),
        Point::from_xy(0.0, n),
        vec![
            GradientStop::new(0.0, Color::from_rgba8(0x9A, 0x8A, 0x7A, 255)),
            GradientStop::new(1.0, Color::from_rgba8(0x5E, 0x52, 0x48, 255)),
        ],
        SpreadMode::Pad,
        Transform::identity(),
    )?;
    pm.fill_rect(Rect::from_xywh(0.0, 0.0, n, n)?, &bg, Transform::identity(), None);
    let ch: String = name.trim().chars().find(|c| c.is_alphanumeric()).unwrap_or('?').to_uppercase().collect();
    if let Some(glyph) = gfx::text_ex(&ch, Font { face: gfx::ui_face(), px: 62, weight: 600 }, (255, 255, 255)) {
        let tx = ((128 - glyph.width() as i32) / 2).max(0);
        let ty = ((128 - glyph.height() as i32) / 2).max(0);
        pm.draw_pixmap(tx, ty, glyph.as_ref(), &PixmapPaint::default(), Transform::identity(), None);
    }
    tile::make(&pm, px)
}

/// Squirrel apps are pinned through …\App\Update.exe while their windows belong to …\App\app-1.2.3\App.exe:
/// the launcher's folder owns everything below it (same rule as DockItem.LauncherOf).
fn best_pinned_match(items: &[Item], w: &AppWindow) -> Option<usize> {
    let (mut high, mut owner) = (0, None);
    for (i, it) in items.iter().enumerate().filter(|(_, it)| it.pinned()) {
        if let Some(score) = it.match_score(w) {
            if score > high { high = score; owner = Some(i); }
            else if score == high { owner = None; }
        }
    }
    owner
}

pub(crate) fn running_identity(w: &AppWindow) -> String {
    if let Some(profile) = &w.profile_directory {
        let app = w.aumid.as_deref().or(w.exe.as_deref()).unwrap_or("unknown");
        return format!("{}#profile:{}", app, profile).to_lowercase();
    }
    w.aumid.clone().or(w.exe.clone()).unwrap_or_else(|| w.pid.to_string()).to_lowercase()
}

fn launcher_of(pinned: &str, running: &str) -> bool {
    let p = std::path::Path::new(pinned);
    let (Some(dir), Some(file)) = (p.parent(), p.file_name()) else { return false };
    let prefix = format!("{}\\", dir.to_string_lossy());
    if running.len() <= prefix.len() || !running.is_char_boundary(prefix.len()) || !eq_ic(&running[..prefix.len()], &prefix) {
        return false;
    }
    let file = file.to_string_lossy();
    let run_file = std::path::Path::new(running).file_name().map(|f| f.to_string_lossy().into_owned()).unwrap_or_default();
    eq_ic(&file, "Update.exe") || eq_ic(&file, &run_file)
}

/// The window a click goes to from `cur`: the next one in the ring that is still there, round and round.
/// None when `cur` is not in the ring or no other window is left.
fn next_in_ring(ring: &[isize], cur: isize, alive: impl Fn(isize) -> bool) -> Option<isize> {
    let at = ring.iter().position(|&h| h == cur)?;
    (1..ring.len()).map(|k| ring[(at + k) % ring.len()]).find(|&h| alive(h))
}

/// Keep `ring` to the windows that are still there, in the order it has them, with new ones at the end.
fn update_ring(ring: &mut Vec<isize>, now: &[isize]) {
    ring.retain(|h| now.contains(h));
    for h in now {
        if !ring.contains(h) {
            ring.push(*h);
        }
    }
}

// Compact bell with zero slope and curvature at the cutoff. Keep the radius
// in slot widths, so changing icon spacing doesn't remove a neighbour.
// Exact critically damped response to a pointer moving linearly between
// samples. One moving center keeps the wave coherent even on uneven frames.
fn track_center(x:f64, velocity:&mut f64, prev:f64, goal:f64, dt:f64, omega:f64)->f64 {
    if dt<=0.00001 {return x;}
    let decay=(-omega*dt).exp();
    if prev==goal {return glide(x,goal,velocity,(dt,omega,decay));}
    let speed=(goal-prev)/dt;
    let lag=2.*speed/omega;
    let offset=x-prev+lag;
    let joint=*velocity-speed+omega*offset;
    *velocity=speed+(*velocity-speed-omega*joint*dt)*decay;
    goal-lag+(offset+joint*dt)*decay
}

#[test]
fn shared_wave_keeps_speed_on_uneven_frames() {
    for speed in [-1600.,-480.,480.,960.,1600.] {
        let (mut v,mut x,mut p)=(0.,0.,0.);
        for i in 0..120 {
            let dt=if i%2==0 {0.006} else {0.021};
            let next=p+speed*dt;
            let y=track_center(x,&mut v,p,next,dt,86.);
            if i>20 {assert!(((y-x)/dt-speed).abs()<0.01);}
            p=next;
            x=y;
        }
        for _ in 0..40 {x=track_center(x,&mut v,p,p,0.01,86.);}
        assert_eq!(x,p);
    }
}

fn wave(d: f64, radius: f64) -> f64 {
    let q = (d / radius).clamp(-1., 1.);
    if q.abs()>=1. {return 0.;}
    (q*std::f64::consts::FRAC_PI_2).cos().powi(4)
}

// Subdivide only moving frames. Sample the same physical pointer path
// across refresh rates; render and hit-test once at the final position.
fn follow_wave(value:f64,speed:&mut f64,d:f64,delta:f64,r:f64,zoom:f64,
               steps:usize,step:(f64,f64,f64))->f64 {
    let mut scale=value;
    let segment=delta/steps as f64;
    for i in (0..steps).rev() {
        let mid=d+segment*(i as f64+0.5);
        let weight=if segment.abs()>r*0.14 {
            swept_wave(mid-segment*0.5,segment,r)
        } else {wave(mid,r)};
        scale=glide(scale,1.+zoom*weight,speed,step);
    }
    scale
}

#[test]
fn moving_wave_tracks_refresh_rate() {
    let sample=|hz:usize| {
        let mut x=1.;
        let mut v=0.;
        let n=240usize.div_ceil(hz);
        let dt=1./(hz*n) as f64;
        let step=(dt,61.,(-61.*dt).exp());
        for i in 1..=hz/2 {
            let delta=480./hz as f64;
            x=follow_wave(x,&mut v,240.-delta*i as f64,delta,148.,0.54,n,step);
        }
        x
    };
    for hz in [30,60,120,144,240] {
        assert!((sample(hz)-sample(240)).abs()<0.002);
    }
}

// Integrate the cursor path for a fast swipe, weighted toward the current position.
fn swept_wave(d: f64, delta: f64, r: f64) -> f64 {
    let tip = wave(d,r);
    if delta == 0. { return tip; }
    // Ease into path integration so a slow approach cannot jump at the threshold.
    let blend = (delta.abs()/(0.16*r)).min(1.);
    let path = (5.*tip + 3.*wave(d+delta*0.25,r) + 5.*wave(d+delta*0.5,r)
        + 2.*wave(d+delta*0.75,r) + wave(d+delta,r))/16.;
    tip + (path-tip)*blend*blend*(3.-2.*blend)
}

#[test]
fn fast_swipes_cross_intermediate_slots() {
    let a=swept_wave(38.,4.999,100.);
    let b=swept_wave(38.,5.001,100.);
    assert!((a-b).abs()<0.0001);
    assert!(swept_wave(120.,-240.,100.)>0.3);
    assert_eq!(swept_wave(120.,-240.,100.),swept_wave(-120.,240.,100.));
    assert_eq!(swept_wave(0.,0.,100.),1.);
}

#[test]
fn wave_tapers_symmetrically() {
    assert_eq!(wave(0., 3.), 1.);
    assert_eq!(wave(3.01, 3.), 0.);
    for i in 1..=300 {
        let x = i as f64 / 100.;
        assert_eq!(wave(x, 3.), wave(-x, 3.));
        assert!(wave(x, 3.) < wave(x-0.01, 3.));
    }
}

fn focus_offset(distance: f64, size: f64, pitch: f64, scale: f64, presence: f64) -> f64 {
    // Share expansion across the gap too. Compensate the small residual
    // ripple of the three-pitch cosine wave without moving either slot boundary.
    let t=(distance/pitch.max(1.)).clamp(-0.5,0.5);
    let balance=t*(1.-0.096*(1.-4.*t*t));
    (scale-1.)*presence*size*balance
}

#[test]
fn wave_preserves_total_expansion_and_peak() {
    for j in 0..100 {
        let p=j as f64/100.;
        let expanded:f64=(-3..=4).map(|i|wave(i as f64-p,3.)).sum();
        assert!((expanded-2.25).abs()<1e-9);
    }
    assert_eq!(wave(0.,3.),1.);
    assert!(wave(2.,3.)<0.07);
}

#[test]
fn slow_sweep_keeps_the_plate_stationary_between_regular_slots() {
    for b in [24.0_f64,38.,48.,64.] {
        let pitch=b+(b*0.24).floor();
        for j in 0..=256 {
            let p=pitch*j as f64/256.;
            let correction:f64=(-4..=5).map(|i|{
                let d=i as f64*pitch-p;
                focus_offset(d,b,pitch,1.+0.55*wave(d,3.*pitch),1.)
            }).sum();
            assert!(correction.abs()<0.03, "shift={correction} at {p}");
        }
    }
}

#[test]
fn focus_tracks_centres_at_the_edges_and_middle() {
    for n in [1, 2, 5, 20] {
        for focus in 0..n {
            let (mut before, mut total, mut correction) = (0., 0., 0.);
            for i in 0..n {
                let d = f64::from(i - focus) * 50.;
                let scale = 1.0 + 0.5 * wave(d, 150.);
                let extra = 44. * (scale - 1.);
                correction += focus_offset(d, 44., 50., scale, 1.);
                total += extra;
                if i < focus { before += extra; }
                if i == focus { before += extra / 2.; }
            }
            assert!((before - total / 2. + correction).abs() < 1e-8);
        }
    }
}

type IconKey = (String, Option<String>, Option<String>, u32, bool);

#[derive(Default)]
struct IconCache {
    entries: HashMap<IconKey, (Rc<Pixmap>, u64)>,
    bytes: usize,
    tick: u64,
}

thread_local! { static DONE: std::cell::RefCell<IconCache> = Default::default(); }
pub(crate) fn release_unused_icons(){
    DONE.with(|cache|{
        let mut cache=cache.borrow_mut();
        cache.entries.retain(|_,(icon,_)|Rc::strong_count(icon)>1);
        cache.bytes=cache.entries.values().map(|(image,_)|image.data().len()).sum();
    });
}
impl IconCache {
    const LIMIT: usize = 12 * 1024 * 1024;
    fn fetch(&mut self, key: &IconKey) -> Option<Rc<Pixmap>> {
        let (image, at) = self.entries.get_mut(key)?;
        self.tick += 1;
        *at = self.tick;
        Some(image.clone())
    }

    fn put(&mut self, key: IconKey, image: Rc<Pixmap>) {
        let size = image.data().len();
        if size > Self::LIMIT { return; }
        if let Some((old, _)) = self.entries.remove(&key) { self.bytes -= old.data().len(); }
        while self.bytes + size > Self::LIMIT || self.entries.len() >= 256 {
            let Some(k) = self.entries.iter().min_by_key(|(_, v)| v.1).map(|(k, _)| k.clone()) else { break };
            if let Some((old, _)) = self.entries.remove(&k) { self.bytes -= old.data().len(); }
        }
        self.tick += 1;
        self.entries.insert(key, (image, self.tick));
        self.bytes += size;
    }
}

#[test]
fn icon_churn_keeps_hot_entries_and_bounds_memory() {
    let mut cache = IconCache::default();
    let key = |i: usize| (i.to_string(), None, None, 128, true);
    let image = Rc::new(Pixmap::new(128, 128).unwrap());
    cache.put(key(0), image.clone());
    for i in 1..5000 {
        assert!(cache.fetch(&key(0)).is_some());
        cache.put(key(i), image.clone());
        assert!(cache.bytes <= IconCache::LIMIT);
    }
    assert!(cache.fetch(&key(1)).is_none());
    assert_eq!(cache.bytes, cache.entries.len() * image.data().len());
}

use crate::gfx::glide;

// Exact underdamped step, around 1.5% overshoot even on slow displays.
fn spring_slot(x: f64, goal: f64, velocity: &mut f64, dt: f64) -> f64 {
    let (s,c) = (dt * 26.).sin_cos();
    let decay = (-34. * dt).exp();
    let a = x - goal;
    let b = (*velocity + 34. * a) / 26.;
    let offset = decay * (a*c + b*s);
    *velocity = decay * 26. * (b*c - a*s) - 34. * offset;
    if offset.abs() < 0.025 && velocity.abs() < 1. {
        *velocity = 0.;
        goal
    } else { goal + offset }
}

#[test]
fn reorder_settles_at_all_rates() {
    for hz in [30, 60, 120, 165] {
        let (mut x, mut v) = (0., 0.);
        for _ in 0..hz {
            x = spring_slot(x, 50., &mut v, 1./hz as f64);
            assert!((0.0..51.).contains(&x));
        }
        assert_eq!((x,v), (50.,0.));
    }
}

fn launch_height(t: f64) -> f64 {
    let u = (t % LAUNCH_PERIOD) / LAUNCH_PERIOD;
    let amplitude = 0.28 + 0.27 * 0.52_f64.powi((t/LAUNCH_PERIOD) as i32);
    // A quick push off, longer descent and soft contact before the next bounce.
    // Short contact pause: velocity dies away before the next push.
    let u = (u/0.95).min(1.);
    let phase=u+0.29*u*(1.-u);
    amplitude * (4.*phase*(1.-phase)).max(0.).powf(1.26)
}

#[test]
fn hover_reverses_and_settles_at_different_refresh_rates() {
    for hz in [30.,60.,120.,144.] {
        let dt: f64 = 1./hz;
        let step = (dt, 58., (-58.*dt).exp());
        let mut v = 0.;
        let mut x = glide(1., 1.5, &mut v, step);
        assert!(x > 1. && v > 0.);
        for _ in 0..hz as usize {
            x = glide(x, 1., &mut v, step);
            assert!((1.0..=1.5).contains(&x));
        }
        assert_eq!((x,v), (1.,0.));
        assert_eq!(glide(1., 1.5, &mut v, (dt,58.,0.)), 1.5);
    }
    assert_eq!(launch_height(LAUNCH_PERIOD),0.);
    assert!(launch_height(LAUNCH_PERIOD*0.5)>launch_height(LAUNCH_PERIOD*1.5));
}

pub fn approach(v: f64, target: f64, k: f64) -> f64 {
    let v = v + (target - v) * k;
    if (target - v).abs() < 0.002 { target } else { v }
}

/// Primary screen size in DIPs and its scale. Read fresh each time: monitors come and go.
pub fn primary_screen() -> (f64, f64, f64) {
    Display::primary().dimensions()
}

fn now_secs(t: Instant, base: Instant) -> f64 {
    t.saturating_duration_since(base).as_secs_f64()
}

// ------------------------------------------------------------------ the dock

pub struct Dock {
    pub hwnd: HWND,
    pub cfg: Config,
    pub display: Display,
    profile:Profile,
    library_launch:Option<(String,Instant)>,
    pub config_dirty: bool,
    shell: Shell,
    pub dpi: f64,
    screen_w: f64,
    screen_h: f64,
    fit_b: f64,
    win_w: f64,
    win_h: f64,
    items: Vec<Item>,
    icons: HashMap<String, (String, Option<Rc<Pixmap>>)>, // name + icon per item key, kept across app restarts
    surface: Option<Surface>,
    drawn: Vec<u64>, // everything the last rendered frame depended on; same again = skip the frame
    frost: Option<Pixmap>,
    glass: Option<Pixmap>, // just the wallpaper band behind this edge
    glass_map: (f32,f32,f32,f32),
    system_dark: bool,
    wall_settle: u8, // looks left while a new wallpaper fades in
    wall_sig: (u64, u8), // gfx::wallpaper_sig at the last desktop render, and quiet checks since then
    backdrop: Option<crate::backdrop::Backdrop>, // live captures of the windows behind the plate
    backdrop_gen: u64,
    bd_due: (bool, bool), // backdrop events waiting for the next allowed repaint: (frames, layout)
    bd_last: f64,
    bd_timer: bool,
    wall_strip: Option<(windows::Win32::Foundation::RECT, usize, Pixmap)>, // the wallpaper under the plate, scaled once
    over: Option<Pixmap>, // icons, rim, labels: everything drawn over the glass
    shadow_layer: Option<([u32; 4], Pixmap, i32, i32)>, // cached 6-ring outer drop shadow for current plate dimensions
    glass_layer: Option<([u32; 6], Pixmap, i32, i32)>, // the finished glass, kept while the plate and what is behind stay put
    behind: Option<(windows::Win32::Foundation::RECT, u64, usize, Pixmap)>, // the composed backdrop, kept while nothing behind changes
    frame_key_buf: Vec<u64>, // scratch key reused across frames to avoid per-frame Vec allocations
    missing_pins: std::collections::HashSet<String>, // cached unavailable pinned keys hidden from layout
    label: Option<(String, Pixmap)>,
    label_alpha: f64,
    menu_up: bool, // a dock menu is open: no hover label over it
    drag_files: bool, // files are dragged over the dock: publish drop zones
    label_at: (f64, f64, f64, f64),
    label_vel: (f64, f64),
    hovered: Option<usize>,
    plate_left: f64,
    focus_shift: f64,
    focus_velocity: f64,
    sweep_from: Option<f64>,
    tracking_time: f64,
    label_hold: f64,
    glint: Option<f64>,
    glint_velocity:f64,
    glint_power:f64,
    corner: Option<(bool, Instant, bool)>,
    plate_w: f64,
    seps: Vec<f64>,
    groups: groups::Groups,
    running_now: HashMap<String, serde_json::Value>, // unpinned apps running at the last refresh
    clock: Instant,
    last_t: f64,
    last_paint: Instant,
    pub awake: bool,
    /// the window is off screen and nothing is drawn: a full-screen app is in front and the dock is not peeking
    hidden: bool,
    /// a full-screen app is in front on this screen: the dock stays away, and (FullscreenReveal) comes up over
    /// it while the pointer rests on the bottom edge
    fullscreen: bool,
    /// since when the pointer has been resting on the bottom edge under a full-screen app
    fs_edge_since: Option<Instant>,
    sig_hash: u64,
    refreshes: u32,
    appbar: bool,
    reserved: Option<windows::Win32::Foundation::RECT>,
    // auto-hide
    hide: f64,
    hide_velocity: f64,
    peek_until: Instant,
    last_near: Instant,
    last_cross: Option<f64>,
    // press / drag
    control_press: Option<controls::Button>,
    control_hover: Option<controls::Button>,
    panels:controls::Panels,
    pressed: Option<String>,
    press_pt: (f64, f64),
    dragging: bool,
    drag_out: bool,
    drag_x: f64,
    // the last foreground window that isn't ours
    pub last_app: HWND,
    // badges
    seen: Option<badges::Seen>,
    /// icon size / magnification / tiles changed while a slider was dragged: cut the icons again on release
    look_pending: bool,
    toasts: Arc<Vec<(String, i64)>>,
    /// the item the pointer rests on, since when, and whether its window fan was opened this time
    fan_hover: Option<(String, Instant, bool)>,
    /// files dragged over a running app's icon: which app, since when, and whether its window came up already
    spring: Option<(String, Instant, bool)>,
    /// Christmas: the snow lying on the plate, brushed off by the pointer
    snow: crate::dock_snow::Pile,
    /// the device list generation, icon px, and whether the tile was the side-dock square
    batt_drawn: (u64, u32, bool),
    /// The Trash and Downloads tiles as the shell worker last resolved them (see shell_tiles), and its generation.
    tiles_seen: u64,
    dl_dir: Option<String>,
    dl_icon: Option<Rc<Pixmap>>,
    trash_icon: Option<Rc<Pixmap>>,
}


// Only presentation overrides are local. Pinned apps and global settings still sync.
#[derive(Default,Clone,Copy,PartialEq,Debug)]
struct Profile {
    size:Option<f64>, zoom:Option<f64>, inset:Option<f64>, local:bool,
}
impl Profile {
    fn key(display:Display)->Option<String>{
        use windows::Win32::Graphics::Gdi::*;
        unsafe {
            let mut info=MONITORINFOEXW::default();
            info.monitorInfo.cbSize=std::mem::size_of_val(&info) as u32;
            if !GetMonitorInfoW(display.id,&mut info.monitorInfo).as_bool(){return None;}
            let mut dev=DISPLAY_DEVICEW::default();
            dev.cb=std::mem::size_of_val(&dev) as u32;
            let string=|v:&[u16]|String::from_utf16_lossy(&v[..v.iter().position(|x|*x==0).unwrap_or(v.len())]);
            if EnumDisplayDevicesW(windows::core::PCWSTR(info.szDevice.as_ptr()),0,&mut dev,1).as_bool() && dev.DeviceID[0]!=0 {
                return Some(string(&dev.DeviceID));
            }
            Some(string(&info.szDevice))
        }
    }
    fn path()->std::path::PathBuf {std::path::PathBuf::from(crate::config::dir()).join("display-profiles.json")}
    fn read()->Option<serde_json::Map<String,serde_json::Value>>{
        match std::fs::read(Self::path()){
            Ok(bytes)=>serde_json::from_slice(&bytes).ok(),
            Err(e) if e.kind()==std::io::ErrorKind::NotFound=>Some(Default::default()),
            _=>None,
        }
    }
    fn load(d:Display)->Self{
        let Some(k)=Self::key(d) else{return Self::default()};
        let Some(map)=Self::read() else{return Self::default()};
        let Some(v)=map.get(&k) else{return Self::default()};
        Self{size:None, zoom:None, inset:None,
             local:v["local"].as_bool().unwrap_or(false)}
    }
    fn save(self,d:Display)->bool{
        let (Some(k),Some(mut map))=(Self::key(d),Self::read()) else{return false};
        if self==Self::default(){map.remove(&k);}else{
            map.insert(k,serde_json::json!({"local":self.local}));
        }
        let path=Self::path();
        if std::fs::create_dir_all(crate::config::dir()).is_err(){return false;}
        let tmp=path.with_extension("tmp");
        let Ok(bytes)=serde_json::to_vec_pretty(&map) else{return false};
        std::fs::write(&tmp,bytes).and_then(|_|std::fs::rename(tmp,path)).is_ok()
    }
}
#[test]
#[ignore]
fn profile_pair_live(){
    let a=Display::primary();let b=crate::display::secondary()[0];
    assert_ne!(Profile::key(a),Profile::key(b));
    let before=Profile::load(a);
    let saved=Profile::load(b);
    let p=Profile{local:true,..Default::default()};
    assert!(p.save(b));assert_eq!(Profile::load(b),p);assert_eq!(Profile::load(a),before);
    assert!(saved.save(b));
}

impl Dock {
    fn toggle_local_windows(&mut self){
        let mut next=self.profile;
        next.local=!next.local;
        if next.save(self.display){
            self.profile=next;
            self.refresh(true);
            self.apply_display();
        }else{
            unsafe{MessageBoxW(self.hwnd,w!("显示器配置无法保存，已保留原设置。"),w!("程序坞"),MB_OK);}
        }
    }
}

impl Dock {
    fn b(&self) -> f64 {
        self.profile.size.unwrap_or(self.cfg.icon_size).min(self.fit_b)
    }
    /// Distance from the plate to the bottom of the screen (Settings: Distance from the screen edge). The window,
    /// the AppBar strip and everything drawn on the plate are placed from it, so they all move together.
    fn bottom_gap(&self) -> f64 {
        self.profile.inset.unwrap_or(self.cfg.dock_gap)
    }

    /// The batteries tile follows the edge: a wide chip on the bottom, one square on the sides.
    fn repaint_batteries(&mut self) {
        let Some(i) = self.items.iter().position(|it| it.batteries) else { return };
        let (devs, gen) = crate::wireless::devices();
        if devs.is_empty() {
            return;
        }
        let px = self.icon_px();
        let square = self.edge().vertical();
        self.items[i].wide = if square { 1.0 } else { crate::wireless::card_wide(&devs) };
        self.items[i].icon = if square { crate::wireless::square(px, &devs) } else { crate::wireless::card(px, &devs) }.map(Rc::new);
        self.items[i].name = crate::wireless::label(&devs);
        self.batt_drawn = (gen, px, square);
    }

    /// The dock created for the primary monitor. It keeps the taskbar hidden and records recent apps
    /// even after a side position moves its window onto another screen.
    fn main_dock(&self) -> bool {
        PRIMARY_HWND.get() == self.hwnd.0 as isize
    }

    fn edge(&self) -> DockEdge {
        DockEdge::parse(&self.cfg.dock_position)
    }

    pub fn pour(&self) -> crate::genie::Pour {
        match self.edge() {
            DockEdge::Left => crate::genie::Pour::Left,
            DockEdge::Right => crate::genie::Pour::Right,
            DockEdge::Bottom => crate::genie::Pour::Down,
        }
    }

    /// Screen length the icons are stacked along, in DIPs. A side dock on the primary monitor
    /// leaves the menu bar's strip clear.
    fn along_limit(&self) -> f64 {
        if self.edge().vertical() {
            let inset = if self.display.primary && self.cfg.menu_bar { 30.0 } else { 0.0 };
            (self.screen_h - inset).max(1.0)
        } else {
            self.screen_w
        }
    }

    fn along(&self, mx: f64, my: f64) -> f64 {
        if self.edge().vertical() { my } else { mx }
    }

    /// How far the plate has slid off its edge, in window DIPs (x, y).
    fn slide_offset(&self) -> (f64, f64) {
        let s = self.slide();
        match self.edge() {
            DockEdge::Bottom => (0.0, s),
            DockEdge::Left => (-s, 0.0),
            DockEdge::Right => (s, 0.0),
        }
    }

    /// The plate in window DIPs: x, y, width, height. `plate_left` / `plate_w` run along the edge.
    fn plate_box(&self) -> (f64, f64, f64, f64) {
        let g = self.bottom_gap();
        let thick = self.plate_h();
        match self.edge() {
            DockEdge::Bottom => (self.plate_left, self.win_h - g - thick, self.plate_w, thick),
            DockEdge::Left => (g, self.plate_left, thick, self.plate_w),
            DockEdge::Right => (self.win_w - g - thick, self.plate_left, thick, self.plate_w),
        }
    }

    /// Icon top-left in window DIPs. `along` is the icon's position along the edge.
    fn icon_xy(&self, along: f64, size: f64, bounce: f64) -> (f64, f64) {
        let (px, py, pw, ph) = self.plate_box();
        let cross = crate::config::icon_cross(self.edge(), match self.edge() {
            DockEdge::Bottom => py + ph,
            DockEdge::Left => px,
            DockEdge::Right => px + pw,
        }, icon_pad(self.edge()), size, bounce);
        match self.edge() {
            DockEdge::Bottom => (along, cross),
            DockEdge::Left | DockEdge::Right => (cross, along),
        }
    }

    /// Context menu opens inward from this icon.
    fn menu_anchor(&self, i: usize) -> Anchor {
        let it = &self.items[i];
        let (sx, sy, _, h) = self.icon_screen(it.x, it.size);
        let (ox, oy) = self.slide_offset();
        let dpi = self.dpi;
        match self.edge() {
            DockEdge::Bottom => {
                let cx = sx + it.size * it.wide / 2.0 + ox;
                Anchor::Above((cx * dpi).round() as i32, ((sy + oy - 6.0) * dpi).round() as i32)
            }
            DockEdge::Left => Anchor::Beside {
                x: ((sx + it.size + ox + 6.0) * dpi).round() as i32,
                y: ((sy + h / 2.0 + oy) * dpi).round() as i32,
                rightward: true,
            },
            DockEdge::Right => Anchor::Beside {
                x: ((sx + ox - 6.0) * dpi).round() as i32,
                y: ((sy + h / 2.0 + oy) * dpi).round() as i32,
                rightward: false,
            },
        }
    }

    /// Icon box in screen DIPs (x, y, w, h), unslid.
    fn icon_screen(&self, along: f64, size: f64) -> (f64, f64, f64, f64) {
        let (x, y) = self.icon_xy(along, size, 0.0);
        (self.win_x() + x, self.win_y() + y, size, size)
    }
    fn gap(&self) -> f64 {
        (self.b() * slot_gap(self.edge())).floor()
    }

    /// Space before the first icon and after the last. A side plate's end caps are round, so the inset
    /// is the corner radius; otherwise an icon near the end draws past the glass.
    fn along_pad(&self) -> f64 {
        if self.edge().vertical() { RADIUS } else { PAD_X }
    }
    fn plate_h(&self) -> f64 {
        thickness(self.edge(),self.b())
    }
    fn win_x(&self) -> f64 {
        let left = self.display.rect.left as f64 / self.dpi;
        match self.edge() {
            DockEdge::Bottom => left + (self.screen_w - self.win_w) / 2.0,
            DockEdge::Left => left,
            DockEdge::Right => left + self.screen_w - self.win_w,
        }
    }
    fn win_y(&self) -> f64 {
        match self.edge() {
            DockEdge::Bottom => self.reserved.unwrap_or(self.display.rect).bottom as f64 / self.dpi - self.win_h,
            DockEdge::Left | DockEdge::Right => {
                let top = self.display.rect.top as f64 / self.dpi;
                let inset = if self.display.primary && self.cfg.menu_bar { 30.0 } else { 0.0 };
                let span = (self.screen_h - inset).max(self.win_h);
                top + inset + (span - self.win_h) / 2.0
            }
        }
    }
    fn icon_px(&self) -> u32 {
        (self.profile.size.unwrap_or(self.cfg.icon_size) * self.profile.zoom.unwrap_or(self.cfg.magnify) * self.dpi).ceil() as u32
    }

    pub fn new(hwnd: HWND, cfg: Config, display: Display) -> Dock {
        if display.primary { PRIMARY_HWND.set(hwnd.0 as isize); }
        let (screen_w, screen_h, dpi) = display.dimensions();
        let now = Instant::now();
        Dock {
            hwnd, cfg, display, profile:Profile::load(display), library_launch:None, config_dirty: false, shell: Shell::default(), dpi, screen_w, screen_h, fit_b: f64::MAX,
            win_w: 1.0, win_h: 1.0, items: Vec::new(), icons: HashMap::new(), surface: None, drawn: Vec::new(), frost: None, glass: None, glass_map: (1.,1.,0.,0.), system_dark: crate::sysctl::system_dark(), wall_settle: 0, wall_sig: (0, 0), backdrop: crate::backdrop::Backdrop::new(hwnd, display.primary), backdrop_gen: 0, bd_due: (false, false), bd_last: 0.0, bd_timer: false, behind: None, shadow_layer: None, glass_layer: None, over: None, wall_strip: None, frame_key_buf: Vec::with_capacity(160), missing_pins: std::collections::HashSet::new(),
            label: None, label_alpha: 0.0, menu_up: false, drag_files: false, label_at: (0.0, 0.0, 0.0, 0.0), label_vel: (0.0, 0.0), hovered: None, plate_left: 0.0, focus_shift: 0.0, focus_velocity: 0., sweep_from: None, tracking_time:0., label_hold:0., glint: None, glint_velocity:0., glint_power:0., corner: None,
            plate_w: 0.0, seps: Vec::new(), groups: Default::default(), running_now: HashMap::new(), clock: now, last_t: 0.0, last_paint: now, awake: false, hidden: false,
            fullscreen: false, fs_edge_since: None,
            sig_hash: 0, refreshes: 0, appbar: false, reserved: None,
            hide: 0.0, hide_velocity: 0.0, peek_until: now, last_near: now, last_cross: None,
            control_press: None, control_hover: None, panels:Default::default(), pressed: None, press_pt: (0.0, 0.0), dragging: false, drag_out: false, drag_x: 0.0,
            last_app: unsafe { GetForegroundWindow() },
            seen: None, toasts: Arc::default(), look_pending: false, fan_hover: None, spring: None, snow: crate::dock_snow::Pile::new(), batt_drawn: (u64::MAX, 0, false), tiles_seen: 0, dl_dir: None, dl_icon: None, trash_icon: None,
        }
    }

    pub fn start(&mut self) {
        self.load_frost();
        if self.cfg.badges {
            self.seen = Some(badges::Seen::load());
        }
        self.refresh(true);
        unsafe {
            SetTimer(self.hwnd, TIMER_REFRESH, 700, None);
            if self.main_dock() { SetTimer(self.hwnd, TIMER_WALLPAPER, 5_000, None); }
            self.sync_edge_timer();
            if self.cfg.badges {
                SetTimer(self.hwnd, TIMER_TOASTS, 3000, None);
            }
            let m = RegisterWindowMessageW(w!("SHELLHOOK"));
            SHELLHOOK.set(m);
            let _ = RegisterShellHookWindow(self.hwnd);
        }
        self.wake();
        self.frame();
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
        }
        if !self.cfg.auto_hide {
            self.reserve();
        }
    }

    pub fn shutdown(&mut self) {
        self.unreserve();
        unsafe {
            let _ = DeregisterShellHookWindow(self.hwnd);
        }
    }

    pub fn wake(&mut self) {
        if !self.awake {
            self.awake = true;
            self.last_t = self.clock.elapsed().as_secs_f64();
        }
    }

    // -------------------------------------------------------------- AppBar

    fn appbar_data(&self) -> APPBARDATA {
        let edge = match self.edge() {
            DockEdge::Left => ABE_LEFT,
            DockEdge::Right => ABE_RIGHT,
            DockEdge::Bottom => ABE_BOTTOM,
        };
        APPBARDATA {
            cbSize: std::mem::size_of::<APPBARDATA>() as u32,
            hWnd: self.hwnd,
            uCallbackMessage: CB_APPBAR,
            uEdge: edge,
            ..Default::default()
        }
    }

    /// Reserve the strip on the dock's edge so maximized windows stop short of it.
    fn reserve(&mut self) {
        let t = ((self.plate_h() + self.bottom_gap() * 2.0) * self.dpi).round() as i32;
        let mut d = self.appbar_data();
        unsafe {
            if !self.appbar {
                if crate::taskbar::appbar_message(ABM_NEW, &mut d) == 0 {
                    return;
                }
                self.appbar = true;
            }
            d.rc = match self.edge() {
                DockEdge::Left => self.display.left_strip(t),
                DockEdge::Right => self.display.right_strip(t),
                DockEdge::Bottom => self.display.bottom_strip(t),
            };
            crate::taskbar::appbar_message(ABM_QUERYPOS, &mut d);
            // keep the long span QUERYPOS returned (the menu bar already owns the top) and pin the thickness
            match self.edge() {
                DockEdge::Left => d.rc.right = d.rc.left + t,
                DockEdge::Right => d.rc.left = d.rc.right - t,
                DockEdge::Bottom => d.rc.top = d.rc.bottom - t,
            }
            let requested = d.rc;
            if self.reserved != Some(requested) && crate::taskbar::appbar_message(ABM_SETPOS, &mut d) != 0 {
                self.reserved = Some(d.rc);
                self.wake();
            }
        }
    }

    /// Explorer owns AppBar registrations; a new shell starts with an empty list.
    pub fn shell_restarted(&mut self) {
        self.appbar = false;
        self.reserved = None;
        if !self.cfg.auto_hide {
            self.reserve();
        }
    }

    pub fn ensure_reservation(&mut self) {
        if self.reserved.is_none() && !self.cfg.auto_hide {
            self.reserve();
        }
    }

    fn unreserve(&mut self) {
        if self.appbar {
            let mut d = self.appbar_data();
            unsafe {
                crate::taskbar::appbar_message(ABM_REMOVE, &mut d);
            }
            self.appbar = false;
            self.reserved = None;
        }
    }

    // -------------------------------------------------------------- auto-hide

    pub fn auto_hide(&self) -> bool {
        self.cfg.auto_hide
    }

    /// Change a setting owned by another part of the app (the menu bar) through the dock's config, so the
    /// dock's next save doesn't write the old value back.
    pub fn update_config(&mut self, f: impl FnOnce(&mut Config)) -> &Config {
        f(&mut self.cfg);
        self.persist();
        &self.cfg
    }

    fn persist(&mut self) {
        self.cfg.save();
        self.config_dirty = true;
    }

    pub fn mirror_config(&mut self, cfg: &Config, relayout: bool) {
        let old = std::mem::replace(&mut self.cfg, cfg.clone());
        self.settings_changed(&old, relayout);
        if old.pinned != cfg.pinned || old.recent != cfg.recent || old.icon_overrides != cfg.icon_overrides {
            if old.pinned != cfg.pinned {
                self.missing_pins.clear();
            }
            self.refresh(false);
            for i in 0..self.items.len() {
                let key = &self.items[i].key;
                if old.icon_overrides.get(key) != cfg.icon_overrides.get(key) { self.reload_icon(i); }
            }
        }
    }

    pub fn config(&self) -> &Config {
        &self.cfg
    }

    /// The Settings panel changed the config (already saved): redo what depends on what changed. `relayout`
    /// is false while a size slider is still being dragged (icons are cut again once it is let go).
    pub fn settings_changed(&mut self, old: &Config, relayout: bool) {
        if old.launch_bounce && !self.cfg.launch_bounce {
            // A slow launcher can remain pending after the preference changes.
            // Stop its arc immediately, without cancelling attention notifications.
            for item in &mut self.items {
                if !item.attention_bounce {item.bounce_t=0.;}
            }
            self.wake();
        }
        if old.live_glass != self.cfg.live_glass {
            // off: stop every capture and fall back to the wallpaper glass; on: the next frame starts them again
            if let Some(b) = self.backdrop.as_mut() {
                b.clear();
            }
            self.behind = None;
            self.backdrop_gen += 1;
            self.drawn.clear();
            self.wake();
        }
        if (&old.dock_tint, &old.dock_tint_color, old.dock_tint_strength) != (&self.cfg.dock_tint, &self.cfg.dock_tint_color, self.cfg.dock_tint_strength) {
            self.drawn.clear();
            self.wake();
        }
        if old.auto_hide != self.cfg.auto_hide {
            let on = self.cfg.auto_hide;
            self.apply_auto_hide(on);
        }
        if old.fullscreen_reveal != self.cfg.fullscreen_reveal {
            self.fs_edge_since = None;
            self.sync_edge_timer();
        }
        if old.window_preview != self.cfg.window_preview || old.window_fan != self.cfg.window_fan {
            previews_hide();
            self.fan_hover = None;
        }
        if old.interface_font != self.cfg.interface_font || old.language != self.cfg.language {
            self.label = None;
            for item in &mut self.items { item.badge_text = None; }
        }
        if old.badges != self.cfg.badges {
            unsafe {
                if self.cfg.badges {
                    self.seen = Some(badges::Seen::load());
                    SetTimer(self.hwnd, TIMER_TOASTS, 3000, None);
                } else {
                    let _ = KillTimer(self.hwnd, TIMER_TOASTS);
                    self.seen = None;
                    for it in &mut self.items {
                        it.badge = 0;
                        it.badge_text = None;
                    }
                }
            }
            self.update_badges();
        }
        if old.show_recents != self.cfg.show_recents || old.downloads_stack != self.cfg.downloads_stack || old.dock_batteries != self.cfg.dock_batteries {
            self.refresh(false);
        }
        if old.dock_position != self.cfg.dock_position {
            self.load_frost();
            self.repaint_batteries();
            self.unreserve();
            self.fit_b = f64::MAX;
            self.fit_icons();
            self.fit_window();
            if !self.cfg.auto_hide {
                self.reserve();
            }
            self.drawn.clear();
            self.wake();
        }
        // the gap moves the window and the AppBar strip, so it is laid out again like a size change
        let look = old.icon_size != self.cfg.icon_size || old.magnify != self.cfg.magnify || old.icon_tiles != self.cfg.icon_tiles || old.dock_gap != self.cfg.dock_gap;
        if relayout && (look || self.look_pending) {
            self.look_pending = false;
            self.apply_display();
        } else if look {
            self.look_pending = true;
        }
        self.drawn.clear();
        self.wake();
    }

    pub fn set_auto_hide(&mut self, on: bool) {
        self.cfg.auto_hide = on;
        self.persist();
        self.apply_auto_hide(on);
    }

    fn apply_auto_hide(&mut self, on: bool) {
        if on {
            self.unreserve();
        } else {
            self.reserve();
        }
        self.sync_edge_timer();
        self.wake();
    }

    /// The bottom edge is watched for as long as the dock can be slid away: with auto-hide, and while a
    /// full-screen app is in front that the dock comes up over.
    fn sync_edge_timer(&self) {
        let watch = self.cfg.auto_hide || (self.fullscreen && self.cfg.fullscreen_reveal);
        unsafe {
            if watch {
                SetTimer(self.hwnd, TIMER_EDGE, EDGE_MS, None);
            } else if self.display.primary {
                SetTimer(self.hwnd, TIMER_EDGE, 160, None);
            } else {
                let _ = KillTimer(self.hwnd, TIMER_EDGE);
            }
        }
    }

    /// The pointer is on this dock's screen edge (where the hidden dock waits).
    fn at_bottom_edge(&self) -> bool {
        let mut p = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut p);
        }
        match self.edge() {
            DockEdge::Left => self.display.at_left(p),
            DockEdge::Right => self.display.at_right(p),
            DockEdge::Bottom => self.display.at_bottom(p),
        }
    }

    /// Show the dock for a moment even when hidden: a genie aiming at it, an app asking for attention.
    pub fn peek(&mut self, seconds: f64) {
        // not over a full-screen app: there only the pointer on the bottom edge brings the dock up
        if !self.cfg.auto_hide || self.fullscreen {
            return;
        }
        let until = Instant::now() + Duration::from_secs_f64(seconds);
        if until > self.peek_until {
            self.peek_until = until;
        }
        self.wake();
    }

    fn slide(&self) -> f64 {
        self.hide * (self.plate_h() + self.bottom_gap() + 3.0)
    }

    // -------------------------------------------------------------- display changes

    /// Move this dock onto another monitor. The AppBar reservation follows.
    pub fn place_on(&mut self, display: Display) {
        if self.display == display {
            return;
        }
        self.unreserve();
        self.display = display;
        self.apply_display();
    }

    pub fn apply_display(&mut self) {
        self.profile=Profile::load(self.display);
        self.drawn.clear();
        (self.screen_w, self.screen_h, self.dpi) = self.display.dimensions();
        self.fit_b = f64::MAX;
        self.fit_icons();
        if !self.cfg.auto_hide {
            self.reserve();
        }
        self.fit_window();
        self.load_frost();
        // icons were cut for the old scale
        self.icons.clear();
        let px = self.icon_px();
        for i in 0..self.items.len() {
            let it = &self.items[i];
            // Trash and Downloads keep their old icons until the shell worker sends ones at the new size
            let (icon, wide) = if it.trash || it.stack {
                (it.icon.clone(), None)
            } else if it.batteries {
                let (devs, gen) = crate::wireless::devices();
                let square = self.edge().vertical();
                self.batt_drawn = (gen, px, square);
                let wide = if square { 1.0 } else { crate::wireless::card_wide(&devs) };
                let icon = if square { crate::wireless::square(px, &devs) } else { crate::wireless::card(px, &devs) }.map(Rc::new);
                (icon, Some(wide))
            } else {
                (it.launch.clone().and_then(|src| self.app_icon(&it.key, &src, it.exe.clone().as_deref())), None)
            };
            self.items[i].icon = icon;
            if let Some(w) = wide {
                self.items[i].wide = w;
            }
            self.items[i].badge_text = None;
        }
        self.label = None;
        self.wake();
    }

    /// Read the desktop again, cheaply, and rebuild the glass only if it changed.
    fn reload_frost_if_changed(&mut self, sig: u64) -> bool {
        // Checked every 5 s. Rendering the desktop to compare costs ~40 ms per dock, so do it only when the
        // wallpaper's fingerprint moved, and every 12th check anyway (1 min) for a live wallpaper app drawing on
        // the desktop, which changes no fingerprint (#13: the glass kept an old picture for minutes).
        if sig == self.wall_sig.0 && self.wall_sig.1 < 12 {
            self.wall_sig.1 += 1;
            return false;
        }
        // just moved: look once more next time too, in case this render caught the new picture mid fade
        self.wall_sig = (sig, if sig == self.wall_sig.0 { 0 } else { 12 });
        let fh = (240.0 * self.screen_h / self.screen_w).round().max(1.0) as u32;
        let now = gfx::wallpaper_on(Some(self.display.rect), 240, fh);
        let changed = now.as_ref().map(|p| p.data()) != self.frost.as_ref().map(|p| p.data());
        if changed {
            self.load_frost();
        }
        changed
    }

    pub fn check_wallpaper(&mut self, sig: u64) {
        if !self.hidden && !self.awake && self.reload_frost_if_changed(sig) {
            tell_wallpaper_changed(self.hwnd);
        }
    }

    fn load_frost(&mut self) {
        // 240 px wide: light enough blur that the wallpaper still reads through the glass, as on macOS
        let fh = (240.0 * self.screen_h / self.screen_w).round().max(1.0) as u32;
        let frost = gfx::wallpaper_on(Some(self.display.rect), 240, fh);
        let gw = (self.screen_w * self.dpi / 2.0).round().max(1.0) as u32;
        let gh = (self.screen_h * self.dpi / 2.0).round().max(1.0) as u32;
        let Some(mut glass) = gfx::wallpaper_on(Some(self.display.rect), gw, gh) else {
            // Keep the last good pair while Explorer is restarting.
            if self.glass.is_none() && frost.is_some() {
                self.frost = frost;
                self.drawn.clear();
                self.wake();
            }
            return;
        };
        // Keep original sampling density, discard the rest of the monitor after cropping.
        let sx=(self.screen_w*self.dpi) as f32/gw as f32;
        let sy=(self.screen_h*self.dpi) as f32/gh as f32;
        let band=((self.plate_h()+self.bottom_gap()+96.).max(240.)*self.dpi/2.).ceil() as u32;
        let (x,y,w,h)=match self.edge() {
            DockEdge::Bottom=>(0,gh.saturating_sub(band),gw,gh.min(band)),
            DockEdge::Left=>(0,0,gw.min(band),gh),
            DockEdge::Right=>(gw.saturating_sub(band),0,gw.min(band),gh),
        };
        self.glass_map=(sx,sy,0.,0.);
        if let Some(mut crop)=Pixmap::new(w,h) {
            let span=w as usize*4;
            for (j,row) in crop.data_mut().chunks_exact_mut(span).enumerate() {
                let pos=((j+y as usize)*gw as usize+x as usize)*4;
                row.copy_from_slice(&glass.data()[pos..pos+span]);
            }
            glass=crop;
            self.glass_map=(sx,sy,x as f32*sx,y as f32*sy);
        }
        gfx::blur(&mut glass, 1.0);
        self.glass = Some(glass);
        self.frost = frost;
        // Allocator addresses can be reused after a wallpaper change.
        self.wall_strip = None;
        self.behind = None;
        self.glass_layer = None;
        self.backdrop_gen += 1;
        self.drawn.clear();
        self.wake();
    }

    /// A full-screen app (a browser in F11, a video, a game) came to the front on this screen, or left. While it
    /// is there the dock is out of its way: window hidden, nothing drawn, a slow refresh. With FullscreenReveal the
    /// bottom edge is still watched, and resting the pointer on it slides the dock up over the app (fs_edge_poll),
    /// where it then behaves as an auto-hiding dock until the pointer leaves it.
    pub fn set_fullscreen(&mut self, on: bool) {
        if self.fullscreen == on {
            return;
        }
        self.fullscreen = on;
        self.fs_edge_since = None;
        if on {
            self.conceal();
        } else if self.hidden {
            if !self.cfg.auto_hide {
                self.hide = 0.0; // back where it rests, at once, as it left
            }
            self.reveal();
        } else {
            // it was up over the app: carry on from there (an auto-hiding dock slides away by itself)
            self.drawn.clear();
            self.wake();
        }
        self.sync_edge_timer();
    }

    /// Take the dock off the screen under a full-screen app.
    fn conceal(&mut self) {
        previews_hide();
        if self.pressed.take().is_some() {
            unsafe {
                let _ = ReleaseCapture();
            }
        }
        self.dragging = false;
        self.hovered = None;
        self.music_clock(false);
        self.panels.sync(self.hwnd,false);
        self.control_hover=None;
        self.control_press=None;
        self.sweep_from=None;
        self.fan_hover = None;
        self.label_alpha = 0.0;
        self.hidden = true;
        crate::snow::dock_rim(self.hwnd, None, None);
        self.hide = 1.0; // it comes back sliding up from below the edge
        self.drawn.clear();
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_HIDE);
            // game mode: poll slowly until the fullscreen app goes away
            SetTimer(self.hwnd, TIMER_REFRESH, 3000, None);
        }
        self.awake = false;
        self.surface = None; // its pixels are big; it comes back on the next frame
    }

    /// Put the dock's window back on screen (slid as far as `hide` says), above everything.
    fn reveal(&mut self) {
        self.hidden = false;
        self.drawn.clear();
        unsafe {
            SetTimer(self.hwnd, TIMER_REFRESH, 700, None);
        }
        // refreshes were skipped while it was away: its windows and running dots may be seconds old
        self.refresh(false);
        self.wake();
        // draw it where it is now before showing it: the window still holds the picture it was hidden with
        self.frame();
        if self.hidden {
            return; // the frame put it away again (nothing kept it up)
        }
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
            // a full-screen window may be topmost itself (a video player kept on top): go above it
            let _ = SetWindowPos(self.hwnd, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        }
        crate::ensure_no_activate(self.hwnd);
    }

    /// The dock is away under a full-screen app: bring it up once the pointer has rested on the bottom edge of
    /// this screen for FS_DWELL. Not while a mouse button is held (a drag that ends at the edge), not while the
    /// app has hidden or confined the pointer (a game steering with it), and never over exclusive full screen.
    fn fs_edge_poll(&mut self) {
        if !(self.fullscreen && self.cfg.fullscreen_reveal) {
            return;
        }
        if !(self.at_bottom_edge() && pointer_free()) {
            self.fs_edge_since = None;
            return;
        }
        let since = *self.fs_edge_since.get_or_insert_with(Instant::now);
        if since.elapsed().as_secs_f64() < FS_DWELL {
            return;
        }
        self.fs_edge_since = None;
        if shell::exclusive_fullscreen() {
            return;
        }
        self.last_near = Instant::now();
        self.reveal();
    }

    // -------------------------------------------------------------- items

    /// The shell icon for an item, put on a squircle tile when tiles are on (fetched big, tiled at draw size).
    fn app_icon(&self, key: &str, spec: &str, exe: Option<&str>) -> Option<Rc<Pixmap>> {
        // A display change reloads every icon of every dock on the UI thread, and a slow shell lookup or PNG
        // decode there made the dock stop answering (hang.log, 4 Dec 2026). Same inputs, same pixels: reuse them.
        // Both displays share active icons.
        let over = self.cfg.icon_overrides.get(key).and_then(|v| v.as_str()).map(String::from);
        let ck = (spec.to_lowercase(), exe.map(str::to_lowercase), over, self.icon_px(), self.cfg.icon_tiles);
        if let Some(pm) = DONE.with(|d| d.borrow_mut().fetch(&ck)) {
            return Some(pm);
        }
        let pm = self.app_icon_uncached(key, spec, exe)?;
        DONE.with(|d| d.borrow_mut().put(ck, pm.clone()));
        Some(pm)
    }

    fn app_icon_uncached(&self, key: &str, spec: &str, exe: Option<&str>) -> Option<Rc<Pixmap>> {
        let px = self.icon_px();
        if spec != APPS_ITEM {
            if let Some(icon) = crate::icon_adjustments::render(spec, exe, px) {
                return Some(Rc::new(icon));
            }
        }
        if spec == APPS_ITEM && !self.cfg.icon_overrides.contains_key(key) {
            return apps_icon().and_then(|raw| tile::make(&raw, px)).map(Rc::new);
        }
        // a picked icon is drawn as it is (already shaped, e.g. a macOS-style PNG), only trimmed and fitted
        if let Some(path) = self.cfg.icon_overrides.get(key).and_then(|v| v.as_str()) {
            let lower = path.to_lowercase();
            let raw = if lower.ends_with(".exe") || lower.ends_with(".dll") || lower.ends_with(".lnk") {
                shell::icon(path, 256)
            } else {
                gfx::image_file(path, 256)
            };
            if let Some(t) = raw.and_then(|r| tile::fit(&r, px)) {
                return Some(Rc::new(t));
            }
        }
        // a pinned folder shows its own folder icon as it is, like the Downloads stack beside the Trash
        if exe.is_none() && !spec.to_lowercase().starts_with("shell:") && std::path::Path::new(spec).is_dir() {
            return shell::icon(spec, px).map(Rc::new);
        }
        let ask = if self.cfg.icon_tiles { px.max(256) } else { px };
        let raw = shell::icon(spec, ask).or_else(|| exe.and_then(|e| shell::icon(e, ask)))?;
        if self.cfg.icon_tiles {
            if let Some(t) = tile::make(&raw, px) {
                return Some(Rc::new(t));
            }
        }
        Some(Rc::new(tile::native(raw, px)))
    }

    fn pinned_item(&mut self, spec: &str) -> Item {
        let key = format!("pin:{}", spec.to_lowercase());
        let mut it = Item::new(key.clone(), String::new(), None, 1.0);
        it.launch = Some(spec.to_string());
        if spec == APPS_ITEM {
            it.name = "Apps".to_string();
            it.icon = self.app_icon(&key, spec, None);
            return it;
        }
        const APPS: &str = "shell:AppsFolder\\";
        if spec.len() > APPS.len() && spec.is_char_boundary(APPS.len()) && eq_ic(&spec[..APPS.len()], APPS) {
            let aumid = spec[APPS.len()..].to_string();
            if let Some(t) = shell::link_target(spec).filter(|t| t.to_lowercase().ends_with(".exe")) {
                it.exe = Some(t);
            }
            if eq_ic(&aumid, "Microsoft.Windows.Explorer") {
                it.exe = Some(format!("{}\\explorer.exe", std::env::var("WINDIR").unwrap_or("C:\\Windows".into())));
            }
            it.aumid = Some(aumid);
        } else if spec.to_lowercase().ends_with(".lnk") {
            it.aumid = shell::item_aumid(spec);
            it.exe = shell::link_target(spec);
            let (shortcut_aumid, profile) = shell::shortcut_identity(spec);
            it.aumid = shortcut_aumid.or(it.aumid);
            it.profile_directory = profile;
        } else if std::path::Path::new(spec).is_dir() {
            it.folder = true;
        } else {
            it.exe = Some(spec.to_string());
        }
        let (name, icon) = self.icons.get(&key).cloned().unwrap_or_else(|| {
            let mut name = shell::display_name(spec)
                .unwrap_or_else(|| shell::friendly_name(it.exe.as_deref(), it.aumid.as_deref(), spec));
            if it.exe.is_some() && name.to_lowercase().ends_with(".exe") {
                name = shell::friendly_name(it.exe.as_deref(), None, &name);
            }
            let icon = self.app_icon(&key, spec, it.exe.as_deref());
            (name, icon)
        });
        self.icons.insert(key, (name.clone(), icon.clone()));
        it.name = name;
        it.icon = icon;
        it
    }

    fn running_item(&mut self, key: String, w: &AppWindow) -> Item {
        let src = match (&w.aumid, &w.exe) {
            (Some(a), _) => format!("shell:AppsFolder\\{a}"),
            (None, Some(e)) => e.clone(),
            _ => String::new(),
        };
        let (name, icon) = self.icons.get(&key).cloned().unwrap_or_else(|| {
            let name = shell::friendly_name(w.exe.as_deref(), w.aumid.as_deref(), &w.title);
            let icon = self.app_icon(&key, &src, w.exe.as_deref());
            (name, icon)
        });
        self.icons.insert(key.clone(), (name.clone(), icon.clone()));
        let mut it = Item::new(key, name, icon, 0.0);
        it.aumid = w.aumid.clone();
        it.exe = w.exe.clone();
        it.launch = if w.aumid.is_some() { Some(src) } else { w.exe.clone() };
        it
    }

    fn refresh(&mut self, initial: bool) {
        if initial {self.drawn.clear();}
        let wins = self.shell.app_windows();
        if self.library_launch.as_ref().is_some_and(|j|j.1.elapsed().as_secs()>10){self.library_launch=None;}
        if let Some((spec,_))=&self.library_launch{
            if let Some(w)=wins.iter().find(|w|w.hwnd==unsafe{GetForegroundWindow()} &&
                (w.exe.as_ref().is_some_and(|e|eq_ic(e,spec)) ||
                 w.aumid.iter().chain(w.window_aumid.iter()).any(|a|eq_ic(spec,&format!(r"shell:AppsFolder\{a}"))))){
                if !self.items.iter().any(|it|it.wins.iter().any(|o|o.hwnd==w.hwnd)) && !self.hidden && !self.fullscreen && !self.cfg.reduce_motion{
                    if let Some(it)=self.items.iter().find(|i|i.match_score(w).is_some())
                        .or_else(||self.items.iter().find(|i|i.launch.as_deref()==Some(APPS_ITEM))){
                        let (x,y,a,b)=self.icon_screen(it.x,it.size);
                        let d=self.dpi;
                        crate::overview::expand(w.hwnd,w.pid,windows::Win32::Foundation::RECT{
                            left:(x*d) as i32,top:(y*d) as i32,right:((x+a)*d) as i32,bottom:((y+b)*d) as i32});
                    }
                }
                self.library_launch=None;
            }
        }
        let old_order: Vec<String> = self.items.iter().map(|i| i.key.clone()).collect();
        let mut old: HashMap<String, Item> = self.items.drain(..).map(|i| (i.key.clone(), i)).collect();

        if initial || self.refreshes % 90 == 0 {
            self.missing_pins.clear();
        }
        let mut next: Vec<Item> = Vec::new();
        for spec in self.cfg.pinned.clone() {
            let key = format!("pin:{}", spec.to_lowercase());
            if next.iter().any(|i| i.key == key) {
                continue;
            }
            if spec != APPS_ITEM && self.missing_pins.contains(&key) {
                continue;
            }
            let mut it = old.remove(&key).unwrap_or_else(|| self.pinned_item(&spec));
            if it.icon.is_none() && spec != APPS_ITEM {
                if !shell::item_exists(&spec) {
                    self.missing_pins.insert(key.clone());
                    self.icons.remove(&key);
                    continue;
                }
                if let Some(fb) = fallback_icon(&it.name, self.icon_px()).map(Rc::new) {
                    it.icon = Some(fb.clone());
                    if let Some(e) = self.icons.get_mut(&key) {
                        e.1 = Some(fb);
                    }
                }
            }
            it.wins.clear();
            next.push(it);
        }
        let pinned_n = next.len();

        // recent apps: an unpinned app that was running and is gone joins the front of the list
        let mut cur: HashMap<String, serde_json::Value> = HashMap::new();
        // Only the original pins participate in matching, and their indices
        // stay fixed while recent items are appended.
        let roots = self.groups.resolve(&wins, &next);
        let owners: Vec<_> = wins.iter().zip(&roots).map(|(w, root)| {
            best_pinned_match(&next,w).or_else(||root.as_ref().and_then(|r|groups::owner(&next,r)))
        }).collect();
        for ((actual,root), owner) in wins.iter().zip(&roots).zip(&owners) {
            let w = root.as_ref().unwrap_or(actual);
            if owner.is_some() {
                continue;
            }
            let key = format!("run:{}", running_identity(w));
            if cur.contains_key(&key) {
                continue;
            }
            let rec = self.running_now.remove(&key).unwrap_or_else(|| {
                let launch = match (&w.aumid, &w.exe) {
                    (Some(a), _) => Some(format!("shell:AppsFolder\\{a}")),
                    (None, Some(e)) => Some(e.clone()),
                    _ => None,
                };
                serde_json::json!({
                    "Key": key, "Launch": launch, "Exe": w.exe, "Aumid": w.aumid,
                    "Name": shell::friendly_name(w.exe.as_deref(), w.aumid.as_deref(), &w.title),
                })
            });
            cur.insert(key, rec);
        }
        let quit: Vec<serde_json::Value> = self.running_now.drain().map(|(_, r)| r).filter(|r| r["Launch"].is_string()).collect();
        self.running_now = cur;
        if self.main_dock() {
            let pinned_l: Vec<String> = self.cfg.pinned.iter().map(|p| p.to_lowercase()).collect();
            let before = self.cfg.recent.clone();
            for r in quit {
                self.cfg.recent.retain(|x| x["Key"] != r["Key"]);
                self.cfg.recent.insert(0, r);
            }
            self.cfg.recent.retain(|x| {
                let Some(launch) = x["Launch"].as_str() else { return false };
                !pinned_l.contains(&launch.to_lowercase()) && crate::apps::recent_window(x)
                    && !groups::covered(&next,x)
            });
            self.cfg.recent.truncate(3);
            if self.cfg.recent != before {
                self.persist();
            }
        }
        if self.cfg.show_recents {
            for r in self.cfg.recent.clone() {
                let Some(key) = r["Key"].as_str().map(String::from) else { continue };
                if groups::covered(&next[..pinned_n], &r) || next.iter().any(|i| i.key == key) {
                    continue;
                }
                let mut it = old.remove(&key).unwrap_or_else(|| self.recent_item(&r));
                it.wins.clear();
                next.push(it);
            }
        }

        // Filter after computing recent history. Crossing monitors is not a quit.
        for ((w,owner),root) in wins.into_iter().zip(owners).zip(roots) {
            if self.profile.local {
                use windows::Win32::Graphics::Gdi::{MonitorFromWindow,MONITOR_DEFAULTTONEAREST};
                if unsafe { MonitorFromWindow(w.hwnd,MONITOR_DEFAULTTONEAREST) } != self.display.id { continue; }
            }
            if let Some(owner) = owner {
                next[owner].wins.push(w);
                continue;
            }
            let app = root.as_ref().unwrap_or(&w);
            let key = format!("run:{}", running_identity(app));
            if let Some(existing) = next.iter_mut().find(|i| i.key == key) {
                existing.wins.push(w);
                continue;
            }
            let mut it = old.remove(&key).unwrap_or_else(|| self.running_item(key, app));
            it.wins.clear();
            it.wins.push(w);
            next.push(it);
        }
        // running apps keep the order they first appeared in instead of reshuffling by focus
        let pos = |k: &str| old_order.iter().position(|o| o == k).unwrap_or(usize::MAX);
        next[pinned_n..].sort_by_key(|i| pos(&i.key));

        // Trash (empty ↔ full) and the Downloads folder come from a worker, re-read every ~30 s
        let configured = if self.cfg.downloads_stack { self.cfg.extra_str("DownloadsFolder") } else { None };
        let fresh = shell_tiles(configured, self.icon_px(), Duration::from_secs(28), self.tiles_seen, initial);
        let tiles_new = fresh.is_some();
        if let Some(t) = fresh {
            self.tiles_seen = t.gen;
            self.dl_dir = t.downloads;
            self.dl_icon = t.downloads_icon.map(Rc::new);
            self.trash_icon = t.trash_icon.map(Rc::new);
            self.wake();
        }
        let mut trash = old.remove("trash").unwrap_or_else(|| {
            let mut t = Item::new("trash".into(), "Recycle Bin".into(), self.trash_icon.clone(), 1.0);
            t.trash = true;
            t.launch = Some(TRASH.into());
            t
        });
        if tiles_new && self.trash_icon.is_some() {
            trash.icon = self.trash_icon.clone();
        }
        self.refreshes += 1;
        // wireless batteries: a tile before Downloads while a device is there to show
        crate::wireless::want(self.cfg.dock_batteries);
        if self.cfg.dock_batteries {
            let (devs, gen) = crate::wireless::devices();
            if !devs.is_empty() {
                let px = self.icon_px();
                let mut b = old.remove("batteries").unwrap_or_else(|| {
                    let mut b = Item::new("batteries".into(), String::new(), None, 1.0);
                    b.batteries = true;
                    b
                });
                let square = self.edge().vertical();
                if b.icon.is_none() || self.batt_drawn != (gen, px, square) {
                    // a side dock keeps one square slot; the wide chip is only for the bottom edge
                    b.wide = if square { 1.0 } else { crate::wireless::card_wide(&devs) };
                    b.icon = if square { crate::wireless::square(px, &devs) } else { crate::wireless::card(px, &devs) }.map(Rc::new);
                    b.name = crate::wireless::label(&devs);
                    self.batt_drawn = (gen, px, square);
                    self.wake();
                }
                next.push(b);
            }
        }
        if self.cfg.downloads_stack {
            if let Some(dir) = self.dl_dir.clone() {
                let mut d = old.remove("downloads").unwrap_or_else(|| {
                    let mut d = Item::new("downloads".into(), "Downloads".into(), self.dl_icon.clone(), 1.0);
                    d.stack = true;
                    d
                });
                if tiles_new && self.dl_icon.is_some() {
                    d.icon = self.dl_icon.clone();
                }
                d.launch = Some(dir);
                next.push(d);
            }
        }
        // A single divider separates apps from Downloads, batteries and Trash.
        let tail = next.len();
        next.push(trash);
        for it in &mut next {
            it.sep_before = false;
        }

        let first_tail = next[..tail].iter().position(|i| i.batteries || i.stack).unwrap_or(tail);
        next[first_tail].sep_before = first_tail>0;

        for it in &mut next {
            it.leaving = false;
            if initial {
                it.presence = 1.0;
                it.presence_velocity = 0.;
            }
            // an app asked for another window may be one that only ever has one: it stops bouncing sooner
            let patience = if it.wins_at_launch > 0 { 2.5 } else { 10.0 };
            if it.launching && (it.wins.len() > it.wins_at_launch || it.launch_started.elapsed().as_secs_f64() > patience) {
                if !initial && !self.cfg.reduce_motion && !self.hidden && !self.fullscreen && it.wins.len()>it.wins_at_launch && it.launch_started.elapsed().as_secs_f64()<=patience {
                    if let Some(win)=it.wins.iter().find(|w|w.hwnd==unsafe{GetForegroundWindow()} && !it.ring.contains(&(w.hwnd.0 as isize))){
                        let (x,y,w,h)=self.icon_screen(it.x,it.size);
                        let d=self.dpi;
                        crate::overview::expand(win.hwnd,win.pid,windows::Win32::Foundation::RECT{
                            left:(x*d).round() as i32,top:(y*d).round() as i32,
                            right:((x+w)*d).round() as i32,bottom:((y+h)*d).round() as i32});
                    }
                }
                it.launching = false;
            }
            let now: Vec<isize> = it.wins.iter().map(|w| w.hwnd.0 as isize).collect();
            update_ring(&mut it.ring, &now);
        }
        // items that vanished shrink away in place before they are dropped
        for (i, key) in old_order.iter().enumerate() {
            if let Some(mut gone) = old.remove(key) {
                gone.leaving = true;
                gone.wins.clear();
                let at = i.min(next.len() - 1);
                next.insert(at, gone);
            }
        }
        self.items = next;
        if self.icons.len() > self.items.len() + 16 {
            self.icons.retain(|key, _| self.items.iter().any(|it| &it.key == key));
        }

        let mut sig_hash: u64 = 0xcbf29ce484222325;
        for i in &self.items {
            for &b in i.key.as_bytes() {
                sig_hash ^= b as u64;
                sig_hash = sig_hash.wrapping_mul(0x100000001b3);
            }
            let flags = (i.running() as u64) | ((i.leaving as u64) << 1) | ((i.launching as u64) << 2) | (0x7c << 4);
            sig_hash ^= flags;
            sig_hash = sig_hash.wrapping_mul(0x100000001b3);
        }
        if sig_hash != self.sig_hash {
            self.sig_hash = sig_hash;
            self.fit_icons();
            self.fit_window();
            self.wake();
        }
        self.update_badges();
        if self.items.iter().any(|i| i.launching) {
            self.wake();
        }
    }

    /// Like macOS: the dock grows to the screen edges, then its icons shrink so everything still fits.
    fn fit_icons(&mut self) {
        let n: f64 = self.items.iter().filter(|i| !i.leaving).map(|i| i.wide).sum();
        if n == 0.0 {
            return;
        }
        let slots=self.items.iter().filter(|i|!i.leaving).count() as f64;
        let b = ((self.along_limit() - 32. - self.along_pad()*2. - 1.) /
            (n+slots*slot_gap(self.edge()))).max(1.);
        let next = if b >= self.profile.size.unwrap_or(self.cfg.icon_size) { f64::MAX } else { b.floor() };
        if next != self.fit_b {
            self.fit_b = next;
            if !self.cfg.auto_hide {
                self.reserve(); // the plate got shorter or taller
            }
            for it in &mut self.items {
                it.badge_text = None;
            }
        }
    }

    /// The window only needs to cover a fully magnified dock plus room for the label.
    fn fit_window(&mut self) {
        let (b, gap) = (self.b(), self.gap());
        let side = self.edge().vertical();
        let along = self.along_limit().min(
            self.items.iter().map(|i| i.wide).sum::<f64>() * (b * self.profile.zoom.unwrap_or(self.cfg.magnify) + gap) + self.along_pad() * 2.0 + 2.0 * gap + if side { 0.0 } else { 320.0 },
        );
        let across = self.bottom_gap() + self.plate_h() + b * (self.profile.zoom.unwrap_or(self.cfg.magnify) - 1.0) + if side { 180.0 } else { 64.0 };
        // Snap extents before subtracting them from an edge. Independently rounding
        // the origin and height adds one pixel at half-pixel DPI boundaries.
        let along = (along * self.dpi).round() / self.dpi;
        let across = (across * self.dpi).round() / self.dpi;
        if side {
            self.win_h = along;
            self.win_w = across;
        } else {
            self.win_w = along;
            self.win_h = across;
        }
    }

    // -------------------------------------------------------------- badges

    /// One notification database query per polling interval, irrespective of
    /// monitor count. Each dock still computes its own badges and seen state.
    fn poll_toasts(&mut self) {
        #[derive(Default)]
        struct Feed {
            pending: Option<std::sync::mpsc::Receiver<Vec<(String,i64)>>>,
            last: Option<Instant>,
            rows: Arc<Vec<(String,i64)>>,
        }
        thread_local! { static FEED: std::cell::RefCell<Feed> = Default::default(); }
        let rows = FEED.with(|cell| {
            let mut f=cell.borrow_mut();
            if let Some(rx)=&f.pending {
                match rx.try_recv() {
                    Ok(rows) => {
                        if *f.rows != rows { f.rows=Arc::new(rows); }
                        f.pending=None;
                    }
                    Err(std::sync::mpsc::TryRecvError::Disconnected)=>f.pending=None,
                    Err(std::sync::mpsc::TryRecvError::Empty)=>{}
                }
            }
            if !self.hidden && f.pending.is_none() && f.last.is_none_or(|t|t.elapsed()>=Duration::from_millis(2700)) {
                let (tx,rx)=std::sync::mpsc::sync_channel(1);
                if std::thread::Builder::new().name("toasts".into())
                    .spawn(move || { let _=tx.send(badges::toasts()); }).is_ok() {
                    f.pending=Some(rx);
                    f.last=Some(Instant::now());
                }
            }
            f.rows.clone()
        });
        if !Arc::ptr_eq(&self.toasts,&rows) {
            self.toasts=rows;
            self.update_badges();
        }
    }

    /// Badge = the larger of a "(N)" window title and Action Center toasts since the app was last in front.
    fn update_badges(&mut self) {
        let Some(seen) = self.seen.as_mut() else { return };
        let fg = unsafe { GetForegroundWindow() };
        let mut changed = false;
        for it in &mut self.items {
            if it.trash || it.stack || it.batteries {
                continue;
            }
            let mut n = it.wins.iter().map(|w| badges::from_title(&w.title)).max().unwrap_or(0);
            if let Some(a) = &it.aumid {
                // the app is in front: whatever it showed has been seen
                let front = it.wins.iter().any(|w| w.hwnd == fg);
                let at = seen.at(a);
                let mut fresh = self.toasts.iter().filter(|t| t.1 > at && eq_ic(&t.0, a)).count() as u32;
                if front && fresh > 0 {
                    seen.mark(a);
                    fresh = 0;
                }
                n = n.max(fresh);
            }
            if n != it.badge {
                it.badge = n;
                changed = true;
            }
        }
        if changed {
            self.wake();
        }
    }

    // -------------------------------------------------------------- attention

    fn wants_attention(&mut self, h: HWND) {
        if h.0.is_null() || h == unsafe { GetForegroundWindow() } {
            return;
        }
        let Some(it) = self.items.iter_mut().find(|i| !i.leaving && i.wins.iter().any(|w| w.hwnd == h)) else { return };
        // FlashWindowEx with a timer flashes the button about once a second until the app is opened: bounce a
        // few times for that request, not again after every flash
        let same = it.attention_last.is_some_and(|t| t.elapsed() < Duration::from_secs(5));
        it.attention_last = Some(Instant::now());
        if it.attention || same {
            return;
        }
        it.attention = true;
        it.attention_started = Instant::now();
        self.peek(ATTENTION_CYCLE * 5.0);
        self.wake();
    }

    // -------------------------------------------------------------- input

    fn cursor(&self) -> (f64, f64) {
        let mut p = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut p);
        }
        (p.x as f64 / self.dpi - self.win_x(), p.y as f64 / self.dpi - self.win_y())
    }

    fn item_at(&self, x: f64) -> Option<usize> {
        let g = self.gap() / 2.0;
        self.items.iter().position(|i| !i.leaving && x >= i.x - g && x < i.x + i.size * i.wide + g)
    }

    fn index_of(&self, key: &str) -> Option<usize> {
        self.items.iter().position(|i| i.key == key)
    }

    fn controls(&self) -> Option<controls::Layout> {
        if self.edge().vertical() || self.fullscreen {return None;}
        let rest=(self.win_w-self.width(|_|1.))*0.5-self.along_pad();
        let zoom=self.profile.zoom.unwrap_or(self.cfg.magnify);
        // Keep both groups fixed even when an end icon is magnified.
        let reserve=self.b()*(1.13*(zoom-1.).max(0.)+0.65);
        let free=(rest-reserve).min(self.plate_left)
            .min(self.win_w-self.plate_left-self.plate_w);
        let cy=self.win_h-self.bottom_gap()-self.plate_h()*0.5;
        controls::Layout::new(self.win_w,cy,self.plate_h(),free).map(|l|l.expand_t(self.panels.expand()).extend(self.panels.wing()).lift(self.panels.lift()))
    }

    fn music_clock(&mut self, active:bool) {
        if active==self.panels.beat_timer {return;}
        unsafe {
            if active {
                self.panels.beat_timer=SetTimer(self.hwnd,TIMER_MUSIC,62,None)!=0;
            } else {
                let _=KillTimer(self.hwnd,TIMER_MUSIC);
                self.panels.beat_timer=false;
            }
        }
    }

    fn control_at(&self,p:(f64,f64))->Option<controls::Button> {
        if self.hide>0.1 || self.hidden || self.dragging {return None;}
        let (dx,dy)=self.slide_offset();
        let l=self.controls()?;
        if self.panels.media.as_ref().is_some_and(|m|crate::widget_data::netease(&m.source))
            && l.over_heart(p.0-dx,p.1-dy) {return Some(controls::Button::Heart)}
        l.hit(p.0-dx,p.1-dy).filter(|&b|{
            let index=b as u8;
            index>=3 || self.panels.media.as_ref().is_some_and(|m|m.can(index))
        })
    }

    fn on_down(&mut self) {
        previews_hide();
        let p = self.cursor();
        self.press_pt = p;
        self.control_press=self.control_at(p);
        // Do not fire an invisible transport button on a fast click into the title.
        if self.controls().is_some_and(|l|l.over_song(p.0,p.1)) && !self.panels.ready() {
            self.control_press=None;
            self.wake();
            return;
        }
        if self.control_press.is_some() {
            self.pressed=None;
            unsafe {SetCapture(self.hwnd);}
            self.wake();
            return;
        }
        self.pressed = self.item_at(self.along(p.0, p.1)).map(|i| self.items[i].key.clone());
        self.dragging = false;
        self.drag_out = false;
        if self.pressed.is_some() {
            unsafe {
                SetCapture(self.hwnd);
            }
        }
        self.wake();
    }

    /// Called every frame while an item is pressed: start a drag, follow it, reorder pinned items.
    fn track_drag(&mut self) {
        let Some(key) = self.pressed.clone() else { return };
        let Some(from) = self.index_of(&key) else {
            self.pressed = None;
            return;
        };
        let (mx, my) = self.cursor();
        if !self.dragging {
            let (dx, dy) = ((mx - self.press_pt.0).abs(), (my - self.press_pt.1).abs());
            if self.items[from].pinned() && (dx > 8.0 || dy > 8.0) {
                self.dragging = true;
            } else {
                return;
            }
        }
        self.drag_x = self.along(mx, my);
        let (px, py, pw, _) = self.plate_box();
        self.drag_out = match self.edge() {
            DockEdge::Bottom => my < py - 60.0,
            DockEdge::Left => mx > px + pw + 60.0,
            DockEdge::Right => mx < px - 60.0,
        };
        // reorder as the dragged icon passes a neighbour's centre
        if self.drag_out { return; }
        let mut dest = from;
        for oi in 0..self.items.len() {
            let other = &self.items[oi];
            if oi == from || !other.pinned() || other.leaving {
                continue;
            }
            let c = other.slot_x + other.size / 2.0;
            let dead_zone = (other.size * 0.075).min(4.);
            if (oi > from && self.drag_x > c + dead_zone) || (oi < from && self.drag_x < c - dead_zone) {
                if oi.abs_diff(from)>dest.abs_diff(from) { dest = oi; }
            }
        }
        if from != dest {
            for item in &mut self.items[from.min(dest)..=from.max(dest)] {
                item.displaced = item.key != key;
            }
            let it = self.items.remove(from);
            self.items.insert(dest, it);
        }
    }

    fn on_up(&mut self) -> Option<Act> {
        unsafe {
            let _ = ReleaseCapture();
        }
        if let Some(button)=self.control_press.take() {
            let p=self.cursor();
            if self.control_at(p)==Some(button) && (p.0-self.press_pt.0).hypot(p.1-self.press_pt.1)<8. {
                self.panels.skip(button);
                button.run(self.panels.media.as_ref());
            }
            self.wake();
            return None;
        }
        let key = self.pressed.take()?;
        self.wake();
        let idx = self.index_of(&key)?;
        if self.dragging {
            self.dragging = false;
            if self.drag_out {
                self.unpin(idx);
            } else {
                let item = &mut self.items[idx];
                item.x = self.drag_x - item.size*0.5;
                item.shift_velocity = 0.;
                item.displaced = true;
                self.cfg.pinned = self.items.iter().filter(|i| i.pinned() && !i.leaving).filter_map(|i| i.launch.clone()).collect();
                self.persist();
            }
            return None;
        }
        let (mx, my) = self.cursor();
        let outside = match self.edge() {
            DockEdge::Bottom => my < 0.0 || my > self.win_h + 2.0,
            DockEdge::Left | DockEdge::Right => mx < 0.0 || mx > self.win_w + 2.0 || my < 0.0 || my > self.win_h + 2.0,
        };
        if outside || self.item_at(self.along(mx, my)) != Some(idx) {
            return None;
        }
        // Shift+click on a running app: another window of it, as on the Windows taskbar
        if shift_down() && self.items[idx].is_app() && self.items[idx].running() {
            self.open_new_window(idx);
            return None;
        }
        if self.items[idx].folder && shift_down() {
            self.downloads_menu(idx);
            return None;
        }
        self.click(idx)
    }

    /// The pointer is on this icon, or on the plate beside it (where the context menu finds it too).
    fn hit_item(&self, i: usize, mx: f64, my: f64) -> bool {
        if self.items[i].size <= 0.5 {
            return false;
        }
        let (px, py, pw, ph) = self.plate_box();
        let (ix, iy) = self.icon_xy(self.items[i].x, self.items[i].size, 0.0);
        let on_icon = match self.edge() {
            DockEdge::Bottom => my >= iy - 4.0,
            DockEdge::Left => mx <= ix + self.items[i].size + 4.0,
            DockEdge::Right => mx >= ix - 4.0,
        };
        let on_plate = match self.edge() {
            DockEdge::Bottom => my >= py - 4.0 && my <= py + ph + 4.0,
            DockEdge::Left => mx >= px - 4.0 && mx <= px + pw + 4.0,
            DockEdge::Right => mx >= px - 4.0 && mx <= px + pw + 4.0,
        };
        on_icon || on_plate
    }

    /// The app under the pointer, on its icon or on the plate beside it (where the context menu finds it too).
    fn app_under_pointer(&self) -> Option<usize> {
        let (mx, my) = self.cursor();
        self.item_at(self.along(mx, my))
            .filter(|&i| self.hit_item(i, mx, my))
            .filter(|&i| self.items[i].is_app() && !self.items[i].leaving)
    }

    /// Another window of the app (middle click, Shift+click, "New Window" in its menu): its own new-window
    /// switch, the relaunch command its window names, or simply started again (shell::new_window). An app that
    /// is not running is just opened. The icon bounces until the window is there.
    fn open_new_window(&mut self, i: usize) {
        previews_hide();
        if !self.items[i].running() {
            self.launch_item(i);
            return;
        }
        let it = &mut self.items[i];
        let profile = it.profile_directory.clone().or_else(|| it.wins.iter().find_map(|w| w.profile_directory.clone()));
        let relaunch = it.wins.iter().find_map(|w| w.relaunch.clone());
        if shell::new_window(it.exe.as_deref(), it.launch.as_deref(), relaunch.as_deref(), profile.as_deref()) {
            it.launching = true;
            it.launch_started = Instant::now();
            it.wins_at_launch = it.wins.len();
        }
        self.wake();
    }

    /// Start an item that is not running. Its icon bounces until its window is there; a folder opens in
    /// Explorer and never gets a window of its own, so it hops once.
    fn launch_item(&mut self, i: usize) -> bool {
        let it = &mut self.items[i];
        let Some(l) = it.launch.clone() else { return false };
        shell::launch(&l);
        if it.folder {
            if self.cfg.launch_bounce {it.bounce_t = 0.001;}
        } else {
            it.launching = true;
            it.launch_started = Instant::now();
            it.wins_at_launch = 0;
        }
        self.wake();
        true
    }

    fn click(&mut self, i: usize) -> Option<Act> {
        self.wake();
        let it = &mut self.items[i];
        if it.trash {
            shell::launch(TRASH);
            return None;
        }
        if it.stack {
            self.downloads_menu(i);
            return None;
        }
        if it.batteries {
            self.batteries_menu(i);
            return None;
        }
        if it.launch.as_deref() == Some(APPS_ITEM) {
            return Some(Act::OpenLaunchpad);
        }
        // The normal window inventory omits apps hidden to their notification icon.
        // Check for stale visible-window entries too, before the next inventory tick.
        if let Some(spec) = it.launch.as_deref() {
            if crate::wechat::is_client(spec, it.exe.as_deref())
                && !it.wins.iter().any(|w| unsafe { IsWindowVisible(w.hwnd) }.as_bool())
            {
                if let Some(session) = crate::wechat::find(spec, it.exe.as_deref()) {
                    return Some(Act::RecallWeChat(session));
                }
            }
        }
        if !self.items[i].running() {
            self.launch_item(i);
            return None;
        }
        let it = &mut self.items[i];
        // the app the user was in, even if the dock itself somehow got focus
        if unsafe { windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState(0x12) } < 0 {
            let wins: Vec<_> = it.wins.iter().map(|w| w.hwnd).filter(|&h| !unsafe { IsIconic(h) }.as_bool()).collect();
            let fg = unsafe { GetForegroundWindow() };
            crate::genie::remember_hidden(&wins);
            if wins.contains(&fg) { return Some(Act::Minimize { fg, wins }); }
            // A covered app cannot be sampled from the foreground desktop.
            crate::genie::minimize_all(&wins);
            return None;
        }
        let mut fg = unsafe { GetForegroundWindow() };
        if shell::window_pid(fg) == std::process::id() {
            fg = self.last_app;
        }
        // a just-minimized last window can still be "foreground" while iconic: that one wants restoring
        if !unsafe { IsIconic(fg) }.as_bool() && it.wins.iter().any(|w| w.hwnd == fg) {
            // the app is in front and has more windows: the click goes to the next one, round and round (one
            // that is minimized comes out of the icon); "Minimize All" is in the menu
            if self.cfg.click_cycles && it.wins.len() >= 2 {
                let alive = |h: isize| unsafe { IsWindow(HWND(h as *mut _)) }.as_bool();
                if let Some(next) = next_in_ring(&it.ring, fg.0 as isize, alive).map(|h| HWND(h as *mut _)) {
                    if unsafe { IsIconic(next) }.as_bool() {
                        return Some(Act::Restore { front: next, minimized: vec![next] });
                    }
                    shell::activate(next);
                    return None;
                }
            }
            return Some(Act::DockClick { front: fg, wins: it.wins.iter().map(|w| w.hwnd).collect(), active: true });
        }
        let minimized: Vec<HWND> = it.wins.iter().map(|w| w.hwnd).filter(|&h| unsafe { IsIconic(h) }.as_bool()).collect();
        let front = minimized.first().copied().unwrap_or(it.wins[0].hwnd);
        Some(Act::DockClick { front, wins: it.wins.iter().map(|w| w.hwnd).collect(), active: false })
    }

    /// Screen rect (DIPs) of the dock icon that owns a window, for the genie to aim at.
    pub fn icon_rect_for(&mut self, hwnd: HWND) -> (f64, f64, f64, f64) {
        self.peek(1.4); // a hidden dock slides up to catch the window
        let b = self.b();
        match self.items.iter().find(|i| !i.leaving && i.wins.iter().any(|w| w.hwnd == hwnd)) {
            Some(it) => self.icon_screen(it.x, it.size),
            None => {
                let span = if self.edge().vertical() { self.win_h } else { self.win_w };
                self.icon_screen(span / 2.0 - b / 2.0, b)
            }
        }
    }

    fn unpin(&mut self, i: usize) {
        let Some(l) = self.items[i].launch.clone() else { return };
        self.cfg.pinned.retain(|p| !eq_ic(p, &l));
        self.persist();
        self.items[i].leaving = true;
        self.refresh(false);
    }

    /// Keep an app (shell:AppsFolder\… or a path) in the dock, at the end of the pinned ones.
    pub fn pin(&mut self, spec: &str) {
        if self.cfg.pinned.iter().any(|p| eq_ic(p, spec)) {
            return;
        }
        self.cfg.pinned.push(spec.to_string());
        self.persist();
        self.refresh(true);
        self.wake();
    }

    fn keep(&mut self, i: usize) {
        let Some(l) = self.items[i].launch.clone() else { return };
        self.cfg.pinned.push(l);
        self.persist();
        // it reappears as a pinned item right away, in the same spot of the running list's order
        self.items.remove(i);
        self.refresh(true);
    }

    fn context_menu(&mut self) -> Option<Act> {
        previews_hide();
        let (mx, my) = self.cursor();
        let idx = self.item_at(self.along(mx, my)).filter(|&i| self.hit_item(i, mx, my));
        let dpi = self.dpi;
        let mut p = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut p);
        }
        let (sx,sy)=self.slide_offset();
        if self.controls().and_then(|l|l.light_at(mx-sx,my-sy)).is_some_and(|v|v.0==0) {
            let (rows,ids)=crate::music::menu();
            if let Some(id)=self.popup(&rows,Anchor::Point(p.x,p.y),dpi).and_then(|i|ids.get(i).cloned()){
                crate::music::choose(id);
            }
            self.wake();
            return None;
        }
        enum Do {
            Hide,
            QuitDock,
            Profile,
            Settings,
            Launchpad,
            OpenTrash,
            EmptyTrash,
            Activate(HWND),
            Launch,
            NewWindow,
            ShowAll,
            MinimizeAll,
            Unpin,
            Keep,
            Explorer,
            QuitApp,
            CloseCurrent(HWND,u32),
            CloseTab(HWND, u32),
            HideStack,
            FolderStack,
            ForgetRecent,
            ToggleRecents,
            ToggleStack,
            ToggleBatteries,
            HideBatteries,
            BtSettings,
        }
        let mut entries: Vec<Entry> = Vec::new();
        let mut acts: Vec<Option<Do>> = Vec::new();
        let mut add = |e: Entry, d: Option<Do>| {
            entries.push(e);
            acts.push(d);
        };
        let anchor;
        match idx {
            None => {
                // the plate between icons (the divider on macOS): dock settings
                add(Entry::item(if self.cfg.auto_hide { "Turn Hiding Off" } else { "Turn Hiding On" }), Some(Do::Hide));
                add(Entry::Sep, None);
                add(Entry::item("Show Recent Apps").checked(self.cfg.show_recents), Some(Do::ToggleRecents));
                add(Entry::item("Show Downloads Stack").checked(self.cfg.downloads_stack), Some(Do::ToggleStack));
                add(Entry::item("Show Batteries").checked(self.cfg.dock_batteries), Some(Do::ToggleBatteries));
                add(Entry::Sep, None);
                add(Entry::item("Launchpad"), Some(Do::Launchpad));
                add(Entry::item("Dock Settings…"), Some(Do::Settings));
                if !self.cfg.menu_bar {
                    add(Entry::Sep, None);
                    add(Entry::item("Quit Dock"), Some(Do::QuitDock));
                }
                anchor = Anchor::Point(p.x, p.y);
            }
            Some(i) => {
                let it = &self.items[i];
                if it.stack {
                    add(Entry::item("Open Downloads"), Some(Do::Launch));
                    add(Entry::item("Remove from Dock"), Some(Do::HideStack));
                } else if it.batteries {
                    add(Entry::item("Bluetooth & devices…"), Some(Do::BtSettings));
                    add(Entry::item("Remove from Dock"), Some(Do::HideBatteries));
                } else if it.trash {
                    add(Entry::item("Open"), Some(Do::OpenTrash));
                    add(Entry::item("Empty Recycle Bin"), Some(Do::EmptyTrash));
                } else if it.launch.as_deref() == Some(APPS_ITEM) {
                    add(Entry::item("Open"), Some(Do::Launch));
                    add(Entry::Sep, None);
                    add(Entry::item("Dock Settings…"), Some(Do::Settings));
                    if it.pinned() {
                        add(Entry::item("Remove from Dock"), Some(Do::Unpin));
                    }
                } else {
                    for w in it.wins.iter().take(12) {
                        let t: String = if w.title.chars().count() > 48 { w.title.chars().take(47).chain(Some('…')).collect() } else { w.title.clone() };
                        add(Entry::named(t), Some(Do::Activate(w.hwnd)));
                    }
                    if it.running() {
                        add(Entry::Sep, None);
                    }
                    if it.running() {
                        add(Entry::item("New Window").gesture("Shift+Click"), Some(Do::NewWindow));
                        let target = it.wins.iter().find(|w| w.hwnd == self.last_app)
                            .or_else(|| it.wins.iter().find(|w| !unsafe { IsIconic(w.hwnd) }.as_bool()))
                            .or_else(|| it.wins.first());
                        if let Some(w) = target {
                            add(Entry::item("Close Current Window…"), Some(Do::CloseCurrent(w.hwnd,w.pid)));
                        }
                        if let Some(w) = target.filter(|w| w.exe.as_deref().or(it.exe.as_deref()).is_some_and(tab_app)) {
                            add(Entry::item("Close Current Tab").gesture("Ctrl+W"), Some(Do::CloseTab(w.hwnd, shell::window_pid(w.hwnd))));
                        }
                    } else if it.launch.is_some() {
                        add(Entry::item("Open"), Some(Do::Launch));
                    }
                    if it.folder {
                        add(Entry::item("Recent Items").gesture("Shift+Click"), Some(Do::FolderStack));
                    }
                    if it.wins.len() >= 2 {
                        add(Entry::item("Show All Windows"), Some(Do::ShowAll));
                        add(Entry::item("Minimize All"), Some(Do::MinimizeAll));

                        add(Entry::Sep, None);
                    }
                    if !it.pinned() && !it.running() && self.cfg.recent.iter().any(|r| r["Key"] == it.key.as_str()) {
                        add(Entry::item("Remove from Recents"), Some(Do::ForgetRecent));
                    }
                    if it.pinned() {
                        add(Entry::item("Remove from Dock"), Some(Do::Unpin));
                    } else if it.launch.is_some() {
                        add(Entry::item("Keep in Dock"), Some(Do::Keep));
                    }
                    if it.exe.as_ref().is_some_and(|e| std::path::Path::new(e).exists()) {
                        add(Entry::item("Show in Explorer"), Some(Do::Explorer));
                    }
                    add(Entry::Sep, None);
                    add(Entry::item("Dock Settings…"), Some(Do::Settings));
                    if it.running() {
                        add(Entry::Sep, None);
                        add(Entry::item(crate::i18n::fill("Quit {}…", &it.name)), Some(Do::QuitApp));
                    }
                }
                // inward from the icon: above a bottom dock, beside a side dock
                anchor = self.menu_anchor(i);
            }
        }
        add(Entry::Sep,None);
        add(Entry::item("仅显示此屏的运行窗口").checked(self.profile.local),Some(Do::Profile));
        let chosen = self.popup(&entries, anchor, dpi);
        self.wake();
        let d = chosen.and_then(|c| acts.get_mut(c).and_then(|a| a.take()))?;
        let i = idx.unwrap_or(0);
        match d {
            Do::Profile=>self.toggle_local_windows(),
            Do::Hide => self.set_auto_hide(!self.cfg.auto_hide),
            Do::QuitDock => if confirm_exit(self.hwnd) { return Some(Act::Quit); },
            Do::Settings => return Some(Act::OpenSettings),
            Do::Launchpad => return Some(Act::OpenLaunchpad),
            Do::OpenTrash => shell::launch(TRASH),
            Do::EmptyTrash => {
                unsafe {
                    let _ = SHEmptyRecycleBinW(HWND::default(), PCWSTR::null(), 0);
                }
                // the full ↔ empty icon arrives with the next refresh
                shell_tiles_stale();
            }
            Do::Activate(h) if unsafe { IsIconic(h) }.as_bool() => {
                return Some(Act::Restore { front: h, minimized: vec![h] });
            }
            Do::Activate(h) => shell::activate(h),
            Do::FolderStack => self.downloads_menu(i),
            Do::Launch => {
                if self.items[i].launch.as_deref() == Some(APPS_ITEM) {
                    return Some(Act::OpenLaunchpad);
                }
                if let Some(l) = self.items[i].launch.clone() {
                    if let Some(session) = crate::wechat::find(&l, self.items[i].exe.as_deref()) {
                        return Some(Act::RecallWeChat(session));
                    }
                    shell::launch(&l);
                }
            }
            Do::NewWindow => self.open_new_window(i),
            Do::ShowAll => {
                // the ones on screen come up together, in the order they are in; minimized ones follow out of the icon
                let wins: Vec<HWND> = self.items[i].wins.iter().map(|w| w.hwnd).collect();
                let iconic = |h: &HWND| unsafe { IsIconic(*h) }.as_bool();
                for h in wins.iter().rev().filter(|h| !iconic(h)) {
                    shell::raise(*h);
                }
                let minimized: Vec<HWND> = wins.iter().copied().filter(iconic).collect();
                let front = wins.iter().copied().find(|h| !iconic(h)).or(minimized.first().copied())?;
                if minimized.is_empty() {
                    shell::activate(front);
                    return None;
                }
                return Some(Act::Restore { front, minimized });
            }
            Do::MinimizeAll => {
                let wins: Vec<HWND> = self.items[i].wins.iter().map(|w| w.hwnd).collect();
                let front = self.last_app;
                if wins.contains(&front) && !unsafe { IsIconic(front) }.as_bool() {
                    // the app is in front: each window flies into the icon. The genie takes the front one's picture
                    // off the screen, so let the menu that was just over it get off the screen first
                    unsafe {
                        let _ = windows::Win32::Graphics::Dwm::DwmFlush();
                        let _ = windows::Win32::Graphics::Dwm::DwmFlush();
                    }
                    return Some(Act::Minimize { fg: front, wins });
                }
                crate::genie::minimize_all(&wins);
            }
            Do::Unpin => self.unpin(i),
            Do::Keep => self.keep(i),
            Do::Explorer => {
                if let Some(e) = self.items[i].exe.clone() {
                    shell::show_in_explorer(&e);
                }
            }
            Do::CloseTab(h, pid) => close_tab(h, pid),
            Do::CloseCurrent(h,pid) => {
                if let Some(w) = self.items[i].wins.iter().find(|w| w.hwnd==h && w.pid==pid) {
                    let question = shell::wide(&crate::i18n::fill("Close the window “{}”?",&w.title.chars().take(70).collect::<String>()));
                    if unsafe { MessageBoxW(self.hwnd, PCWSTR(question.as_ptr()), w!("Dock"),
                        MB_OKCANCEL | MB_ICONQUESTION | MB_TOPMOST | MB_DEFBUTTON2)==IDOK } {
                        request_close(self.hwnd, std::slice::from_ref(w));
                    }
                }
            }
            Do::QuitApp => {
                let it = &self.items[i];
                if confirm_close_all(self.hwnd, &it.name, it.wins.len()) {
                    request_close(self.hwnd, &it.wins);
                }
            }
            Do::ToggleRecents => {
                self.cfg.show_recents = !self.cfg.show_recents;
                self.persist();
                self.refresh(false);
            }
            Do::ToggleStack => {
                self.cfg.downloads_stack = !self.cfg.downloads_stack;
                self.persist();
                self.refresh(false);
            }
            Do::HideStack => {
                self.cfg.downloads_stack = false;
                self.persist();
                self.items[i].leaving = true;
                self.refresh(false);
            }
            Do::ToggleBatteries => {
                self.cfg.dock_batteries = !self.cfg.dock_batteries;
                self.persist();
                self.refresh(false);
            }
            Do::HideBatteries => {
                self.cfg.dock_batteries = false;
                self.persist();
                self.items[i].leaving = true;
                self.refresh(false);
            }
            Do::BtSettings => shell::launch("ms-settings:bluetooth"),
            Do::ForgetRecent => {
                let key = self.items[i].key.clone();
                self.cfg.recent.retain(|r| r["Key"] != key.as_str());
                self.persist();
                self.refresh(false);
            }
        }
        None
    }

    /// Take in what changed behind the plate; repaint only when the strip under it really changed.
    fn backdrop_tick(&mut self) {
        let (frames, layout) = std::mem::take(&mut self.bd_due);
        self.bd_last = self.clock.elapsed().as_secs_f64();
        let Some(b) = self.backdrop.as_mut().filter(|_| self.cfg.live_glass) else { return };
        if frames {
            b.handled(false);
        }
        if layout {
            b.handled(true);
            unsafe { SetTimer(self.hwnd, TIMER_BACKDROP_RECHECK, 100, None) };
        }
        // Explorer briefly uncovers unrelated windows while changing Z order.
        // Never create GPU capture sessions for these intermediate layouts.
        if crate::desktop_slide::active() && !b.has_pixels() {
            unsafe {SetTimer(self.hwnd,TIMER_BACKDROP_RECHECK,180,None);}
            return;
        }
        let ch = !self.hidden && b.update(b.region());
        if ch {
            self.backdrop_gen += 1;
            self.wake();
        }
    }

    fn recent_item(&mut self, r: &serde_json::Value) -> Item {
        let s = |k: &str| r[k].as_str().map(String::from);
        let key = s("Key").unwrap_or_default();
        let launch = s("Launch").unwrap_or_default();
        let (name, icon) = self.icons.get(&key).cloned().unwrap_or_else(|| {
            (s("Name").unwrap_or_default(), self.app_icon(&key, &launch, s("Exe").as_deref()))
        });
        self.icons.insert(key.clone(), (name.clone(), icon.clone()));
        let mut it = Item::new(key, name, icon, 0.0);
        it.aumid = s("Aumid");
        it.exe = s("Exe");
        it.launch = Some(launch);
        it
    }

    /// Show a dock menu with the hover label cleared first (it would show through behind the menu).
    fn popup(&mut self, entries: &[Entry], anchor: Anchor, dpi: f64) -> Option<usize> {
        self.menu_up = true;
        self.label_alpha = 0.0;
        self.frame();
        let chosen = menu::popup(self.hwnd, entries, anchor, dpi);
        self.menu_up = false;
        chosen
    }

    /// Files dropped on an icon: open them with that app, or put them in the Recycle Bin on the Trash.
    fn drop_files(&mut self, files: &[String], x: i32, y: i32) {
        self.wake();
        let (mx, my) = (x as f64 / self.dpi - self.win_x(), y as f64 / self.dpi - self.win_y());
        let Some(i) = self.item_at(self.along(mx, my)) else { return };
        let it = &mut self.items[i];
        if it.trash {
            crate::dropfiles::recycle(files);
            return;
        }
        if it.stack || it.batteries || it.folder || it.launch.as_deref() == Some(APPS_ITEM) {
            return;
        }
        let aumid = it.aumid.clone().or_else(|| {
            it.launch.as_deref().filter(|l| l.len() > 17 && l.is_char_boundary(17) && l[..17].eq_ignore_ascii_case("shell:AppsFolder\\")).map(|l| l[17..].to_string())
        });
        let target = it.exe.clone().or_else(|| it.launch.clone());
        crate::dropfiles::open_with(target.as_deref(), aumid.as_deref(), files);
        if !it.running() {
            it.launching = true;
        }
    }

    /// The Downloads stack: its newest files in a menu above the icon (macOS "List" view); click opens one.
    fn downloads_menu(&mut self, i: usize) {
        let Some(mut dir) = self.items[i].launch.clone() else { return };
        let mut parents = Vec::new();
        loop {
            // listed on a worker: the folder can be on a network share or a drive that just went away, and the UI thread
            // must not wait on that for more than a moment
            let (tx, rx) = std::sync::mpsc::channel();
            let d = dir.clone();
            static LISTING: std::sync::Mutex<()> = std::sync::Mutex::new(());
            let _ = std::thread::Builder::new().name("folder-stack".into()).spawn(move || {
                let Ok(_permit) = LISTING.try_lock() else { return };
                // Bound the live set even for a directory with millions of entries.
                use std::cmp::Reverse;
                let mut newest = std::collections::BinaryHeap::with_capacity(16);
                let Ok(rd) = std::fs::read_dir(&d) else { return };
                let start = Instant::now();
                for e in rd.flatten() {
                    if start.elapsed() > Duration::from_millis(170) { return; }
                    let name = e.file_name().to_string_lossy().into_owned();
                    if name.starts_with('.') || name.eq_ignore_ascii_case("desktop.ini") { continue; }
                    let Ok(md) = e.metadata() else { continue };
                    let Ok(t) = md.created().or_else(|_| md.modified()) else { continue };
                    newest.push(Reverse((t, name, e.path().to_string_lossy().into_owned(), md.is_dir())));
                    if newest.len() > 15 { newest.pop(); }
                }
                let files: Vec<_> = newest.into_sorted_vec().into_iter().map(|v| v.0).collect();
                let _ = tx.send(files);
            });
            let Ok(files) = rx.recv_timeout(Duration::from_millis(180)) else {
                shell::launch(&dir);
                return;
            };
            let mut entries: Vec<Entry> = files.iter().map(|f| {
                let t: String = if f.1.chars().count() > 44 { f.1.chars().take(43).chain(Some('…')).collect() } else { f.1.clone() };
                if f.3 { Entry::named(t).gesture("›") } else { Entry::named(t) }
            }).collect();
            if entries.is_empty() {
                entries.push(Entry::item("No files").enabled(false));
            }
            if !parents.is_empty() {
                entries.insert(0, Entry::item("Back").gesture("‹"));
            }
            entries.push(Entry::Sep);
            entries.push(Entry::item("Open in Explorer"));
            let anchor = self.menu_anchor(i);
            let n = entries.len();
            let chosen = self.popup(&entries, anchor, self.dpi);
            self.wake();
            let Some(c) = chosen else { return };
            if c == n - 1 { shell::launch(&dir); return; }
            if c == 0 && !parents.is_empty() {
                dir = parents.pop().unwrap();
                continue;
            }
            let Some(file) = files.get(c - usize::from(!parents.is_empty())) else { return };
            if !file.3 || parents.len() >= 16 {
                shell::launch(&file.2);
                return;
            }
            parents.push(dir);
            dir = file.2.clone();
        }
    }

    /// The Batteries tile was clicked: every device with its charge, like the macOS Batteries widget.
    fn batteries_menu(&mut self, i: usize) {
        let (devs, _) = crate::wireless::devices();
        let mut entries: Vec<Entry> = devs.iter().map(|d| Entry::named(d.name.clone()).gesture(&d.status())).collect();
        if entries.is_empty() {
            entries.push(Entry::item("No wireless devices found").enabled(false));
        }
        entries.push(Entry::Sep);
        entries.push(Entry::item("Bluetooth & devices…"));
        let anchor = self.menu_anchor(i);
        let n = entries.len();
        let chosen = self.popup(&entries, anchor, self.dpi);
        self.wake();
        if chosen == Some(n - 1) {
            shell::launch("ms-settings:bluetooth");
        }
    }

    /// Fetch item `i`'s icon again (after its override changed) and redraw.
    fn reload_icon(&mut self, i: usize) {
        let it = &self.items[i];
        let key = it.key.clone();
        let spec = it.launch.clone().or_else(|| it.exe.clone()).unwrap_or_default();
        let exe = it.exe.clone();
        let icon = self.app_icon(&key, &spec, exe.as_deref());
        if let Some(e) = self.icons.get_mut(&key) {
            e.1 = icon.clone();
        }
        self.items[i].icon = icon;
        self.drawn.clear();
        self.wake();
    }

    // -------------------------------------------------------------- frame

    pub fn frame(&mut self) {
        if self.hidden {
            self.awake = false;
            return;
        }
        if self.pressed.is_some() {
            self.track_drag();
        }
        let t = self.clock.elapsed().as_secs_f64();
        let dt = (t - self.last_t).clamp(0.0, 0.05);
        self.last_t = t;
        let now = Instant::now();

        let (b, gap, plate_h, mag) = (self.b(), self.gap(), self.plate_h(), self.profile.zoom.unwrap_or(self.cfg.magnify));
        let (mx, my) = self.cursor();
        let edge = self.edge();
        let side = edge.vertical();
        let span = if side { self.win_h } else { self.win_w };
        let pointer = self.along(mx, my);
        self.control_hover=self.control_at((mx,my));
        let pointer_panel=self.controls().filter(|_|self.hide<0.1 && !self.hidden && !self.dragging)
            .and_then(|l|{let (dx,dy)=self.slide_offset();l.light_at(mx-dx,my-dy)});
        self.panels.point(pointer_panel);
        let (sx,sy)=self.slide_offset();
        self.panels.proximity(self.controls().filter(|_|!self.cfg.reduce_motion && self.hide<0.1 && !self.hidden && !self.dragging),mx-sx,my-sy);
        self.panels.inside=self.hide<0.1 && !self.hidden && !self.dragging
            && self.controls().is_some_and(|l|l.over_song(mx-sx,my-sy));
        let plate_bottom = self.win_h - self.bottom_gap();
        let plate_top = plate_bottom - plate_h;
        let tallest = self.items.iter().map(|i| i.size).fold(b, f64::max);
        let (px0, _, pw0, _) = self.plate_box();
        let mut hovering = self.hide < 0.5 && pointer >= self.plate_left && pointer <= self.plate_left + self.plate_w && match edge {
            DockEdge::Bottom => my >= plate_bottom - icon_pad(edge) - tallest - 6.0 && my <= self.win_h + 2.0,
            DockEdge::Left => mx >= px0 - 6.0 && mx <= px0 + pw0 + tallest + 6.0,
            DockEdge::Right => mx >= px0 - tallest - 6.0 && mx <= px0 + pw0 + 6.0,
        };
        if self.dragging {
            hovering = match edge {
                DockEdge::Bottom => my >= plate_top - 70.0,
                DockEdge::Left => mx <= px0 + pw0 + 70.0,
                DockEdge::Right => mx >= px0 - 70.0,
            };
        }

        let cross = match edge { DockEdge::Bottom=>my, DockEdge::Left=>-mx, DockEdge::Right=>mx };
        let toward = (cross-self.last_cross.replace(cross).unwrap_or(cross))/dt.max(0.004);
        let boost = if self.hide>0. && !self.fullscreen { (toward/900.).clamp(0.,1.) } else {0.};
        let hide_omega = (20.0 + 10.0 * boost) * self.cfg.hide_speed.clamp(0.25, 4.0);
        let hide_step = (dt, hide_omega, if self.cfg.reduce_motion { 0.0 } else { (-dt * hide_omega).exp() });
        // up over a full-screen app, the dock slides away again like an auto-hiding one, whatever the setting
        let slides = self.cfg.auto_hide || self.fullscreen;
        let mut show = true;
        if slides {
            if hovering || self.panels.inside || self.control_hover.is_some() || self.control_press.is_some() || self.dragging || self.pressed.is_some() || self.at_bottom_edge() || previews_open() {
                self.last_near = now;
            }
            // linger a moment after the pointer leaves, like macOS
            show = (now < self.peek_until && !self.fullscreen) || now_secs(now, self.last_near) < self.cfg.hide_delay_ms / 1000.0;
            let hide_goal = if show { 0.0 } else { 1.0 };
            self.hide = if self.cfg.reduce_motion {
                self.hide_velocity = 0.0;
                hide_goal
            } else {
                glide(self.hide, hide_goal, &mut self.hide_velocity, hide_step).clamp(0.0, 1.0)
            };
        } else {
            self.hide = if self.cfg.reduce_motion {
                self.hide_velocity = 0.0;
                0.0
            } else {
                glide(self.hide, 0.0, &mut self.hide_velocity, hide_step).clamp(0.0, 1.0)
            };
        }

        // magnification targets come from the resting layout so they don't feed back on themselves
        let rest_w = self.width(|_| 1.0) + self.along_pad() * 2.0;
        let mut x = (span - rest_w) / 2.0 + self.along_pad();
        let r = (b + gap) * 3.;
        let mut shift = 0.0;
        let kp = self.cfg.ease(dt, 9.0, 1.0);
        let presence_step = (dt, 32., if self.cfg.reduce_motion {0.} else {(-dt*32.).exp()});
        let lit=hovering && !self.cfg.reduce_motion && !self.dragging;
        let light_goal=if lit {1.} else {0.};
        if self.cfg.reduce_motion {self.glint_power=0.;}
        self.glint_power=approach(self.glint_power,light_goal,1.-(-dt*if lit {34.}else{14.}).exp());
        let previous=self.sweep_from.take();
        let prev=previous.unwrap_or(pointer);
        let continuous=lit && previous.is_some() && (pointer-prev).abs()<r;
        let speed=self.cfg.magnify_speed.clamp(0.1,3.);
        if lit {
            self.sweep_from=Some(pointer);
            if continuous {
                let x=self.glint.unwrap_or(prev);
                self.glint=Some(track_center(x,&mut self.glint_velocity,prev,pointer,dt,86.*speed.sqrt()));
            } else {
                self.glint_velocity=0.;
                self.glint=Some(pointer);
            }
        } else if self.glint_power==0. {self.glint=None; self.glint_velocity=0.;}
        self.tracking_time=if continuous {(self.tracking_time+dt*speed).min(0.14)}else{0.};
        let fraction=self.tracking_time/0.14;
        let sync=fraction*fraction*(3.-2.*fraction);
        let focus=self.glint.unwrap_or(pointer);
        let sweep=if continuous {prev-pointer} else {0.};
        // Avoid text rasterization and rapidly switching labels during a pass.
        // Hit testing and clicks still use the actual cursor.
        self.label_hold=if !lit {0.} else if self.glint_velocity.abs()>b*5.5 {0.055}
            else {(self.label_hold-dt).max(0.)};
        let omega = if hovering { 58.0 } else { 34.0 } * speed;
        let step = (dt, omega, if self.cfg.reduce_motion { 0. } else { (-dt*omega).exp() });
        let steps=if sweep==0. {1} else {(dt*240.).ceil().clamp(1.,12.) as usize};
        let sub=dt/steps as f64;
        let substep=if steps==1 {step} else {(sub,omega,(-omega*sub).exp())};
        let mut settled = sweep==0. && !self.dragging && self.pressed.is_none()
            && self.glint_power==light_goal && (!lit || self.glint==Some(pointer));
        let fg = unsafe { GetForegroundWindow() };
        let fg_root = unsafe { GetAncestor(fg, GA_ROOTOWNER) };
        for it in &mut self.items {
            if it.sep_before {
                x += gap + 1.0;
            }
            let center = x + b * it.wide * it.presence / 2.0;
            x += (b * it.wide + gap) * it.presence;
            let mut target = 1.0;
            if hovering && it.wide <= 1.0 {
                target += (mag-1.)*wave(pointer-center,r);
            }
            // Split expansion around the pointer. Near the first and last
            // icon there are fewer neighbours to balance the extra width.
            shift += focus_offset(center - pointer, b, b + gap, target, it.presence);
            let scale=if it.wide<=1. && sync>=1. {
                let next = 1.+(mag-1.)*wave(focus-center,r);
                it.scale_velocity = ((next - it.scale) / dt.max(0.004)).clamp(-8.0, 8.0);
                next
            } else {
                let entering=if sweep!=0. && it.wide<=1. {
                    follow_wave(it.scale,&mut it.scale_velocity,pointer-center,sweep,r,mag-1.,steps,substep)
                } else {glide(it.scale,target,&mut it.scale_velocity,step)};
                if sync>0. && it.wide<=1. {
                    entering+(1.+(mag-1.)*wave(focus-center,r)-entering)*sync
                } else {entering}
            };
            it.scale=scale.clamp(1.,mag.max(1.));
            it.presence = glide(it.presence, if it.leaving {0.} else {1.},
                &mut it.presence_velocity, presence_step).clamp(0.,1.);
            if it.attention {
                // stop once the user goes to the app (or its windows are gone), or after a few bounces like macOS
                // does for a request, unless set to keep going until the app is opened (#32)
                let timed_out = !self.cfg.attention_repeat && it.attention_started.elapsed().as_secs_f64() > ATTENTION_CYCLE * 5.0;
                // a dialog of the app in front counts as the app (it is left out of `wins`)
                if it.wins.is_empty() || it.wins.iter().any(|w| w.hwnd == fg || w.hwnd == fg_root) || timed_out {
                    it.attention = false;
                }
            }
            if it.scale != target || (it.presence != if it.leaving {0.} else {1.}) || (it.launching && self.cfg.launch_bounce) || it.attention || it.bounce_t > 0.0 {
                settled = false;
            }
        }
        self.items.retain(|i| !(i.leaving && i.presence < 0.008));

        let content_w = self.width(|i| i.scale);
        self.plate_w = content_w + self.along_pad() * 2.0;
        let margin = (span - self.plate_w) / 2.0;
        let room = margin.max(0.0).min(b * 0.65);
        let goal = shift.clamp(-room, room);
        self.focus_shift = glide(self.focus_shift, goal, &mut self.focus_velocity, step).clamp(-room, room);
        settled &= self.focus_shift == goal;
        self.plate_left = margin + self.focus_shift;
        // A temporary change in magnification must not drop the player subscription.
        let wants_music=!self.edge().vertical() && !self.fullscreen && self.win_w>=360.;
        self.panels.sync(self.hwnd,wants_music);
        let animate_music=!self.cfg.reduce_motion && !self.hidden && self.hide<0.1
            && self.controls().is_some_and(|l|l.wave_visible())
            && self.panels.media.as_ref().is_some_and(|s|s.playing);
        self.music_clock(animate_music);
        let beat=if animate_music {(t*16.) as u64}else{0};
        self.panels.beat=beat;
        settled &= !self.panels.advance(dt as f32,self.control_hover,self.control_press,self.cfg.reduce_motion);

        // place icons left to right
        let dots_on = self.cfg.window_dots;
        self.hovered = None;
        self.seps.clear();
        let mut x = self.plate_left + self.along_pad();
        for (idx, it) in self.items.iter_mut().enumerate() {
            if it.sep_before {
                self.seps.push(x + 0.5);
                x += gap + 1.0;
            }
            let size = b * it.scale * it.presence;
            it.slot_x = x;
            if it.displaced {
                it.x = if self.cfg.reduce_motion { it.shift_velocity = 0.; x }
                       else { spring_slot(it.x, x, &mut it.shift_velocity, dt) };
                it.displaced = it.x != x || it.shift_velocity.abs() >= 1.;
                settled &= !it.displaced;
            } else { it.x = x; }
            it.size = size;
            if it.attention || it.attention_bounce {
                let prev = it.bounce_t % ATTENTION_CYCLE;
                it.bounce_t += dt;
                it.attention_bounce = true;
                let cur = it.bounce_t % ATTENTION_CYCLE;
                if !it.attention && cur < prev {
                    it.bounce_t = 0.0;
                    it.attention_bounce = false;
                }
            } else if (it.launching && self.cfg.launch_bounce) || it.bounce_t > 0.0 {
                let prev = it.bounce_t % LAUNCH_PERIOD;
                // Once the window appears finish the current arc, without another hop.
                it.bounce_t += dt * if it.launching || it.folder { 1. } else { 1.45 };
                let cur = it.bounce_t % LAUNCH_PERIOD;
                if !it.launching && cur < prev {
                    it.bounce_t = 0.0;
                }
            }
            let want = if it.running() { 1.0 } else { 0.0 };
            it.dot = approach(it.dot, want, kp);
            if it.dot != want {
                settled = false;
            }
            let dots = if dots_on { it.wins.len().clamp(1, MAX_DOTS) as f64 } else { 1.0 };
            it.dots = approach(it.dots, dots, kp);
            if it.dots != dots {
                settled = false;
            }
            if hovering && !self.dragging && pointer >= x - gap / 2.0 && pointer < x + size * it.wide + gap / 2.0 {
                self.hovered = Some(idx);
            }
            x += (b * it.scale * it.wide + gap) * it.presence;
        }

        if self.drag_files {
            // where dropped files can go, in screen px (magnified icons rise above the plate)
            use crate::dropfiles::Zone;
            let (d, wx, wy) = (self.dpi, self.win_x(), self.win_y());
            let (ox, oy) = self.slide_offset();
            let (px, py, pw, ph) = self.plate_box();
            let edge = self.edge();
            let outer = match edge {
                DockEdge::Bottom => py + ph,
                DockEdge::Left => px,
                DockEdge::Right => px + pw,
            };
            let win_h = self.win_h;
            let zones = self.items.iter()
                .filter(|it| !it.leaving && !it.stack && !it.folder && (it.trash || it.launch.is_some() || it.exe.is_some() || it.aumid.is_some()))
                .map(|it| {
                    let g = gap / 2.0;
                    let cross = crate::config::icon_cross(edge, outer, icon_pad(edge), it.size, 0.0);
                    let (ix, iy) = match edge {
                        DockEdge::Bottom => (it.x, cross),
                        DockEdge::Left | DockEdge::Right => (cross, it.x),
                    };
                    let (l, t, r, btm) = match edge {
                        DockEdge::Bottom => (it.x - g, iy - 8.0, it.x + it.size + g, win_h),
                        DockEdge::Left => (px, it.x - g, ix + it.size + 8.0, it.x + it.size + g),
                        DockEdge::Right => (ix - 8.0, it.x - g, px + pw, it.x + it.size + g),
                    };
                    (
                        ((wx + l + ox) * d).round() as i32,
                        ((wy + t + oy) * d).round() as i32,
                        ((wx + r + ox) * d).round() as i32,
                        ((wy + btm + oy) * d).round() as i32,
                        if it.trash { Zone::Trash } else { Zone::Open },
                    )
                })
                .collect();
            crate::dropfiles::set_zones(self.hwnd, zones);
        }

        if self.cfg.attention_repeat && self.items.iter().any(|i| i.attention) {
            self.peek(ATTENTION_CYCLE); // an auto-hidden dock stays up while an app waits, not bouncing out of sight
        }
        if self.drag_files {
            self.spring_tick(); // no fan while files are held: they could not be dropped on it
        } else {
            self.spring = None;
            self.fan_tick(plate_bottom);
        }
        self.snow.weather(self.cfg.snowing() && !side,
            !side && !self.cfg.reduce_motion && self.cfg.precipitation=="weather",now);
        if self.cfg.snowing() && !side {
            let p = crate::dock_snow::Plate { left: self.plate_left as f32, top: plate_top as f32, width: self.plate_w as f32, radius: plate_radius(edge) as f32 };
            let near = mx >= self.plate_left - 24.0 && mx <= self.plate_left + self.plate_w + 24.0 && my >= plate_top - 40.0 && my <= self.win_h + 2.0;
            if near && self.hide < 0.5 && !self.dragging && self.pressed.is_none() {
                self.snow.brush(mx as f32, my as f32, p);
            } else {
                self.snow.pointer_left();
            }
            self.snow.step(dt as f32, self.win_h as f32, now);
            if self.snow.falling() {
                settled = false;
            }
        }
        // growing back runs on a slow timer, so the dock can sleep in between
        let grow = self.snow.melting || (self.cfg.snowing() && !side && self.snow.growing());
        if grow != self.snow.timer {
            self.snow.timer = grow;
            unsafe {
                if grow {
                    SetTimer(self.hwnd, TIMER_SNOW, crate::dock_snow::GROW_MS, None);
                } else {
                    let _ = KillTimer(self.hwnd, TIMER_SNOW);
                }
            }
        }
        let want = if self.hovered.is_some() && self.label_hold==0. && !self.menu_up && !previews_open() { 1.0 } else { 0.0 };
        if let Some(i) = self.hovered.filter(|_| self.label_hold == 0.0) {
            let item = &self.items[i];
            let name = if item.key == "trash" || item.key == "downloads" || item.launch.as_deref() == Some(APPS_ITEM) {
                crate::i18n::t(&item.name)
            } else {
                &item.name
            };
            if self.label.as_ref().map(|l| l.0.as_str()) != Some(name) {
                let font = Font { face: gfx::ui_face(), px: (14.0 * self.dpi).round() as i32, weight: 400 };
                self.label = gfx::smooth_text(name, font).map(|p| (name.to_string(), p));
            }
            if let Some((_, txt)) = &self.label {
                let it = &self.items[i];
                let (lw, lh) = (txt.width() as f64 / self.dpi + 22.0, txt.height() as f64 / self.dpi + 10.0);
                let (ix, iy) = self.icon_xy(it.x, it.size, 0.0);
                let (tx, ty) = match edge {
                    DockEdge::Bottom => (
                        (it.x + it.size * it.wide / 2.0 - lw / 2.0).clamp(4.0, (self.win_w - lw - 4.0).max(4.0)),
                        iy - lh - 10.0,
                    ),
                    DockEdge::Left => (
                        (ix + it.size + 10.0).min((self.win_w - lw - 4.0).max(4.0)),
                        (it.x + it.size / 2.0 - lh / 2.0).clamp(4.0, (self.win_h - lh - 4.0).max(4.0)),
                    ),
                    DockEdge::Right => (
                        (ix - lw - 10.0).max(4.0),
                        (it.x + it.size / 2.0 - lh / 2.0).clamp(4.0, (self.win_h - lh - 4.0).max(4.0)),
                    ),
                };
                if self.label_alpha <= 0.05 || self.cfg.reduce_motion || self.label_at.2 == 0.0 {
                    self.label_at = (tx, ty, lw, lh);
                    self.label_vel = (0.0, 0.0);
                } else {
                    let lstep = (dt, 38.0, (-dt * 38.0).exp());
                    self.label_at.0 = glide(self.label_at.0, tx, &mut self.label_vel.0, lstep);
                    self.label_at.1 = glide(self.label_at.1, ty, &mut self.label_vel.1, lstep);
                    self.label_at.2 = lw;
                    self.label_at.3 = lh;
                    if self.label_at.0 != tx || self.label_at.1 != ty {
                        settled = false;
                    }
                }
            }
        }
        self.label_alpha = approach(self.label_alpha, want, 1.0 - (-dt * 22.0).exp());
        if self.label_alpha != want {
            settled = false;
        }

        self.render(plate_top, plate_bottom);

        // slid all the way out under a full-screen app: the window goes too, so nothing of ours is left over it
        if self.fullscreen && !show && self.hide >= 1.0 {
            self.conceal();
            return;
        }
        // nothing moving and the pointer is away: stop ticking until something wakes us
        let peeking = now < self.peek_until && !self.fullscreen;
        let hide_target = if slides && !peeking && now_secs(now, self.last_near) >= self.cfg.hide_delay_ms / 1000.0 { 1.0 } else { 0.0 };
        if settled && self.hide == hide_target && self.hide_velocity == 0.0 && !hovering && self.items.iter().all(|i| !i.leaving) {
            self.awake = false; // sleep in GetMessage until the pointer, a timer or a launch wakes us
            // No live window below this dock: the compositor already owns the
            // result. Discard full-width planes, keeping the small optical layer.
            if !self.panels.beat_timer && (!self.cfg.live_glass || !self.backdrop.as_ref().is_some_and(|b| b.has_pixels())) {
                self.surface = None;
                self.over = None;
                self.shadow_layer = None;
                self.behind = None;
                self.wall_strip = None;
            }
        }
    }

    /// Spring loading, as the Windows taskbar and macOS do: files held over a running app's icon for a moment
    /// bring its front window up (out of the icon if minimized), so they can be dropped into it. Raised, not
    /// activated: the drag's source keeps the focus until the drop. Once per stay on the icon.
    fn spring_tick(&mut self) {
        let cand = self.hovered.filter(|&i| !self.items[i].leaving && !self.items[i].wins.is_empty());
        let Some(i) = cand else {
            self.spring = None;
            return;
        };
        let key = self.items[i].key.clone();
        match &mut self.spring {
            Some((k, since, done)) if *k == key => {
                if *done || since.elapsed().as_secs_f64() < SPRING_DWELL {
                    return;
                }
                *done = true;
            }
            _ => {
                self.spring = Some((key, Instant::now(), false));
                return;
            }
        }
        // the app's windows are in z-order: the first one on screen, else the last one used
        let wins = &self.items[i].wins;
        let h = wins.iter().find(|w| unsafe { !IsIconic(w.hwnd).as_bool() }).unwrap_or(&wins[0]).hwnd;
        shell::bring_up(h); // restores a minimized one too, without activating it
    }

    /// Rest on an app with two or more windows and they fan out above its icon (once per visit).
    fn fan_tick(&mut self, _plate_bottom: f64) {
        let cand = self
            .hovered
            .filter(|_| self.cfg.window_fan && !self.menu_up && !self.dragging && self.pressed.is_none() && self.hide < 0.05)
            .filter(|&i| !self.items[i].leaving && self.items[i].wins.len() >= 2);
        let Some(i) = cand else {
            self.fan_hover = None;
            return;
        };
        let key = self.items[i].key.clone();
        match &mut self.fan_hover {
            Some((k, since, done)) if *k == key => {
                if *done || since.elapsed().as_secs_f64() < FAN_DWELL {
                    return;
                }
                *done = true;
            }
            _ => {
                self.fan_hover = Some((key, Instant::now(), false));
                return;
            }
        }
        let it = &self.items[i];
        // the picker, unless its thread is not running (then the fan, rather than nothing)
        let picker = self.cfg.window_preview != "fan" && crate::picker::running();
        if if picker { crate::picker::open_for(&it.key) } else { crate::fan::open_for(&it.key) } {
            return;
        }
        let d = self.dpi;
        let (sx, sy, w, h) = self.icon_screen(it.x, it.size);
        let (ox, oy) = self.slide_offset();
        let anchor = windows::Win32::Foundation::RECT {
            left: ((sx + ox) * d).round() as i32,
            top: ((sy + oy) * d).round() as i32,
            right: ((sx + ox + w) * d).round() as i32,
            bottom: ((sy + oy + h) * d).round() as i32,
        };
        let mut wins: Vec<(isize, String)> = it.wins.iter().map(|w| (w.hwnd.0 as isize, w.title.clone())).collect();
        if picker {
            // in the order the windows turned up, so each keeps its place from one look to the next
            wins.sort_by_key(|w| it.ring.iter().position(|h| *h == w.0).unwrap_or(usize::MAX));
        }
        let request = crate::fan::Request {
            key: it.key.clone(),
            wins,
            icon: it.icon.as_deref().cloned(),
            anchor,
            monitor: self.display.rect,
            scale: d as f32,
            motion: !self.cfg.reduce_motion,
            dock: self.hwnd.0 as isize,
            side: match self.edge() {
                DockEdge::Left => 1,
                DockEdge::Right => -1,
                DockEdge::Bottom => 0,
            },
        };
        if picker {
            crate::fan::hide();
            crate::picker::show(request);
        } else {
            crate::picker::hide();
            crate::fan::show(request);
        }
    }

    fn fill_frame_key(&mut self, plate_top: f64, plate_bottom: f64, win_x: f64, win_y: f64, slide: f64, px: (u32, u32)) {
        let f = |v: f64| v.to_bits();
        let k = &mut self.frame_key_buf;
        k.clear();
        k.extend([
            px.0 as u64, px.1 as u64, f(win_x), f(win_y), f(slide), f(plate_top), f(plate_bottom), f(self.plate_left),
            self.glint.map_or(u64::MAX,f), f(self.glint_power), f(self.plate_w), f(self.seps.iter().sum::<f64>() + self.seps.len() as f64 * 1e5), f(self.label_alpha), f(self.label_at.0), f(self.label_at.1),
            self.hovered.map_or(u64::MAX, |h| h as u64),
            self.label.as_ref().map_or(0, |l| l.1.data().as_ptr() as u64),
            self.frost.as_ref().map_or(0, |p| p.data().as_ptr() as u64),
            self.dragging as u64 | (self.drag_out as u64) << 1, f(self.drag_x),
        ]);
        for it in &self.items {
            let pressed = self.pressed.as_deref() == Some(it.key.as_str());
            k.extend([
                f(it.x), f(it.size), f(it.presence), f(it.dot), f(it.dots), f(it.bounce_t),
                it.attention_bounce as u64 | (pressed as u64) << 1 | (it.badge as u64) << 2,
                it.icon.as_ref().map_or(0, |i| Rc::as_ptr(i) as u64),
                it.badge_text.as_ref().map_or(0, |t| t.1.data().as_ptr() as u64),
            ]);
        }

        k.push(self.panels.track);

        k.push(self.fullscreen as u64);
        k.push((self.cfg.snowing() || self.snow.melting) as u64);
        k.push(self.snow.gen);
        // A colour change or a transfer across a gap redraws glass, not icons.
        k.push(u32::from_le_bytes(self.panels.ambient()) as u64);
        k.extend(self.panels.edge_light().map(|v|(v*128.).round() as u64));
        // Keep the beat separate from user interaction in the control cache.
        k.push(self.panels.revision.wrapping_mul(0x9E3779B97F4A7C15).wrapping_add(self.panels.beat));
        k.push(self.snow.flight);
        k.push(self.backdrop_gen); // Last six values do not affect the cached icons.
    }

    fn width(&self, scale: impl Fn(&Item) -> f64) -> f64 {
        let (b, gap) = (self.b(), self.gap());
        let mut w = 0.0;
        for it in &self.items {
            if it.sep_before {
                w += gap + 1.0;
            }
            w += (b * scale(it) * it.wide + gap) * it.presence;
        }
        (w - gap).max(0.0)
    }

    fn render(&mut self, plate_top: f64, plate_bottom: f64) {
        let dpi = self.dpi;
        let (pw, ph) = ((self.win_w * dpi).round() as u32, (self.win_h * dpi).round() as u32);
        // badge numbers, rasterized at the largest size they get drawn at
        let b = self.b();
        let badge_h = b * 0.38;
        let badge_px = (badge_h * 0.64 * dpi * self.profile.zoom.unwrap_or(self.cfg.magnify)).round() as i32;
        for it in &mut self.items {
            if it.badge > 0 && it.badge_text.as_ref().map(|t| t.0) != Some(it.badge) {
                let s = if it.badge > 999 { "999+".to_string() } else { it.badge.to_string() };
                it.badge_text = gfx::text_ex(&s, Font { face: gfx::ui_face(), px: badge_px.max(6), weight: 600 }, (255, 255, 255)).map(|p| (it.badge, p));
            }
        }

        let (win_x, win_y) = (self.win_x(), self.win_y());
        let slide = self.slide();
        let pressed_key = self.pressed.clone();

        // Re-rendering the plate costs ~10 ms of CPU on battery; when nothing it depends on has changed
        // (pointer resting on the dock, or the dock awake only because something else animates), skip it.
        self.fill_frame_key(plate_top, plate_bottom, win_x, win_y, slide, (pw, ph));
        if !self.drawn.is_empty() && self.frame_key_buf == self.drawn {
            return;
        }
        // only what is behind the plate changed: keep the icon layer, redraw just the glass under it
        let key_len = self.frame_key_buf.len();
        let mut only_backdrop = self.over.is_some() && key_len == self.drawn.len() && self.frame_key_buf[..key_len - 6] == self.drawn[..key_len - 6];
        if self.surface.as_ref().map(|s| (s.w,s.h))!=Some((pw,ph)){
            self.surface=Surface::new(pw.max(1),ph.max(1));
            if self.surface.is_none(){self.drawn.clear();return;}
        }
        let rev=key_len-3;
        if self.drawn.len()==key_len && self.drawn[..rev]==self.frame_key_buf[..rev]
            && self.drawn[rev+1..]==self.frame_key_buf[rev+1..] && !self.cfg.snowing() && !self.snow.melting
            && self.hide==0. && self.hovered.is_none() && self.label_alpha==0. {
            if let (Some(layout),Some(sf))=(self.controls(),self.surface.as_mut()) {
                let scene=self.behind.as_ref().map(|c|(&c.3,(win_x*dpi).round() as f32-c.0.left as f32,
                    (win_y*dpi).round() as f32-c.0.top as f32));
                if self.panels.refresh_controls(layout,sf,self.hwnd,dpi as f32,scene,self.backdrop_gen,self.cfg.dock_tint_rgba(self.system_dark)) {
                    std::mem::swap(&mut self.drawn, &mut self.frame_key_buf);
                    return;
                }
            }
        }
        self.last_paint = Instant::now();
        std::mem::swap(&mut self.drawn, &mut self.frame_key_buf);
        let edge = self.edge();
        let vertical = edge.vertical();
        let (sox, soy) = self.slide_offset();
        let (plx, ply, plw, plh) = self.plate_box();
        let icon_at = |along: f64, size: f64, bounce: f64| {
            let outer = match edge {
                DockEdge::Bottom => ply + plh,
                DockEdge::Left => plx,
                DockEdge::Right => plx + plw,
            };
            let cross = crate::config::icon_cross(edge, outer, icon_pad(edge), size, bounce);
            match edge {
                DockEdge::Bottom => (along, cross),
                DockEdge::Left | DockEdge::Right => (cross, along),
            }
        };
        let controls=self.controls();
        let Some(surface) = self.surface.as_mut() else { return };
        let mut pm = surface.pixmap();
        pm.fill(Color::TRANSPARENT);

        let base = Transform::from_scale(dpi as f32, dpi as f32).pre_translate(sox as f32, soy as f32);
        let (pl, pt, pwid, phgt) = (plx as f32, ply as f32, plw as f32, plh as f32);
        let radius=plate_radius(edge) as f32;
        let plate = gfx::rrect(pl, pt, pwid, phgt, radius);
        // colours are (b, g, r, a): the surface is BGRA
        let white = |a: u8| Color::from_rgba8(255, 255, 255, a);

        if let Some(plate) = &plate {
            // Soft drop shadow: 6 stacked outer rings cached by plate dimensions so sliding/backdrop frames skip path tessellation.
            let d = dpi as f32;
            let g_step = if vertical { 0.95f32 } else { 1.18f32 };
            let pad = (6.0 * g_step + 3.0).ceil();
            let skey = [
                glass_key_px(pwid * d),
                glass_key_px(phgt * d),
                (radius * d * 4.0).round() as u32,
                (((d * 100.0).round() as u32) << 1) | (vertical as u32),
            ];
            if self.shadow_layer.as_ref().is_none_or(|s| s.0 != skey) {
                let sw = ((pwid + pad * 2.0) * d).ceil().max(1.0) as u32;
                let sh = ((phgt + pad * 2.0) * d).ceil().max(1.0) as u32;
                self.shadow_layer = Pixmap::new(sw, sh).and_then(|mut sp| {
                    let local_plate = gfx::rrect(pad, pad, pwid, phgt, radius)?;
                    let local_tf = Transform::from_scale(d, d);
                    for i in 1..=6 {
                        let g = i as f32 * g_step;
                        let ring = gfx::rrect(pad - g, pad - g + 1.5, pwid + g * 2.0, phgt + g * 2.0, radius + g).map(|outer| {
                            let mut pb = PathBuilder::new();
                            pb.push_path(&outer);
                            pb.push_path(&local_plate);
                            pb.finish()
                        });
                        if let Some(p) = ring.flatten() {
                            let mut paint = Paint::default();
                            paint.anti_alias = true;
                            paint.set_color(Color::from_rgba8(0, 0, 0, ((8 - i) as f32 * if vertical { 1. } else { 1.65 }).round() as u8));
                            sp.fill_path(&p, &paint, FillRule::EvenOdd, local_tf, None);
                        }
                    }
                    Some((skey, sp, (pad * d).round() as i32, (pad * d).round() as i32))
                });
            }
            if let Some((_, sp, px_pad, py_pad)) = &self.shadow_layer {
                gfx::blit_over(&mut pm, sp, ((pl + sox as f32) * d).round() as i32 - *px_pad, ((pt + soy as f32) * d).round() as i32 - *py_pad);
            }
            // what is behind the plate, in screen px: the wallpaper, then every app window there, live
            let (rl, rt, rr, rb) = match edge {
                DockEdge::Bottom => (win_x, win_y + if self.panels.lift()>0. {0.}else{ply}, win_x + self.win_w, win_y + ply + plh),
                DockEdge::Left | DockEdge::Right => (win_x + plx, win_y + ply, win_x + plx + plw, win_y + ply + plh),
            };
            let region = windows::Win32::Foundation::RECT {
                left: (rl * dpi).floor() as i32,
                top: (rt * dpi).floor() as i32,
                right: (rr * dpi).ceil() as i32,
                bottom: (rb * dpi).ceil() as i32,
            };
            let glass_id = self.glass.as_ref().map_or(0, |g| g.data().as_ptr() as usize);
            let cached = self.behind.as_ref().is_some_and(|c| c.0 == region && c.1 == self.backdrop_gen && c.2 == glass_id)
                && self.backdrop.as_ref().filter(|_| self.cfg.live_glass).is_none_or(|b| b.region() == region);
            if !cached {
                self.behind = None;
            }
            let fresh = if cached { None } else { self.glass.as_ref().and_then(|g| {
                if self.wall_strip.as_ref().is_none_or(|w| w.0 != region || w.1 != glass_id) {
                    let mut strip = Pixmap::new((region.right - region.left).max(1) as u32, (region.bottom - region.top).max(1) as u32)?;
                    let (sx,sy,ox,oy)=self.glass_map;
                    strip.draw_pixmap(
                        0, 0, g.as_ref(), &PixmapPaint { quality: FilterQuality::Bilinear, ..Default::default() },
                        Transform::from_scale(sx, sy).post_translate((self.display.rect.left - region.left) as f32+ox, (self.display.rect.top - region.top) as f32+oy), None,
                    );
                    self.wall_strip = Some((region, glass_id, strip));
                }
                let mut comp = self.wall_strip.as_ref()?.2.clone();
                if let Some(b) = self.backdrop.as_mut().filter(|_| self.cfg.live_glass) {
                    if self.hidden {
                        b.clear();
                    } else {
                        if region != b.region() {
                            if crate::desktop_slide::active() && !b.has_pixels() {
                                unsafe {SetTimer(self.hwnd,TIMER_BACKDROP_RECHECK,180,None);}
                            }else{
                                b.update(region);
                            }
                        }
                        b.draw(region, &mut comp);
                    }
                }
                // Use one stable low-pass filter across wallpaper and window layers.
                gfx::blur(&mut comp,(5.0*dpi as f32).clamp(4.,10.));
                Some(comp)
            }) };
            if let Some(c) = fresh {
                self.behind = Some((region, self.backdrop_gen, glass_id, c));
            }
            let d = dpi as f32;
            let gkey = [
                glass_key_px((pl + sox as f32) * d), glass_key_px((pt + soy as f32) * d), glass_key_px(pwid * d), glass_key_px(phgt * d),
                glass_key_px(win_x as f32 * d) ^ glass_key_px(win_y as f32 * d).rotate_left(16), (self.backdrop_gen as u32) ^ (glass_id as u32),
            ];
            if !cached || !fresh_used(&self.glass_layer, &gkey) {
                self.glass_layer = self.behind.as_ref().map(|c| &c.3).and_then(|g| {
                    gfx::dock_glass(
                        g, (pl + sox as f32) * d, (pt + soy as f32) * d, pwid * d, phgt * d, radius * d, gfx::dock_band(phgt.min(pwid)) * d,
                        ((win_x * dpi) as f32, (win_y * dpi) as f32), (region.left as f32, region.top as f32),
                    )
                }).map(|(mut p, x, y)| {
                    gfx::finish_dock(&mut p,(pt+soy as f32)*d-y as f32,phgt*d);
                    if !vertical {controls::transmit(&mut p);}
                    (gkey, p, x, y)
                });
            }
            let glass = self.glass_layer.as_ref();
            if let Some((_, layer, gx, gy)) = glass {
                gfx::blit_over(&mut pm, layer, *gx, *gy);
                if let Some(x)=self.glint.filter(|_|!vertical && !self.cfg.reduce_motion) {
                    gfx::moving_lens(&mut pm,layer,(*gx,*gy),(((x+sox)*dpi) as f32,(pt+soy as f32+phgt*0.43)*d),
                        ((pl+sox as f32)*d,(pt+soy as f32)*d,pwid*d,phgt*d),d,self.glint_power as f32);
                }
            } else if let Some(fr) = &self.frost {
                let (fx, fy) = ((self.screen_w / fr.width() as f64) as f32, (self.screen_h / fr.height() as f64) as f32);
                let mut paint = Paint::default();
                paint.anti_alias = true;
                paint.shader = Pattern::new(
                    fr.as_ref(), SpreadMode::Pad, FilterQuality::Bilinear, 1.0,
                    Transform::from_scale(fx, fy).post_translate((self.display.rect.left as f64 / dpi - win_x - sox) as f32, (self.display.rect.top as f64 / dpi - win_y - soy) as f32),
                );
                pm.fill_path(plate, &paint, FillRule::Winding, base, None);
            }
            // the tint the user picked (Settings → Dock → Glass tint); none by default: clear glass as in 0.7.0
            if let Some((r, g, b, a)) = self.cfg.dock_tint_rgba(self.system_dark) {
                let mut paint = Paint::default();
                paint.anti_alias = true;
                paint.set_color(Color::from_rgba8(b, g, r, a)); // the surface is BGRA
                pm.fill_path(plate, &paint, FillRule::Winding, base, None);
            }
        }
        // The cached lens already contains its sky reflection. Only frost needs this pass.
        if let Some(shape)=plate.as_ref().filter(|_| self.glass_layer.is_none()) {
            if let Some(shader)=tiny_skia::LinearGradient::new(
                tiny_skia::Point::from_xy(pl,pt),tiny_skia::Point::from_xy(pl,pt+phgt),
                vec![tiny_skia::GradientStop::new(0.,Color::from_rgba8(255,255,255,51)),
                     tiny_skia::GradientStop::new(0.22,Color::from_rgba8(255,251,240,18)),
                     tiny_skia::GradientStop::new(0.74,Color::TRANSPARENT),
                     tiny_skia::GradientStop::new(1.,Color::from_rgba8(237,223,215,28))],
                tiny_skia::SpreadMode::Pad,Transform::identity()) {
                pm.fill_path(shape,&Paint{shader,anti_alias:true,..Default::default()},FillRule::Winding,base,None);
            }
        }
        // Avoid a second reflection over the refracted bottom lens.
        if !self.cfg.reduce_motion && (vertical || self.glass_layer.is_none()) {
            let mut weight = 0.;
            let mut center = 0.;
            for item in &self.items {
                let w = (item.scale-1.).powi(2)*item.presence;
                weight += w;
                center += (item.x + item.size*0.5)*w;
            }
            if let Some(cursor)=self.glint {
                let bias=(0.28+weight*0.42)*self.glint_power;
                center+=cursor*bias;
                weight+=bias;
            }
            if weight > 0.0001 {
                let (along, start, span, rim) = match edge {
                    DockEdge::Bottom => (sox, plx, plw, ply+soy),
                    DockEdge::Left => (soy, ply, plh, plx+sox+plw),
                    DockEdge::Right => (soy, ply, plh, plx+sox),
                };
                let cx = ((center/weight + along)*dpi) as f32;
                let y = (rim*dpi) as f32;
                let s = dpi as f32;
                let left = ((start+along+radius as f64)*dpi) as f32;
                let right = ((start+along+span-radius as f64)*dpi) as f32;
                let strength = (weight as f32*2.5).min(1.)*0.34;
                let (width,height) = (pm.width() as i32,pm.height() as i32);
                let pixels = pm.data_mut();
                let (length, cross) = if vertical { (height,width) } else { (width,height) };
                for step in 0..(7.*s).ceil() as i32 {
                    let j = if matches!(edge,DockEdge::Left) { y.ceil() as i32-1-step } else { y.floor() as i32+step };
                    if !(0..cross).contains(&j) { continue; }
                    let fall = (1.-((j as f32+0.5-y).abs()/(7.*s))).max(0.).powi(2);
                    for i in ((cx-95.*s).max(left) as i32).max(0)..((cx+95.*s).min(right) as i32).min(length) {
                        let taper = ((i as f32-left).min(right-i as f32)/(15.*s)).clamp(0.,1.);
                        let u=(i as f32-cx)/(95.*s);
                        let shine=strength*fall*taper*(1.-u*u).max(0.).powi(2);
                        let focus=(1.-(u*2.3).powi(2)).max(0.).powi(2);
                        let off = (if vertical { i*width+j } else { j*width+i }) as usize * 4;
                        let a = pixels[off+3] as f32;
                        // Let the rim reflection bend the live background very slightly.
                        let inward=if matches!(edge,DockEdge::Left) {-1} else {1};
                        let sample=j+inward*((2.+4.*focus)*s).ceil() as i32;
                        if !(0..cross).contains(&sample){continue;}
                        let src=(if vertical {i*width+sample} else {sample*width+i}) as usize*4;
                        for k in 0..3 {
                            let c=pixels[off+k] as f32;
                            let bent=c+(pixels[src+k] as f32-c)*shine*1.6
                                -c*shine*(0.18+0.38*(1.-focus));
                            let gleam=shine*(0.68+focus*[1.08,0.94,0.79][k]);
                            pixels[off+k]=(bent+(a-bent)*gleam).clamp(0.,a) as u8;
                        }
                    }
                }
            }
        }
        // The running dot is light on dark glass and dark on light glass, as on macOS. Decide it per icon from
        // the glass just drawn right under the dot: one guess from the whole wallpaper strip missed a light patch
        // behind the plate (issue #8), and could not follow windows moving behind the live glass.
        {
            let (w, h) = (pm.width() as i32, pm.height() as i32);
            let px = pm.data_mut();
            let r = (3.0 * dpi).round().max(1.0) as i32;
            for it in self.items.iter_mut().filter(|i| i.size >= 0.5) {
                let (dcx, dcy) = match edge {
                    DockEdge::Bottom => (it.x + it.size / 2.0, ply + plh - 5.0),
                    DockEdge::Left => (plx + 3.5, it.x + it.size / 2.0),
                    DockEdge::Right => (plx + plw - 3.5, it.x + it.size / 2.0),
                };
                let cx = ((dcx + sox) * dpi).round() as i32;
                let cy = ((dcy + soy) * dpi).round() as i32;
                let dark = dot_dark_on(px, w, h, cx, cy, r, it.dot_dark).unwrap_or(!self.system_dark);
                if dark != it.dot_dark {
                    it.dot_dark = dark;
                    only_backdrop = false;
                }
            }
        }
        if let Some(layout)=controls {
            let scene=self.behind.as_ref().map(|c|(&c.3,(win_x*dpi).round() as f32-c.0.left as f32,
                (win_y*dpi).round() as f32-c.0.top as f32));
            let bounds=(((pl+sox as f32)*dpi as f32).round() as i32,
                ((pt+soy as f32)*dpi as f32).round() as i32,
                (pwid*dpi as f32).round() as i32,(phgt*dpi as f32).round() as i32);
            controls::spill(&mut pm,bounds,self.panels.ambient());
            for (i,a) in self.panels.edge_light().into_iter().enumerate() {
                if a>0. {
                    let x=if i==0 {pl+2.}else{pl+pwid-2.};
                    gfx::glass_light(&mut pm,base,(pl,pt,pwid,phgt),radius,(x,pt+phgt*0.44),
                        phgt*1.6,(186,227,255,(46.*a) as u8),(145.*a) as u8);
                    controls::shoulder(&mut pm,bounds,i==1,a,radius*dpi as f32);
                }
            }
            self.panels.draw(layout,&mut pm,base,dpi as f32,scene,self.backdrop_gen,
                self.cfg.dock_tint_rgba(self.system_dark));
        } else {self.panels.clear();}
        // everything over the glass goes on its own layer, kept for frames where only the backdrop changed
        let mut over = self.over.take().filter(|o| (o.width(), o.height()) == (pw, ph)).or_else(|| Pixmap::new(pw.max(1), ph.max(1)));
        if let (false, Some(over)) = (only_backdrop, over.as_mut()) {
        over.fill(Color::TRANSPARENT);
        let backdrop_sample=pm.data_mut();
        let mut pm = over.as_mut();

        if plate.is_some() {
            gfx::plate_edge(&mut pm,base,(pl,pt,pwid,phgt),radius,dpi as f32,if vertical{1.}else{0.42});
            if (self.cfg.snowing() || self.snow.melting) && !vertical {
                // Christmas: snow lying along the top of the dock (the pointer brushes it off)
                self.snow.draw(&mut pm, base, crate::dock_snow::Plate { left: pl, top: pt, width: pwid, radius }, !self.system_dark);
            }
        }
        for &sx in &self.seps {
            // The system theme can be light while the actual wallpaper is dark.
            let (ax,ay)=if vertical {(pl+pwid*0.5,sx as f32)} else {(sx as f32,pt+phgt*0.5)};
            let mut at=Point::from_xy(ax,ay);
            base.map_point(&mut at);
            let dark_ink=dot_dark_on(backdrop_sample,pw as i32,ph as i32,at.x as i32,at.y as i32,
                (dpi*2.).ceil() as i32,!self.system_dark).unwrap_or(!self.system_dark);
            let pad=if vertical {phgt.min(pwid)*0.24}else{(phgt*0.16).round()};
            let r = if vertical {
                Rect::from_xywh(pl + pad, sx as f32-0.5, pwid - 2.*pad, 1.0)
            } else {
                Rect::from_xywh(sx as f32-0.5, pt + pad, 1.0, phgt - 2.*pad)
            };
            if let Some(r) = r {
                let mut paint = Paint::default();
                paint.set_color(if dark_ink { Color::from_rgba8(32,32,32,0x66) } else { white(0x74) });
                pm.fill_rect(r, &paint, base, None);
            }
        }

        // the dragged icon is drawn last so it floats over its neighbours
        let last=pressed_key.as_ref().and_then(|k|self.items.iter().position(|i| &i.key==k));
        let order=(0..self.items.len()).filter(|&i| Some(i)!=last).chain(last);
        let mut badges_to_draw = Vec::new();
        // Explicit festive mode retains coloured lights; automatic weather
        // uses the same contrast-aware running indicators all year.
        let festive = self.cfg.seasonal=="on";
        for idx in order {
            let it = &mut self.items[idx];
            if it.size < 0.5 {
                continue;
            }
            let is_pressed = pressed_key.as_deref() == Some(it.key.as_str());
            let bounce = {
                // same as bounce_of, inlined: self is partly borrowed
                if it.attention_bounce {
                    let cur = it.bounce_t % ATTENTION_CYCLE;
                    if cur < ATTENTION_HOP { b * 0.9 * (std::f64::consts::PI * cur / ATTENTION_HOP).sin() } else { 0.0 }
                } else if it.bounce_t > 0.0 {
                    b * launch_height(it.bounce_t)
                } else {
                    0.0
                }
            };
            let along = if is_pressed && self.dragging { self.drag_x - it.size / 2.0 } else { it.x };
            let (ix, iy) = icon_at(along, it.size, bounce);
            let opacity = if is_pressed {
                if self.dragging { if self.drag_out { 0.45 } else { 0.9 } } else { 0.6 }
            } else {
                (it.presence * 1.3).min(1.0)
            };
            if let Some(ic) = &it.icon {
                let (dw, dh) = (ic.width() as f64, ic.height() as f64);
                // a wide chip that has not been rebuilt yet still has to sit inside one square slot
                let (s, dx, dy) = if vertical && dw > dh + 0.5 {
                    let s = it.size / dw.max(dh);
                    (s as f32, ((it.size - dw * s) / 2.0) as f32, ((it.size - dh * s) / 2.0) as f32)
                } else {
                    ((it.size / dh) as f32, 0.0, 0.0)
                };
                if !vertical && it.wide<=1. && !(is_pressed && self.dragging) && it.size>=8. {
                    let ptr = Rc::as_ptr(ic) as usize;
                    let color = match it.reflection {
                        Some((rgb, p)) if p == ptr => rgb,
                        _ => {
                            let rgb = gfx::icon_reflection(ic);
                            it.reflection = Some((rgb, ptr));
                            rgb
                        }
                    };
                    let mut foot=Point::from_xy((ix+it.size*0.5) as f32,(ply+plh-icon_pad(edge)-it.size*0.045) as f32);
                    base.map_point(&mut foot);
                    gfx::icon_contact(&mut pm,(foot.x,foot.y),(it.size*dpi) as f32,color,
                        opacity as f32*(0.77+0.21*(it.scale-1.).clamp(0.,1.) as f32)
                            *(1.-(bounce/b*1.45).clamp(0.,1.) as f32));
                }
                let tf = base.pre_translate(ix as f32 + dx, iy as f32 + dy).pre_scale(s, s);
                let pp = PixmapPaint { opacity: opacity as f32, quality: FilterQuality::Bilinear, ..Default::default() };
                let mut at=Point::from_xy(ix as f32,iy as f32);
                base.map_point(&mut at);
                let sampled=it.wide==1. && dw==dh && opacity==1. && !self.dragging &&
                    IconSample::draw(&mut it.sample,&mut pm,ic,at.x,at.y,(it.size*dpi) as f32);
                if !sampled {
                    pm.draw_pixmap(0, 0, ic.as_ref().as_ref(), &pp, tf, None);
                }
            }
            let a = it.dot * it.presence;
            if a > 0.01 {
                // macOS: a small light dot on dark glass, a dark one on light glass. One per window up to three:
                // as a window opens the dots move apart and the new one fades in beside them (it.dots is eased)
                let count = it.dots.max(1.0);
                let radius = 1.95 - 0.23 * (count - 1.0).min(1.0);
                for k in 0..count.ceil() as usize {
                    let ak = a * (count - k as f64).clamp(0.0, 1.0);
                    let dx = (k as f64 - (count - 1.0) / 2.0) * DOT_STEP;
                    let (dcx, dcy) = match edge {
                        DockEdge::Bottom => (ix + it.size / 2.0 + dx, ply + plh - 5.0),
                        DockEdge::Left => (plx + 3.5, iy + it.size / 2.0 + dx),
                        DockEdge::Right => (plx + plw - 3.5, iy + it.size / 2.0 + dx),
                    };
                    let Some(c) = PathBuilder::from_circle(dcx as f32, dcy as f32, radius as f32) else { continue };
                    let mut paint = Paint::default();
                    paint.anti_alias = true;
                    if festive {
                        // Christmas: fairy lights in red, green and gold along the dock (BGRA)
                        let (b, g, r) = [(0x3A, 0x3A, 0xE8), (0x58, 0xB8, 0x2E), (0x40, 0xC4, 0xF5)][(idx + k) % 3];
                        paint.set_color(Color::from_rgba8(b, g, r, (0xF0 as f64 * ak) as u8));
                    } else if it.dot_dark {
                        paint.set_color(Color::from_rgba8(0x22, 0x1C, 0x1C, (0xDE as f64 * ak) as u8));
                    } else {
                        paint.set_color(Color::from_rgba8(0xF2, 0xF2, 0xF2, (0xE0 as f64 * ak) as u8));
                    }
                    pm.fill_path(&c, &paint, FillRule::Winding, base, None);
                }
            }
            if it.badge > 0 {
                badges_to_draw.push((idx, ix, iy, opacity));
            }
        }

        // badges over every icon (a neighbour's corner overlaps them), under the label
        for (idx, ix, iy, op) in badges_to_draw {
            let it = &self.items[idx];
            let Some((_, txt)) = &it.badge_text else { continue };
            let s = it.size / b; // scaled with the icon
            let h = badge_h * s;
            let text_scale = s / self.profile.zoom.unwrap_or(self.cfg.magnify); // text was rasterized for the fully magnified size
            let (tw, th) = (txt.width() as f64 / dpi * text_scale, txt.height() as f64 / dpi * text_scale);
            let bw = (tw + 2.0 * 0.26 * h).max(h);
            let bx = ix + it.size * 0.94 - bw * 0.72;
            let by = iy + it.size * 0.05 - h * 0.32;
            if let Some(pill) = gfx::rrect(bx as f32, by as f32, bw as f32, h as f32, (h / 2.0) as f32) {
                let mut paint = Paint::default();
                paint.anti_alias = true;
                // soft shadow: a slightly bigger, faint dark pill one pixel down
                if let Some(sh) = gfx::rrect((bx - 0.5) as f32, (by + 0.5) as f32, (bw + 1.0) as f32, (h + 1.0) as f32, (h / 2.0 + 0.5) as f32) {
                    paint.set_color(Color::from_rgba8(0, 0, 0, (0x30 as f64 * op) as u8));
                    pm.fill_path(&sh, &paint, FillRule::Winding, base, None);
                }
                paint.set_color(Color::from_rgba8(0x30, 0x3B, 0xFF, (255.0 * op) as u8)); // macOS system red
                pm.fill_path(&pill, &paint, FillRule::Winding, base, None);
            }
            let tx = bx + (bw - tw) / 2.0;
            let ty = by + (h - th) / 2.0 - h * 0.02;
            let k = (text_scale / dpi) as f32; // pixmap pixels → DIPs, then to the badge's scale
            let tf = base.pre_translate(tx as f32, ty as f32).pre_scale(k, k);
            let pp = PixmapPaint { opacity: op as f32, quality: FilterQuality::Bilinear, ..Default::default() };
            pm.draw_pixmap(0, 0, txt.as_ref(), &pp, tf, None);
        }

        // tooltip label above the hovered icon; glides smoothly between icons and lifts softly on reveal
        if self.label_alpha > 0.01 {
            if let Some((_, txt)) = &self.label {
                let (mut lx, mut ly, lw, lh) = self.label_at;
                let la = self.label_alpha;
                let lift = if self.cfg.reduce_motion { 0.0 } else { (1.0 - la) * 3.5 };
                match edge {
                    DockEdge::Bottom => ly += lift,
                    DockEdge::Left => lx -= lift,
                    DockEdge::Right => lx += lift,
                }
                if let Some(bg) = gfx::rrect(lx as f32, ly as f32, lw as f32, lh as f32, 7.0) {
                    let mut paint = Paint::default();
                    paint.anti_alias = true;
                    paint.set_color(Color::from_rgba8(0x2A, 0x26, 0x26, (0xD8 as f64 * la) as u8));
                    pm.fill_path(&bg, &paint, FillRule::Winding, base, None);
                    paint.set_color(white((0x40 as f64 * la) as u8));
                    pm.stroke_path(&bg, &paint, &Stroke { width: 0.8, ..Default::default() }, base, None);
                }
                let tf = Transform::from_translate(((lx + 11.0 + sox) * dpi).round() as f32, ((ly + 5.0 + soy) * dpi).round() as f32);
                pm.draw_pixmap(0, 0, txt.as_ref(), &PixmapPaint { opacity: la as f32, ..Default::default() }, tf, None);
            }
        }

        }
        if let Some(o) = &over {
            gfx::over_sparse(pm.data_mut(), o.data());
        }
        self.over = over;
        if self.cfg.snowing() && !vertical {
            self.snow.draw_flakes(&mut pm, base, self.win_h as f32, !self.system_dark);
        }
        let (x, y) = ((win_x * dpi).round() as i32, (win_y * dpi).round() as i32);
        surface.present(self.hwnd, x, y);
        crate::snow::dock_rim(self.hwnd, (!vertical && self.hide < 1.).then_some(crate::snow::Rim {
            left: x + (plx * dpi).round() as i32,
            top: y + ((ply + soy) * dpi).round() as i32,
            width: (plw * dpi).round() as i32,
            height: (plh * dpi).round() as i32,
            scale: dpi as f32,
            alpha: (255. * (1. - self.hide)) as u8,
        }),Some((surface,x,y)));
    }

    // -------------------------------------------------------------- events

    pub fn library_start(&mut self,spec:&str){
        if !self.cfg.reduce_motion && (spec.starts_with(r"shell:AppsFolder\") || spec.to_ascii_lowercase().ends_with(".exe")){
            self.library_launch=Some((spec.to_owned(),Instant::now()));
        }
    }
    pub fn on_foreground(&mut self, h: HWND) {
        if !h.0.is_null() {
            self.last_app = h;
            if (self.library_launch.is_some() || self.items.iter().any(|it|it.launching)) && shell::window_pid(h)!=std::process::id(){self.refresh(false);}
            self.update_badges();
        }
    }

    pub fn handle(&mut self, e: DockEv) -> Option<Act> {
        match e {
            DockEv::Wake => self.wake(),
            DockEv::Down => self.on_down(),
            DockEv::Up => return self.on_up(),
            DockEv::RightUp => return self.context_menu(),
            DockEv::Refresh => {
                // Keep event-driven updates immediate, stagger periodic scans when idle.
                if !self.hidden {
                    use windows::Win32::UI::Input::KeyboardAndMouse::{LASTINPUTINFO,GetLastInputInfo};
                    let mut info=LASTINPUTINFO{cbSize:std::mem::size_of::<LASTINPUTINFO>() as u32,..Default::default()};
                    unsafe {
                        let idle=GetLastInputInfo(&mut info).as_bool() &&
                            windows::Win32::System::SystemInformation::GetTickCount().wrapping_sub(info.dwTime)>12000;
                        // A periodic refresh may have queued a wake without any pixel change.
                        // UpdateLayeredWindow retains the last frame independently of the DIB.
                        if self.last_paint.elapsed().as_millis() >= 1500 && !self.dragging && self.hovered.is_none() {
                            self.surface=None;
                            self.over=None;
                            self.label=None;
                            // The compositor retains the final frame. The next change
                            // rebuilds these intermediates from the unchanged source.
                            self.wall_strip=None;
                            self.behind=None;
                            self.glass_layer=None;
                            // Retain only the two small glass patches for control-only frames.
                        }
                        let deep=idle && windows::Win32::System::SystemInformation::GetTickCount().wrapping_sub(info.dwTime)>60000;
                        if idle && !self.awake && self.hovered.is_none() && !self.dragging {
                            for item in &mut self.items {item.sample=None;}
                        }
                        if idle && self.icons.len()>self.items.len() {
                            self.icons.retain(|k,_| self.items.iter().any(|it|&it.key==k));
                        }
                        let ms=match (idle,deep,self.main_dock()) {
                            (_,true,true)=>4600, (_,true,false)=>5300,
                            (true,_,true)=>3300, (true,_,false)=>3850, _=>900,
                        };
                        SetTimer(self.hwnd,TIMER_REFRESH,ms,None);
                    }
                }
                let dark = crate::sysctl::system_dark();
                if self.system_dark != dark {
                    self.system_dark = dark;
                    self.drawn.clear();
                    self.wake();
                }
                if self.main_dock() && self.cfg.hide_taskbar {
                    taskbar::keep_hidden();
                }
                if !self.hidden {
                    crate::ensure_no_activate(self.hwnd);
                    self.refresh(false);
                    // safety net for window changes no event told us about
                    ev(self.hwnd, DockEv::BackdropRecheck);
                }
            }
            DockEv::Toasts => self.poll_toasts(),
            DockEv::DragFiles(on) => {
                if on && !self.drag_files {
                    previews_hide(); // a fan or picker left open is no place to drop files
                }
                self.drag_files = on;
                self.spring = None; // each drag springs afresh, even over the icon the last one ended on
                if !on {
                    crate::dropfiles::set_zones(self.hwnd, Vec::new());
                }
                self.wake();
            }
            DockEv::DropFiles(files, x, y) => self.drop_files(&files, x, y),
            DockEv::FanPick(v) => {
                let h = HWND(v as *mut _);
                if !unsafe { IsWindow(h) }.as_bool() {
                    return None;
                }
                // a minimized one comes back out of the icon with the genie; one on screen just comes forward
                if unsafe { IsIconic(h) }.as_bool() {
                    return Some(Act::Restore { front: h, minimized: vec![h] });
                }
                shell::activate(h);
            }
            DockEv::Edge => {
                // Reuse a single primary timer. Require Ctrl and a dwell so
                // clicking Close or moving between screens cannot trigger it.
                if self.display.primary {
                    use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_CONTROL, VK_LBUTTON};
                    let mut p = POINT::default();
                    let r = self.display.rect;
                    let active = !self.fullscreen && !self.dragging && !self.menu_up && unsafe {
                        GetAsyncKeyState(VK_CONTROL.0 as i32) < 0 && GetAsyncKeyState(VK_LBUTTON.0 as i32) >= 0
                            && GetCursorPos(&mut p).is_ok()
                    };
                    let side = active.then(|| top_corner(r, p)).flatten();
                    match (&mut self.corner, side) {
                        (Some((right, since, fired)), Some(s)) if *right == s => {
                            if !*fired && since.elapsed() >= Duration::from_millis(360) {
                                *fired = true;
                                if !s { return Some(Act::OpenLaunchpad); }
                                crate::push(crate::Ev::Spotlight);
                            }
                        }
                        _ => self.corner = side.map(|s| (s, Instant::now(), false)),
                    }
                }
                if !self.cfg.auto_hide && !(self.fullscreen && self.cfg.fullscreen_reveal) { return None; }
                if self.hidden {
                    self.fs_edge_poll();
                } else if (self.hide > 0.0 && self.at_bottom_edge()) || (self.hide < 1.0 && !self.awake) {
                    self.wake();
                }
            }
            DockEv::MiddleUp => {
                if let Some(i) = self.app_under_pointer() {
                    self.open_new_window(i);
                }
            }
            DockEv::Wallpaper => {
                // Windows says so as the new wallpaper starts to fade in: what is drawn now is still mostly the
                // old one, so look again a few times while it settles
                gfx::forget_desktop();
                self.load_frost();
                self.wall_settle = 4;
                unsafe { SetTimer(self.hwnd, TIMER_WALLPAPER_SETTLE, 700, None) };
            }
            DockEv::WallpaperSettle => {
                gfx::forget_desktop();
                let _ = self.reload_frost_if_changed(gfx::wallpaper_sig());
                self.wall_settle = self.wall_settle.saturating_sub(1);
                if self.wall_settle == 0 {
                    unsafe { let _ = KillTimer(self.hwnd, TIMER_WALLPAPER_SETTLE); }
                }
            }
            DockEv::WallpaperCheck => {} // grouped by App::handle
            DockEv::BackdropFirst => {
                // A new window's first frame must not queue behind video pacing.
                if self.bd_timer {
                    unsafe {let _=KillTimer(self.hwnd,TIMER_BACKDROP);}
                    self.bd_timer=false;
                }
                self.bd_due.0=true;
                self.backdrop_tick();
            }
            DockEv::Backdrop(layout) => {
                if layout {
                    self.bd_due.1 = true;
                } else {
                    self.bd_due.0 = true;
                }
                // Short bursts for geometry changes only. Video keeps the low steady cap.
                let fps = if self.bd_due.1 { 60.0 } else { BACKDROP_FPS };
                if layout && self.bd_timer {
                    unsafe {let _=KillTimer(self.hwnd,TIMER_BACKDROP);}
                    self.bd_timer=false;
                }
                let wait = self.bd_last + 1.0 / fps - self.clock.elapsed().as_secs_f64();
                if wait <= 0.0 {
                    self.backdrop_tick();
                } else if !self.bd_timer {
                    // until the timer fires, the capture thread posts nothing more (its pending flag stays set)
                    self.bd_timer = true;
                    unsafe { SetTimer(self.hwnd, TIMER_BACKDROP, (wait * 1000.0).ceil() as u32, None) };
                }
            }
            DockEv::BackdropRecheck => {
                if crate::desktop_slide::active() {
                    unsafe {SetTimer(self.hwnd,TIMER_BACKDROP_RECHECK,180,None);}
                    return None;
                }
                if let Some(b) = self.backdrop.as_mut().filter(|_| self.cfg.live_glass) {
                    if !self.hidden && b.update(b.region()) {
                        self.backdrop_gen += 1;
                        self.wake();
                    }
                }
            }
            DockEv::BackdropTick => {
                if self.bd_timer {
                    self.bd_timer = false;
                    self.backdrop_tick();
                }
            }
            DockEv::BackdropReady => {
                if let Some(b) = self.backdrop.as_mut().filter(|_| self.cfg.live_glass) {
                    if b.take() && !self.hidden {
                        self.backdrop_gen += 1;
                        self.wake();
                    }
                }
            }
            DockEv::Flash(h) => self.wants_attention(HWND(h as *mut _)),
            // Windows sends a burst while monitors come and go: settle first
            DockEv::DisplayChanged => unsafe {
                SetTimer(self.hwnd, TIMER_DISPLAY, 400, None);
            },
            DockEv::DisplaySettled => {
                unsafe {
                    let _ = KillTimer(self.hwnd, TIMER_DISPLAY);
                }
                // The owner refreshes every monitor once after topology reconciliation.
            }
            DockEv::AppBar(ABN_POSCHANGED, _) => {
                if !self.cfg.auto_hide {
                    self.reserve();
                }
            }
            DockEv::AppBar(ABN_FULLSCREENAPP, _) => return Some(Act::Fullscreen),
            DockEv::AppBar(..) => {}
        }
        None
    }
}

/// What the shell worker found for the Trash and Downloads tiles.
#[derive(Default)]
struct ShellTiles {
    gen: u64,
    downloads: Option<String>,
    downloads_icon: Option<Pixmap>,
    trash_icon: Option<Pixmap>,
}

type TileKey = (Option<String>, u32);

#[derive(Default)]
struct TileState {
    // A shared single slot thrashes between the two icon sizes on mixed-DPI displays.
    entries: Vec<(TileKey, Option<Instant>, ShellTiles)>,
    busy: Option<TileKey>,
    serial: u64,
    invalidated: bool,
}

impl TileState {
    fn begin(&mut self, key: &TileKey, age: Duration) -> bool {
        if self.busy.is_some() { return false; }
        if let Some(i) = self.entries.iter().position(|v| &v.0 == key) {
            let entry = self.entries.remove(i);
            let fresh = entry.1.is_some_and(|at| at.elapsed() < age);
            self.entries.push(entry);
            if fresh { return false; }
        } else {
            if self.entries.len() >= 8 { self.entries.remove(0); }
            self.entries.push((key.clone(),None,ShellTiles::default()));
        }
        self.busy = Some(key.clone());
        self.invalidated = false;
        true
    }

    fn publish(&mut self, key: &TileKey, update: impl FnOnce(&mut ShellTiles)->bool, finished: bool) {
        if let Some((_,stamp,tiles)) = self.entries.iter_mut().find(|v| &v.0==key) {
            if update(tiles) || tiles.gen==0 {
                self.serial = self.serial.wrapping_add(1).max(1);
                tiles.gen = self.serial;
            }
            if finished && !self.invalidated { *stamp=Some(Instant::now()); }
        }
        if finished { self.busy=None; }
    }

    fn stale(&mut self) {
        self.invalidated=true;
        for entry in &mut self.entries { entry.1=None; }
    }
}

fn tiles() -> std::sync::MutexGuard<'static,TileState> {
    static CACHE: std::sync::LazyLock<Mutex<TileState>> = std::sync::LazyLock::new(Default::default);
    CACHE.lock().unwrap_or_else(|e| e.into_inner())
}

fn replace_tile(slot:&mut Option<Pixmap>, next:Option<Pixmap>) -> bool {
    if let (Some(a),Some(b)) = (&*slot,&next) {
        if a.width()==b.width() && a.data()==b.data() { return false; }
    } else if slot.is_none() && next.is_none() { return false; }
    *slot=next;
    true
}

// A disconnected drive may stall. Keep at most one worker and publish the Trash first.
fn shell_tiles(configured: Option<String>, px: u32, max_age: Duration, seen: u64, wait: bool) -> Option<ShellTiles> {
    let key = (configured,px);
    let start = tiles().begin(&key,max_age);
    if start {
        let job=key.clone();
        let spawned=std::thread::Builder::new().name("shell-tiles".into()).spawn(move || {
            use windows::Win32::System::Com::{CoInitializeEx,CoUninitialize,COINIT_APARTMENTTHREADED};
            let initialized=unsafe { CoInitializeEx(None,COINIT_APARTMENTTHREADED).is_ok() };
            let trash=shell::icon(TRASH,px).map(|p|tile::native(p,px));
            tiles().publish(&job, |l| replace_tile(&mut l.trash_icon,trash),false);
            let dir=job.0.clone().filter(|d|std::path::Path::new(d).is_dir()).or_else(downloads_dir);
            let icon=dir.as_deref().and_then(|d|shell::icon(d,px)).map(|p|tile::native(p,px));
            tiles().publish(&job, |l| {
                let changed=replace_tile(&mut l.downloads_icon,icon) || l.downloads!=dir;
                l.downloads=dir;
                changed
            },true);
            if initialized { unsafe { CoUninitialize(); } }
        });
        if spawned.is_err() { tiles().busy=None; }
    }
    let end=Instant::now()+Duration::from_millis(if wait {300} else {0});
    loop {
        {
            let t=tiles();
            if t.busy.as_ref()!=Some(&key) || Instant::now()>=end {
                let l=&t.entries.iter().find(|v| v.0==key)?.2;
                if l.gen==0 || l.gen==seen { return None; }
                return Some(ShellTiles {gen:l.gen, downloads:l.downloads.clone(),
                    downloads_icon:l.downloads_icon.clone(), trash_icon:l.trash_icon.clone()});
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn shell_tiles_stale() { tiles().stale(); }

#[test]
fn mixed_dpi_refreshes_once_per_size_and_retains_invalidation() {
    let mut cache=TileState::default();
    let age=Duration::from_secs(28);
    for px in [64,96] {
        let key=(None,px);
        assert!(cache.begin(&key,age));
        assert!(!cache.begin(&(None,128),age));
        cache.publish(&key,|_|true,true);
    }
    for px in [64,96].into_iter().cycle().take(100) {
        assert!(!cache.begin(&(None,px),age));
    }
    assert_eq!(cache.serial,2);
    cache.stale();
    assert!(cache.begin(&(None,64),age));
    cache.stale();
    cache.publish(&(None,64),|_|false,true);
    assert!(cache.begin(&(None,64),age));
    for px in 64..128 {
        cache.publish(&(None,px),|_|true,true);
        assert!(cache.begin(&(None,px+1),age));
        assert!(cache.entries.len()<=8);
    }
}

/// The user's Downloads folder (FOLDERID_Downloads, so a moved folder is found too).
fn downloads_dir() -> Option<String> {
    use windows::Win32::UI::Shell::{FOLDERID_Downloads, SHGetKnownFolderPath, KNOWN_FOLDER_FLAG};
    unsafe {
        if let Ok(p) = SHGetKnownFolderPath(&FOLDERID_Downloads, KNOWN_FOLDER_FLAG(0), None) {
            let s = p.to_string().ok();
            windows::Win32::System::Com::CoTaskMemFree(Some(p.0 as *const std::ffi::c_void));
            if let Some(s) = s.filter(|s| std::path::Path::new(s).is_dir()) {
                return Some(s);
            }
        }
        let s = format!("{}\\Downloads", std::env::var("USERPROFILE").ok()?);
        std::path::Path::new(&s).is_dir().then_some(s)
    }
}

/// Whether the running dot centred at (cx, cy) should be dark, from the glass under it in a BGRA premultiplied
/// buffer w x h (a 3-row band 2r+1 wide). None where nothing opaque is under it. ~0.49 is where both dots stand
/// out equally; the gap around it (was_dark) keeps a dot from flickering over a moving backdrop.
fn dot_dark_on(px: &[u8], w: i32, h: i32, cx: i32, cy: i32, r: i32, was_dark: bool) -> Option<bool> {
    let (mut sum, mut n) = (0.0, 0);
    for y in (cy - 1).max(0)..=(cy + 1).min(h - 1) {
        for x in (cx - r).max(0)..=(cx + r).min(w - 1) {
            let i = (y * w + x) as usize * 4;
            let a = px[i + 3] as f64;
            if a >= 128.0 {
                sum += (0.0722 * px[i] as f64 + 0.7152 * px[i + 1] as f64 + 0.2126 * px[i + 2] as f64) / a;
                n += 1;
            }
        }
    }
    let l = (n > 0).then(|| sum / n as f64)?;
    Some(if was_dark { l > 0.45 } else { l > 0.53 })
}



#[cfg(test)]
mod glass_key_tests {
    use super::glass_key_px;

    #[test]
    fn a_left_slide_does_not_share_one_glass_key() {
        // past the left edge these used to all become 0, and the plate stopped
        assert_eq!((-12.0f32 * 16.0).round() as u32, 0);
        assert_ne!(glass_key_px(0.0), glass_key_px(-0.5));
        assert_ne!(glass_key_px(-0.5), glass_key_px(-12.0));
    }
}

#[cfg(test)]
#[test]
fn close_request_targets_only_selected_window() {
    unsafe {
        let make=||CreateWindowExW(WS_EX_TOOLWINDOW,w!("STATIC"),w!("Dock close test"),WS_POPUP,
            0,0,10,10,HWND::default(),HMENU::default(),GetModuleHandleW(None).unwrap(),None).unwrap();
        let h=make();
        let other=make();
        let mut win=AppWindow{hwnd:h,pid:0,exe:None,aumid:None,window_aumid:None,profile_directory:None,relaunch:None,title:String::new()};
        let mut msg=MSG::default();
        request_close(HWND::default(),std::slice::from_ref(&win));
        assert!(!PeekMessageW(&mut msg,h,WM_SYSCOMMAND,WM_SYSCOMMAND,PM_REMOVE).as_bool());
        win.pid=std::process::id();
        request_close(HWND::default(),&[win]);
        assert!(PeekMessageW(&mut msg,h,WM_SYSCOMMAND,WM_SYSCOMMAND,PM_REMOVE).as_bool());
        DispatchMessageW(&msg);
        assert!(!IsWindow(h).as_bool());
        assert!(IsWindow(other).as_bool());
        let _=DestroyWindow(other);
    }
}

#[cfg(test)]
mod ring_tests {
    use super::{next_in_ring, update_ring};

    #[test]
    fn a_click_steps_through_every_window_and_comes_round() {
        let ring = [10, 20, 30];
        let all = |_| true;
        assert_eq!(next_in_ring(&ring, 10, all), Some(20));
        assert_eq!(next_in_ring(&ring, 20, all), Some(30));
        assert_eq!(next_in_ring(&ring, 30, all), Some(10));
        // a window that closed since the last refresh is stepped over
        assert_eq!(next_in_ring(&ring, 10, |h| h != 20), Some(30));
        // nothing else left, or the window in front is not one of them: no step
        assert_eq!(next_in_ring(&ring, 10, |h| h == 10), None);
        assert_eq!(next_in_ring(&ring, 99, all), None);
        assert_eq!(next_in_ring(&[10], 10, all), None);
    }

    #[test]
    fn the_ring_keeps_its_order_when_focus_reshuffles_the_windows() {
        let mut ring = Vec::new();
        update_ring(&mut ring, &[3, 2, 1]);
        assert_eq!(ring, [3, 2, 1]);
        // focus moved (z-order changed): same order
        update_ring(&mut ring, &[1, 3, 2]);
        assert_eq!(ring, [3, 2, 1]);
        // one closed, one opened: the new one goes last
        update_ring(&mut ring, &[4, 1, 3]);
        assert_eq!(ring, [3, 1, 4]);
        update_ring(&mut ring, &[]);
        assert!(ring.is_empty());
    }
}

#[cfg(test)]
mod dot_tests {
    #[test]
    fn running_dot_follows_the_glass_under_it() {
        let (w, h) = (40, 10);
        let fill = |b: u8, g: u8, r: u8, a: u8| (0..w * h).flat_map(|_| [b, g, r, a]).collect::<Vec<u8>>();
        let dark = |px: &[u8], was| super::dot_dark_on(px, w, h, 20, 5, 3, was);
        // light glass (issue #8: a pale wallpaper) gets the dark dot, dark glass the light one
        assert_eq!(dark(&fill(235, 235, 235, 255), false), Some(true));
        assert_eq!(dark(&fill(30, 30, 30, 255), true), Some(false));
        // premultiplied: half-transparent white still reads as white
        assert_eq!(dark(&fill(128, 128, 128, 128), false), Some(true));
        // green weighs most (BGRA): bright green is light, bright blue is not
        assert_eq!(dark(&fill(0, 220, 0, 255), false), Some(true));
        assert_eq!(dark(&fill(220, 0, 0, 255), false), Some(false));
        // mid grey near the switch point keeps whatever it was
        assert_eq!(dark(&fill(126, 126, 126, 255), true), Some(true));
        assert_eq!(dark(&fill(126, 126, 126, 255), false), Some(false));
        // nothing opaque under it: no opinion
        assert_eq!(dark(&fill(0, 0, 0, 0), false), None);
    }
}

#[cfg(test)]
mod display_tests {
    use super::*;

    #[test]
    #[ignore = "requires an interactive Windows desktop with an extended display"]
    fn secondary_window_lands_on_its_monitor() {
        use windows::Win32::Graphics::Gdi::{MonitorFromWindow, MONITOR_DEFAULTTONULL};
        use windows::Win32::UI::HiDpi::{SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};
        unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2); }
        let screens = crate::display::secondary();
        assert!(!screens.is_empty(), "connect a second monitor in Extend mode");
        for screen in screens {
            let hwnd = create_window();
            let mut cfg = Config::default();
            cfg.auto_hide = true;
            let mut dock = Dock::new(hwnd, cfg, screen);
            // Render while hidden (never show, register an AppBar or change user settings).
            dock.fit_window();
            dock.frame();
            let mut rect = windows::Win32::Foundation::RECT::default();
            unsafe { GetWindowRect(hwnd, &mut rect).unwrap(); }
            let actual = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONULL) };
            assert_eq!(actual, screen.id);
            assert_eq!(rect.bottom, screen.rect.bottom);
            assert!(((rect.left + rect.right) - (screen.rect.left + screen.rect.right)).abs() <= 2);
            unsafe { DestroyWindow(hwnd).unwrap(); }
        }
    }
}

#[cfg(test)]
mod item_identity_tests {
    use super::{best_pinned_match, launcher_of, Item};
    use crate::shell::AppWindow;
    use windows::Win32::Foundation::HWND;

    fn item(key: &str, aumid: Option<&str>, exe: Option<&str>) -> Item {
        let mut item = Item::new(key.to_string(), key.to_string(), None, 1.0);
        item.aumid = aumid.map(str::to_string);
        item.exe = exe.map(str::to_string);
        if key.ends_with("brave-default") { item.profile_directory = Some("Default".into()); }
        if key.ends_with("brave-work") { item.profile_directory = Some("Profile 1".into()); }
        item
    }

    fn window(aumid: Option<&str>, exe: Option<&str>) -> AppWindow {
        AppWindow {
            hwnd: HWND::default(), pid: 1,
            exe: exe.map(str::to_string), aumid: aumid.map(str::to_string), window_aumid: aumid.map(str::to_string), profile_directory: None, relaunch: None, title: String::new(),
        }
    }

    #[test]
    fn window_aumid_beats_shared_process_executable() {
        let items = [
            item("pin:brave-default", Some("Brave.Default"), Some(r"C:\\Brave\\brave.exe")),
            item("pin:brave-work", Some("Brave.Work"), Some(r"C:\\Brave\\brave.exe")),
        ];
        let mut work = window(Some("Brave.Default"), Some(r"C:\\Brave\\brave.exe"));
        work.window_aumid = Some("Brave.Default".into());
        work.profile_directory = Some("Profile 1".into());
        assert_eq!(best_pinned_match(&items, &work), Some(1));
        let mut default = window(Some("Brave.Default"), Some(r"C:\\Brave\\brave.exe"));
        default.profile_directory = Some("Default".into());
        assert_eq!(best_pinned_match(&items, &default), Some(0));
    }

    #[test]
    fn shared_executable_fallback_is_unpinned_when_identity_is_ambiguous() {
        let items = [
            item("pin:brave-default", Some("Brave.Default"), Some(r"C:\\Brave\\brave.exe")),
            item("pin:brave-work", Some("Brave.Work"), Some(r"C:\\Brave\\brave.exe")),
        ];
        assert_eq!(best_pinned_match(&items, &window(None, Some(r"C:\\Brave\\brave.exe"))), None);
    }

    #[test]
    fn profile_match_requires_same_executable_and_unambiguous_profile() {
        let mut different_app = window(None, Some(r"C:\\Other\\app.exe"));
        different_app.profile_directory = Some("Profile 1".into());
        let items = [
            item("pin:brave-default", None, Some(r"C:\\Brave\\brave.exe")),
            item("pin:brave-work", None, Some(r"C:\\Brave\\brave.exe")),
        ];
        assert_eq!(best_pinned_match(&items, &different_app), None);
        let mut work = window(None, Some(r"C:\\Brave\\brave.exe"));
        work.profile_directory = Some("Profile 1".into());
        assert_eq!(best_pinned_match(&items, &work), Some(1));
    }

    #[test]
    fn launcher_fallback_still_matches_squirrel_apps() {
        assert!(launcher_of(r"C:\\App\\Update.exe", r"C:\\App\\app-1.2.3\\App.exe"));
        assert!(!launcher_of(r"C:\\App\\Update.exe", r"C:\\Other\\App.exe"));
    }
}

/// Post the wallpaper-changed broadcast to MacDock's other windows (not `me`).
fn tell_wallpaper_changed(me: HWND) {
    unsafe extern "system" fn each(h: HWND, l: LPARAM) -> windows::Win32::Foundation::BOOL {
        let me = HWND(l.0 as *mut _);
        let mut pid = 0;
        GetWindowThreadProcessId(h, Some(&mut pid));
        if h != me && pid == windows::Win32::System::Threading::GetCurrentProcessId() {
            let _ = PostMessageW(h, WM_SETTINGCHANGE, WPARAM(SPI_SETDESKWALLPAPER), LPARAM(0));
        }
        true.into()
    }
    unsafe {
        let _ = EnumWindows(Some(each), LPARAM(me.0 as isize));
    }
}

#[cfg(test)]
mod apps_icon_tests {
    /// The drawn Apps icon as the dock shows it: target/apps_icon.png
    #[test]
    #[ignore]
    fn apps_icon_snapshot() {
        let t = crate::tile::make(&super::apps_icon().unwrap(), 128).unwrap();
        let path = format!(r"{}\target\apps_icon.png", env!("CARGO_MANIFEST_DIR"));
        assert!(crate::gfx::save_png(&path, t.width(), t.height(), t.data()));
    }
}
