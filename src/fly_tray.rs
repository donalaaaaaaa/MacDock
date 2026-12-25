//! The ^ extra (port of TrayFlyout.cs): the notification area icons in a grid. Hosting starts when the flyout
//! opens (apps answer TaskbarCreated within a moment and the grid fills live) and stops when it closes.

use std::time::Instant;

use crate::flyout::{Cmd, Content, Spot, Ui};
use crate::tray;

const CELL: f32 = 44.0;
const ID_ICON: u32 = 100;

const WM_MOUSEMOVE: u32 = 0x200;
const WM_LBUTTONDOWN: u32 = 0x201;
const WM_LBUTTONUP: u32 = 0x202;
const WM_LBUTTONDBLCLK: u32 = 0x203;
const WM_RBUTTONDOWN: u32 = 0x204;
const WM_RBUTTONUP: u32 = 0x205;
const WM_CONTEXTMENU: u32 = 0x7B;
const NIN_SELECT: u32 = 0x400;
const NIN_POPUPOPEN: u32 = 0x406;
const NIN_POPUPCLOSE: u32 = 0x407;

// Native WeChat hover opens a second window and dismisses the flyout before a click.
#[derive(Clone, Copy)]
enum Input { Enter, Leave, Press, Click }

fn messages(event: Input, wechat: bool, version: u32) -> &'static [u32] {
    use Input::*;
    match (event, wechat) {
        (Click, true) => &[WM_LBUTTONDBLCLK, WM_LBUTTONUP],
        (_, true) => &[],
        (Enter, _) if version >= 4 => &[WM_MOUSEMOVE, NIN_POPUPOPEN],
        (Enter, _) => &[WM_MOUSEMOVE],
        (Leave, _) if version >= 4 => &[NIN_POPUPCLOSE],
        (Leave, _) => &[],
        (Press, _) => &[WM_LBUTTONDOWN],
        (Click, _) if version >= 3 => &[WM_LBUTTONUP, NIN_SELECT],
        (Click, _) => &[WM_LBUTTONUP],
    }
}

#[test]
fn wechat_hover_is_local_and_click_activates_once() {
    for version in [0, 3, 4] {
        for action in [Input::Enter, Input::Leave, Input::Press] {
            assert!(messages(action, true, version).is_empty());
        }
        assert_eq!(messages(Input::Click, true, version), [WM_LBUTTONDBLCLK, WM_LBUTTONUP]);
    }
    assert_eq!(messages(Input::Enter, false, 4), [WM_MOUSEMOVE, NIN_POPUPOPEN]);
    assert_eq!(messages(Input::Click, false, 4), [WM_LBUTTONUP, NIN_SELECT]);
    assert_eq!(messages(Input::Click, false, 0), [WM_LBUTTONUP]);
}

// A tray menu lives in another process. While it owns focus the flyout
// cannot receive a second WM_ACTIVATE on an outside click.
pub struct MenuWatch {
    owner: u32,
    down: bool,
}

impl MenuWatch {
    pub fn new(owner: u32) -> Self { Self { owner, down: false } }

    fn outside_press(&mut self, down: bool, inside: impl FnOnce() -> bool) -> bool {
        let was_down = std::mem::replace(&mut self.down, down);
        down && !was_down && !inside()
    }

    pub fn dismiss(&mut self, panel: windows::Win32::Foundation::HWND) -> bool {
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
                if GetCursorPos(&mut point).is_err() { return true; }
                let hit = GetAncestor(WindowFromPoint(point), GA_ROOT);
                if hit == panel { return true; }
                let mut buf = [0u16; 32];
                let n = GetClassNameW(hit, &mut buf).max(0) as usize;
                let native_menu = buf[..n].iter().copied().eq("#32768".encode_utf16());
                let popup = GetWindowLongPtrW(hit, GWL_STYLE) as u32 & WS_POPUP.0 != 0;
                native_menu || (popup && crate::shell::window_pid(hit) == owner)
            })
        }
    }
}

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

pub struct TrayFly {
    opened: Instant,
    hosted: bool,
    /// (hwnd, uid) per drawn cell, so a click finds its icon even if the list changed since
    shown: Vec<(u32, u32)>,
    hot: Option<u32>,
    recall: Option<crate::wechat::Session>,
}

impl TrayFly {
    pub fn new() -> TrayFly {
        TrayFly { opened: Instant::now(), hosted: false, shown: Vec::new(), hot: None, recall: None }
    }

    pub fn new_recall(session: crate::wechat::Session) -> TrayFly {
        TrayFly { opened: Instant::now(), hosted: false, shown: Vec::new(), hot: None, recall: Some(session) }
    }

    fn dispatch(&self, id: u32, event: Input) {
        self.with_icon(id, |ic| {
            for &msg in messages(event, crate::wechat::is_tray_receiver(ic.hwnd), ic.version) {
                tray::send_mouse(ic, msg);
            }
        });
    }

    fn with_icon(&self, id: u32, f: impl FnOnce(&tray::Icon)) {
        let Some(&(h, u)) = self.shown.get(id.wrapping_sub(ID_ICON) as usize) else { return };
        tray::with_icons(|icons| {
            if let Some(ic) = icons.and_then(|v| v.iter().find(|i| i.hwnd == h && i.uid == u && i.active())) {
                f(ic);
            }
        });
    }
}

impl Content for TrayFly {
    fn width(&self) -> f32 {
        5.0 * CELL + 2.0 * 14.0 + 2.0 * 13.0 + 4.0
    }
    fn padding(&self) -> (f32, f32) {
        (14.0, 16.0)
    }
    fn clear_glass(&self) -> bool {
        true
    }
    fn blur_dip(&self) -> f32 {
        15.0
    }

    fn opened(&mut self, hwnd: isize) {
        self.hosted = tray::start(hwnd);
    }

    fn closing(&mut self) {
        if let Some(id) = self.hot.take() {
            self.dispatch(id, Input::Leave);
        }
        tray::stop();
    }

    fn period_ms(&self) -> u32 {
        // repaint while "Loading…" can still turn into "Nothing running"
        if self.recall.is_some() { 120 } else { 500 }
    }

    fn tick(&mut self) {
        // Let the receiver finish NIM_ADD and NIM_SETVERSION before choosing the message layout.
        if self.recall.is_some_and(|s| self.opened.elapsed().as_millis() > 1400 || s.invoke_tray()) {
            self.recall = None;
        }
    }

    fn draw(&mut self, ui: &mut Ui) -> f32 {
        let w = ui.w;
        let mut shown = Vec::new();
        let h = tray::with_icons(|icons| {
            let now = Instant::now();
            let visible: Vec<&tray::Icon> = icons.map(|v| v.iter().filter(|i| i.visible(now)).collect()).unwrap_or_default();
            let n = visible.len();
            // header: the hovered icon's tooltip, else the title; count on the right
            let hot_tip = self.hot.and_then(|id| visible.get(id.wrapping_sub(ID_ICON) as usize)).map(|i| match i.tip.lines().next().map(str::trim).filter(|t| !t.is_empty()) { Some(t) => t.to_string(), None => i.name.clone() }).filter(|t| !t.is_empty());
            if n > 0 {
                let cw = ui.text_w(&n.to_string(), 11.5, 400);
                let cnt_col = ui.muted(0xA6);
                ui.text_mid(w - 2.0 - cw, 9.0, &n.to_string(), 11.5, 400, cnt_col, cw + 2.0);
            }
            let title = hot_tip.unwrap_or_else(|| crate::i18n::t("Background apps").into());
            let title_col = ui.ink(0xF2);
            ui.text_mid(2.0, 9.0, &title, 13.0, 600, title_col, w - 34.0);
            let mut y = 22.0;
            if n == 0 {
                let msg = if !self.hosted {
                    crate::i18n::t("The notification area could not be hosted.")
                } else if self.opened.elapsed().as_secs_f32() < 1.4 {
                    crate::i18n::t("Loading…")
                } else {
                    crate::i18n::t("Nothing running in the background.")
                };
                y += 6.0;
                let msg_col = ui.muted(0xB0);
                let lh = ui.text_wrap(4.0, y, msg, 12.0, 400, msg_col, w - 8.0);
                return y + lh + 2.0;
            }
            let ch = CELL - 6.0;
            let hov_fill = ui.subtle_fill(if ui.light_glass { 0x1A } else { 0x28 });
            for (i, ic) in visible.iter().enumerate() {
                let (cx, cy) = ((i % 5) as f32 * CELL, y + (i / 5) as f32 * ch);
                let id = ID_ICON + i as u32;
                if ui.hit(id, cx, cy, CELL, ch) {
                    ui.fill(cx, cy, CELL, ch, 9.0, hov_fill);
                }
                if let Some(img) = &ic.image {
                    ui.image_tray(img, cx + CELL * 0.5, cy + ch * 0.5, 16.0);
                }
                shown.push((ic.hwnd, ic.uid));
            }
            y += n.div_ceil(5) as f32 * ch;
            y
        });
        self.shown = shown;
        h
    }

    fn placed(&mut self, spots: &[Spot], origin: (i32, i32), dpi: f32) {
        let shown = &self.shown;
        tray::with_icons(|icons| {
            let Some(icons) = icons else { return };
            for s in spots.iter().filter(|s| s.id >= ID_ICON) {
                let Some(&(h, u)) = shown.get((s.id - ID_ICON) as usize) else { continue };
                if let Some(ic) = icons.iter_mut().find(|i| i.hwnd == h && i.uid == u) {
                    let (l, t) = (origin.0 + (s.x * dpi) as i32, origin.1 + (s.y * dpi) as i32);
                    ic.place = windows::Win32::Foundation::RECT { left: l, top: t, right: l + (s.w * dpi) as i32, bottom: t + (s.h * dpi) as i32 };
                }
            }
        });
    }

    fn hover(&mut self, id: Option<u32>) {
        let id = id.filter(|&i| i >= ID_ICON);
        if id == self.hot {
            return;
        }
        if let Some(old) = self.hot {
            self.dispatch(old, Input::Leave);
        }
        self.hot = id;
        if let Some(new) = id {
            self.dispatch(new, Input::Enter);
        }
    }

    fn press(&mut self, id: u32, _fx: f32) {
        self.recall = None;
        self.dispatch(id, Input::Press);
    }

    fn click(&mut self, id: u32, _fx: f32) -> Cmd {
        if id < ID_ICON {
            return Cmd::None;
        }
        self.dispatch(id, Input::Click);
        // a left click usually opens the app's window: get out of its way
        Cmd::Close
    }

    fn right_click(&mut self, id: u32) -> Cmd {
        self.recall = None;
        let mut result = Cmd::None;
        self.with_icon(id, |ic| {
            let owner = crate::shell::window_pid(windows::Win32::Foundation::HWND(ic.hwnd as usize as *mut _));
            if owner != 0 && ic.callback != 0 { result = Cmd::TrayMenu(owner); }
            tray::send_mouse(ic, WM_RBUTTONDOWN);
            tray::send_mouse(ic, WM_RBUTTONUP);
            if ic.version >= 3 {
                tray::send_mouse(ic, WM_CONTEXTMENU);
            }
        });
        result
    }
}
