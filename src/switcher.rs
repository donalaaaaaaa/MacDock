//! macOS-style app switcher on Alt+Tab (like Cmd+Tab): one big icon per running app in a dark frosted panel
//! centred on the screen, the selected app named under its icon. Hold Alt and press Tab / Shift+Tab or the
//! arrow keys to move, release Alt to switch; Esc cancels, Q quits the selected app, H minimizes it; the mouse
//! selects on hover and switches on click. A quick Alt+Tab tap switches to the previous app without ever
//! showing the panel.
//!
//! Renders on `WS_EX_NOREDIRECTIONBITMAP` via `gpu_ui::GpuSurface` (`"Switcher"`, sharing the process-wide
//! `gfx::d3d()` device across threads) with GPU separable blur, analytical frosted glass, mipmapped icons,
//! and DwmFlush-paced smooth selection glide & fade-in.

use std::cell::Cell as StdCell;
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{mpsc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use tiny_skia::{Color, Pixmap};
use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Dwm::DwmFlush;
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromPoint, MonitorFromRect, MonitorFromWindow, ValidateRect, HMONITOR, MONITORINFO,
    MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTOPRIMARY,
};
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_ALL, COINIT_APARTMENTTHREADED};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::{IVirtualDesktopManager, VirtualDesktopManager};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::config;
use crate::gfx::{self, Font};
use crate::gpu_ui::{self, FrameOpts, GpuDrawList, GpuSurface, PlateSpec, PlateStyle, SurfaceTelemetry};
use crate::shell::{self, AppWindow, Shell};

// DIPs
const ICON: f32 = 82.0;
const CELL_PAD: f32 = 12.0; // selection square around the icon
const PAD: f32 = 16.0; // panel edge to the first cell
const NAME_H: f32 = 30.0; // row under the cells for the selected app's name
const RADIUS: f32 = 26.0;
const MARGIN: f32 = 40.0; // shadow room around the panel
const SHOW_DELAY_MS: u32 = 90; // a quicker Alt+Tab tap switches without flashing the panel
const FADE_MS: f32 = 110.0; // the panel fades in
const SLIDE_MS: f32 = 105.0; // the selection glides to the next app
const GLASS_WAIT: Duration = Duration::from_millis(300); // then the panel shows on plain glass rather than wait on
const ICON_CACHE: usize = 48; // icons kept, apps no longer running included, before the cache is trimmed

const TIMER_SHOW: usize = 1;
const TIMER_POLL: usize = 2; // Alt released but its key-up missed (hook timed out, secure desktop): commit anyway

const WM_SW_TAB: u32 = WM_APP + 1; // wparam 1 = backwards
const WM_SW_MOVE: u32 = WM_APP + 2; // wparam 0 = left, 1 = right
const WM_SW_COMMIT: u32 = WM_APP + 3;
const WM_SW_CANCEL: u32 = WM_APP + 4;
const WM_SW_QUIT: u32 = WM_APP + 5;
const WM_SW_HIDE: u32 = WM_APP + 6;
const WM_SW_ICON: u32 = WM_APP + 7; // icons came back from the loader thread
const WM_SW_FRAME: u32 = WM_APP + 8; // the display took a frame: draw the next one
const WM_SW_CYCLE: u32 = WM_APP + 9; // Alt+`: wparam 1 = backwards

static HWND_SW: AtomicIsize = AtomicIsize::new(0);
static ACTIVE: AtomicBool = AtomicBool::new(false); // an Alt+Tab session is running: the hook eats our keys
static BACKTICK: AtomicBool = AtomicBool::new(true); // Alt+` cycles the app's windows (the AltBacktick setting)
static ANIMATING: AtomicBool = AtomicBool::new(false); // the pacer thread posts WM_SW_FRAME each frame
static FRAME_QUEUED: AtomicBool = AtomicBool::new(false); // one WM_SW_FRAME at a time in the queue
static LOADED: Mutex<Vec<(String, u32, Option<Pixmap>)>> = Mutex::new(Vec::new()); // (key, px, icon) from the loader

thread_local! {
    static PANEL_SCREEN: StdCell<Option<(i32, i32, i32, i32)>> = const { StdCell::new(None) };
}

struct App {
    key: String,
    name: String,
    wins: Vec<HWND>, // front first
    icon: String,    // the Icon drawn: the app's, shared by all its windows when listed per window
}

struct Icon {
    name: String,
    src: String,         // what the icon is loaded from: shell:AppsFolder\aumid or the exe
    exe: Option<String>, // tried when `src` gives nothing
    pm: Option<Pixmap>,
    px: u32,    // the size `pm` was made at, 0 before the first load came back
    asked: u32, // the size last asked of the loader
}

struct IconJob {
    key: String,
    src: String,
    exe: Option<String>,
    px: u32,
}

struct Switcher {
    hwnd: HWND,
    shell: Shell,
    icons: HashMap<String, Icon>,
    icon_px: u32,
    loader: Option<mpsc::Sender<IconJob>>,
    apps: Vec<App>,
    sel: usize,
    shown: bool,
    s: f32,
    pos: (i32, i32),
    size: (u32, u32),
    placed: ((i32, i32), (u32, u32)),
    cell: f32, // device px
    under_job: Option<mpsc::Receiver<Option<Pixmap>>>,
    last_under: Option<Pixmap>,
    gpu: Option<GpuSurface>,
    last_gpu_gen: u64,
    dl: GpuDrawList,
    tag_seq: u64,
    label: Option<(String, u32, Option<Pixmap>)>, // the selected app's name: (app key, panel width, text)
    shown_at: Option<Instant>,                    // fading in since
    slide: Option<(f32, Instant)>,                // the selection gliding from this x since
    vdm: Option<IVirtualDesktopManager>,
    mon: isize,
    this_screen: bool,
    per_window: bool,
    vis: usize,
    first: usize,
}

fn listed(on_desktop: bool, mon: isize, this_screen: bool, want: isize) -> bool {
    on_desktop && (!this_screen || mon == want)
}

fn target_monitor() -> isize {
    unsafe {
        let fg = GetForegroundWindow();
        if !fg.0.is_null() && !is_shell(fg) {
            return MonitorFromWindow(fg, MONITOR_DEFAULTTONEAREST).0 as isize;
        }
        let mut p = POINT::default();
        let _ = GetCursorPos(&mut p);
        MonitorFromPoint(p, MONITOR_DEFAULTTOPRIMARY).0 as isize
    }
}

fn is_shell(h: HWND) -> bool {
    let mut cls = [0u16; 64];
    let n = unsafe { GetClassNameW(h, &mut cls) } as usize;
    matches!(
        String::from_utf16_lossy(&cls[..n]).as_str(),
        "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd"
    )
}

fn monitor_of(h: HWND) -> isize {
    unsafe {
        if IsIconic(h).as_bool() {
            let mut wp = WINDOWPLACEMENT { length: size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
            if GetWindowPlacement(h, &mut wp).is_ok() {
                return MonitorFromRect(&wp.rcNormalPosition, MONITOR_DEFAULTTONEAREST).0 as isize;
            }
        }
        MonitorFromWindow(h, MONITOR_DEFAULTTONEAREST).0 as isize
    }
}

fn fit_name(name: &str, font: Font, room: f32) -> (String, Option<Pixmap>) {
    let mut keep: Vec<char> = name.chars().take(39).collect();
    let mut text: String =
        if name.chars().count() > 39 { keep.iter().chain(Some(&'…')).collect() } else { keep.iter().collect() };
    let mut t = gfx::text_ex(&text, font, (255, 255, 255));
    while keep.len() > 1 && t.as_ref().is_some_and(|p| p.width() as f32 > room) {
        keep.pop();
        text = keep.iter().chain(Some(&'…')).collect();
        t = gfx::text_ex(&text, font, (255, 255, 255));
    }
    (text, t)
}

fn name_x(centre: f32, tw: f32, px: f32, pw: f32, s: f32) -> f32 {
    let left = px + 12.0 * s;
    (centre - tw / 2.0).clamp(left, (px + pw - 12.0 * s - tw).max(left))
}

fn app_key(w: &AppWindow) -> String {
    match (&w.aumid, &w.exe) {
        (Some(a), _) => format!("aumid:{}", a.to_lowercase()),
        (None, Some(e)) => format!("exe:{}", e.to_lowercase()),
        _ => format!("hwnd:{}", w.hwnd.0 as isize),
    }
}

fn ease_out(t: f32) -> f32 {
    gfx::reveal(t)
}

fn icon_loader() -> mpsc::Sender<IconJob> {
    let (tx, rx) = mpsc::channel::<IconJob>();
    std::thread::spawn(move || unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        while let Ok(j) = rx.recv() {
            let pm = shell::icon(&j.src, j.px)
                .or_else(|| j.exe.as_deref().and_then(|e| shell::icon(e, j.px)))
                .map(|p| crate::tile::native(p, j.px));
            LOADED.lock().unwrap_or_else(|e| e.into_inner()).push((j.key, j.px, pm));
            post(WM_SW_ICON, 0);
        }
    });
    tx
}

fn pacer() -> &'static std::thread::Thread {
    static PACER: OnceLock<std::thread::Thread> = OnceLock::new();
    PACER.get_or_init(|| {
        std::thread::spawn(|| loop {
            while !ANIMATING.load(Ordering::Relaxed) {
                std::thread::park();
            }
            if unsafe { DwmFlush() }.is_err() {
                std::thread::sleep(Duration::from_millis(8));
            }
            if ANIMATING.load(Ordering::Relaxed) && !FRAME_QUEUED.swap(true, Ordering::Relaxed) {
                if unsafe { PostMessageW(Switcher::hwnd(), WM_SW_FRAME, WPARAM(0), LPARAM(0)) }.is_err() {
                    FRAME_QUEUED.store(false, Ordering::Relaxed);
                }
            }
        })
        .thread()
        .clone()
    })
}

impl Switcher {
    fn hwnd() -> HWND {
        HWND(HWND_SW.load(Ordering::Relaxed) as *mut _)
    }

    fn lists(&self, h: HWND) -> bool {
        let on_desktop = match &self.vdm {
            Some(v) => unsafe { v.IsWindowOnCurrentVirtualDesktop(h) }.map_or(true, |b| b.as_bool()),
            None => true,
        };
        listed(on_desktop, monitor_of(h), self.this_screen, self.mon)
    }

    fn collect(&mut self) {
        let wins: Vec<AppWindow> = self.shell.app_windows().into_iter().filter(|w| self.lists(w.hwnd)).collect();
        let mut apps: Vec<App> = Vec::new();
        for w in &wins {
            let key = app_key(w);
            if !self.per_window {
                if let Some(a) = apps.iter_mut().find(|a| a.key == key) {
                    a.wins.push(w.hwnd);
                    continue;
                }
            }
            let ic = self.icons.entry(key.clone()).or_insert_with(|| {
                let mut name = shell::friendly_name(w.exe.as_deref(), w.aumid.as_deref(), &w.title);
                if name.eq_ignore_ascii_case("explorer") {
                    name = crate::i18n::t("File Explorer").into();
                } else if name.chars().next().is_some_and(|c| c.is_lowercase()) {
                    let mut c = name.chars();
                    name = c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default();
                }
                let src = match (&w.aumid, &w.exe) {
                    (Some(a), _) => format!("shell:AppsFolder\\{a}"),
                    (None, Some(e)) => e.clone(),
                    _ => String::new(),
                };
                Icon { name, src, exe: w.exe.clone(), pm: None, px: 0, asked: 0 }
            });
            if self.per_window {
                let title = w.title.trim();
                let name = if title.is_empty() { ic.name.clone() } else { title.to_string() };
                apps.push(App { key: format!("win:{}", w.hwnd.0 as isize), name, icon: key, wins: vec![w.hwnd] });
            } else {
                apps.push(App { key: key.clone(), name: ic.name.clone(), icon: key, wins: vec![w.hwnd] });
            }
        }
        if self.icons.len() > ICON_CACHE {
            self.icons.retain(|k, _| apps.iter().any(|a| &a.icon == k));
        }
        self.apps = apps;
    }

    fn want_icons(&mut self) {
        let px = self.icon_px;
        if px == 0 {
            return;
        }
        let tx = self.loader.get_or_insert_with(icon_loader);
        for a in &self.apps {
            let Some(ic) = self.icons.get_mut(&a.icon) else { continue };
            if ic.px != px && ic.asked != px {
                ic.asked = px;
                let _ = tx.send(IconJob { key: a.icon.clone(), src: ic.src.clone(), exe: ic.exe.clone(), px });
            }
        }
    }

    fn icons_in(&mut self) {
        let got = std::mem::take(&mut *LOADED.lock().unwrap_or_else(|e| e.into_inner()));
        let mut seen = false;
        for (key, px, pm) in got {
            let Some(ic) = self.icons.get_mut(&key) else { continue };
            if pm.is_some() {
                ic.pm = pm;
            }
            ic.px = px;
            seen |= self.apps.iter().any(|a| a.icon == key);
        }
        if seen {
            self.render();
        }
    }

    fn place(&mut self) {
        unsafe {
            let mon = HMONITOR(self.mon as *mut _);
            let mut mi = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
            let _ = GetMonitorInfoW(mon, &mut mi);
            let (mut dx, mut dy) = (96u32, 96u32);
            let _ = GetDpiForMonitor(mon, MDT_EFFECTIVE_DPI, &mut dx, &mut dy);
            let s = dx as f32 / 96.0;
            let r = mi.rcMonitor;
            let (mw, mh) = ((r.right - r.left) as f32, (r.bottom - r.top) as f32);
            let max_w = mw - 2.0 * (MARGIN + 40.0) * s;
            let fit = ((max_w - 2.0 * PAD * s) / (40.0 * s)).floor().max(1.0);
            let n = (self.apps.len().max(1) as f32).min(fit);
            self.vis = n as usize;
            let mut cell = (ICON + 2.0 * CELL_PAD) * s;
            if 2.0 * PAD * s + n * cell > max_w {
                cell = ((max_w - 2.0 * PAD * s) / n).max(40.0 * s);
            }
            let icon_px = (cell - 2.0 * CELL_PAD * s * (cell / ((ICON + 2.0 * CELL_PAD) * s))).round().max(24.0) as u32;
            self.icon_px = icon_px;
            self.s = s;
            self.cell = cell;
            let pw = 2.0 * PAD * s + n * cell;
            let ph = PAD * s + cell + NAME_H * s + PAD * s * 0.5;
            self.size = ((pw + 2.0 * MARGIN * s).ceil() as u32, (ph + 2.0 * MARGIN * s).ceil() as u32);
            self.pos = (
                r.left + ((mw - self.size.0 as f32) / 2.0).round() as i32,
                r.top + ((mh - self.size.1 as f32) / 2.0).round() as i32,
            );
        }
    }

    fn panel(&self) -> (f32, f32, f32, f32) {
        let m = MARGIN * self.s;
        (m, m, self.size.0 as f32 - 2.0 * m, self.size.1 as f32 - 2.0 * m)
    }

    fn cell_origin(&self, i: usize) -> (f32, f32) {
        let (px, py, _, _) = self.panel();
        (px + PAD * self.s + (i as f32 - self.first as f32) * self.cell, py + PAD * self.s)
    }

    fn cell_at(&self, x: f32, y: f32) -> Option<usize> {
        (self.first..(self.first + self.vis).min(self.apps.len())).find(|&i| {
            let (cx, cy) = self.cell_origin(i);
            x >= cx && x < cx + self.cell && y >= cy && y < cy + self.cell
        })
    }

    fn highlight_x(&self, now: Instant) -> f32 {
        let to = self.cell_origin(self.sel).0;
        match self.slide {
            Some((from, at)) => {
                let t = (now - at).as_secs_f32() * 1000.0 / SLIDE_MS;
                if t >= 1.0 { to } else { from + (to - from) * ease_out(t) }
            }
            None => to,
        }
    }

    fn alpha_f(&self, now: Instant) -> f32 {
        match self.shown_at {
            Some(at) => {
                let t = (now - at).as_secs_f32() * 1000.0 / FADE_MS;
                if t >= 1.0 { 1.0 } else { (0.25 + 0.75 * ease_out(t)).clamp(0.0, 1.0) }
            }
            None => 1.0,
        }
    }

    fn animating(&self, now: Instant) -> bool {
        let busy = |at: Instant, ms: f32| (now - at).as_secs_f32() * 1000.0 < ms;
        self.shown_at.is_some_and(|at| busy(at, FADE_MS)) || self.slide.is_some_and(|(_, at)| busy(at, SLIDE_MS))
    }

    fn ensure_label(&mut self) {
        let Some(a) = self.apps.get(self.sel) else {
            self.label = None;
            return;
        };
        if self.label.as_ref().is_some_and(|(k, w, _)| *k == a.key && *w == self.size.0) {
            return;
        }
        let (_, _, pw, _) = self.panel();
        let font = Font { face: gfx::ui_face(), px: (14.0 * self.s).round() as i32, weight: 600 };
        let (_, t) = fit_name(&a.name, font, (pw - 24.0 * self.s).max(1.0));
        self.label = Some((a.key.clone(), self.size.0, t));
    }

    fn populate_draw_list(&mut self, now: Instant) {
        let s = self.s;
        let cell = self.cell;
        let inset = cell * CELL_PAD / (ICON + 2.0 * CELL_PAD);
        let target = cell - 2.0 * inset;
        let sx = self.highlight_x(now);
        let sy = self.cell_origin(self.sel).1;
        let (px, py, pw, ph) = self.panel();

        self.dl.clear();
        self.dl.push_plate(PlateSpec {
            rect: [px, py, pw, ph],
            radius: RADIUS * s,
            dpi: s,
            style: PlateStyle::FrostedPanel,
            bevel_band: 12.0 * s,
            shadow_alpha: 0.38,
            shadow_radius: 18.0 * s,
            shadow_drop: 6.0 * s,
            rim_alpha: 1.0,
            ..Default::default()
        });

        let sel_r = 20.0 * s * cell / ((ICON + 2.0 * CELL_PAD) * s);
        self.dl.push_rrect_outlined(
            sx + 2.0 * s,
            sy + 2.0 * s,
            cell - 4.0 * s,
            cell - 4.0 * s,
            sel_r,
            [222.0 / 255.0, 238.0 / 255.0, 1.0, 0x45 as f32 / 255.0],
            s,
            [1.0, 1.0, 1.0, 105.0 / 255.0],
        );

        let Some(mut gpu) = self.gpu.take() else { return };
        for (i, a) in self.apps.iter().enumerate().skip(self.first).take(self.vis) {
            let (cx, cy) = self.cell_origin(i);
            match self.icons.get(&a.icon).and_then(|ic| ic.pm.as_ref()) {
                Some(ic) => {
                    let proximity = (1.0 - ((cx - sx) / cell).abs()).max(0.0);
                    let k = target * (0.94 + 0.12 * proximity) / ic.width().max(ic.height()) as f32;
                    let (iw, ih) = (ic.width() as f32 * k, ic.height() as f32 * k);
                    let (x, y) = (cx + (cell - iw) / 2.0, cy + (cell - ih) / 2.0);
                    let ikey = gpu_ui::premul_pixmap_key(ic, 0x5A17_1C00 ^ i as u64);
                    if gpu.ensure_texture(ikey, ic, true) {
                        self.dl.push_textured_quad(ikey, x, y, iw, ih, [1.0; 4], 0.0);
                    }
                }
                None => {
                    self.dl.push_rrect(
                        cx + inset,
                        cy + inset,
                        target,
                        target,
                        target * 0.225,
                        [1.0, 1.0, 1.0, 0x18 as f32 / 255.0],
                    );
                }
            }
        }

        if let Some((_, _, Some(t))) = &self.label {
            let tkey = gpu_ui::premul_pixmap_key(t, 0x5A17_7E00);
            if gpu.ensure_texture(tkey, t, false) {
                let x = name_x(sx + cell / 2.0, t.width() as f32, px, pw, s);
                let y = sy + cell + (NAME_H * s - t.height() as f32) / 2.0;
                self.dl.push_textured_quad(
                    tkey,
                    x.round(),
                    y.round(),
                    t.width() as f32,
                    t.height() as f32,
                    [1.0; 4],
                    0.0,
                );
            }
        }
        self.gpu = Some(gpu);
    }

    fn render(&mut self) {
        if !self.shown {
            return;
        }
        if self.placed != (self.pos, self.size) {
            self.placed = (self.pos, self.size);
            unsafe {
                let _ = SetWindowPos(
                    self.hwnd,
                    HWND_TOPMOST,
                    self.pos.0,
                    self.pos.1,
                    self.size.0 as i32,
                    self.size.1 as i32,
                    SWP_NOACTIVATE,
                );
            }
            let (px, py, pw, ph) = self.panel();
            PANEL_SCREEN.with(|c| {
                c.set(Some((
                    self.pos.0 + px.floor() as i32,
                    self.pos.1 + py.floor() as i32,
                    self.pos.0 + (px + pw).ceil() as i32,
                    self.pos.1 + (py + ph).ceil() as i32,
                )));
            });
        }
        self.ensure_label();
        let now = Instant::now();
        self.populate_draw_list(now);
        let alpha = self.alpha_f(now);
        let mut recovered = false;
        if let Some(gpu) = self.gpu.as_mut() {
            let _ = gpu.resize(self.size.0, self.size.1);
            let _ = gpu.render(&mut self.dl, FrameOpts { opacity: alpha, ..Default::default() });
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
            self.populate_draw_list(now);
            if let Some(gpu) = self.gpu.as_mut() {
                let _ = gpu.render(&mut self.dl, FrameOpts { opacity: alpha, ..Default::default() });
                self.last_gpu_gen = gpu.generation();
            }
        }
        if self.animating(now) {
            if !ANIMATING.swap(true, Ordering::Relaxed) {
                pacer().unpark();
            }
        } else {
            ANIMATING.store(false, Ordering::Relaxed);
        }
    }

    /// Start capturing screen pixels under the panel on a worker thread as soon as Alt+Tab is pressed.
    fn spawn_glass(&mut self) {
        let (pos, size) = (self.pos, self.size);
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(gfx::capture_screen(pos.0, pos.1, size.0, size.1));
        });
        self.under_job = Some(rx);
    }

    fn show(&mut self, fade: bool) {
        if self.shown || self.apps.is_empty() {
            return;
        }
        let under = self
            .under_job
            .take()
            .and_then(|rx| rx.recv_timeout(GLASS_WAIT).ok().flatten())
            .or_else(|| gfx::capture_screen(self.pos.0, self.pos.1, self.size.0, self.size.1))
            .unwrap_or_else(|| {
                let mut p = Pixmap::new(self.size.0.max(1), self.size.1.max(1)).unwrap();
                p.fill(Color::from_rgba8(0x30, 0x30, 0x30, 0xFF));
                p
            });
        if self.gpu.is_none() {
            self.gpu = GpuSurface::new(self.hwnd, "Switcher").ok();
        }
        if let Some(gpu) = self.gpu.as_mut() {
            let _ = gpu.resize(self.size.0, self.size.1);
            self.tag_seq = self.tag_seq.wrapping_add(1);
            let _ = gpu.upload_backdrop(self.tag_seq, &under);
            let _ = gpu.blur_backdrop(15.0 * self.s, true);
            self.last_gpu_gen = gpu.generation();
        }
        self.last_under = Some(under);

        self.shown = true;
        self.shown_at = (fade && crate::flyout::motion()).then(Instant::now);
        self.slide = None;
        self.render();
        unsafe {
            let _ = SetWindowPos(self.hwnd, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW);
        }
    }

    fn end(&mut self) {
        PANEL_SCREEN.with(|c| c.set(None));
        unsafe {
            let mut m = MSG::default();
            if !PeekMessageW(&mut m, self.hwnd, WM_SW_TAB, WM_SW_TAB, PM_NOREMOVE).as_bool() {
                ACTIVE.store(false, Ordering::Relaxed);
            }
            let _ = KillTimer(self.hwnd, TIMER_SHOW);
            let _ = KillTimer(self.hwnd, TIMER_POLL);
            if self.shown {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
        }
        self.last_under = None;
        ANIMATING.store(false, Ordering::Relaxed);
        FRAME_QUEUED.store(false, Ordering::Relaxed);
        self.shown = false;
        self.placed = ((i32::MIN, i32::MIN), (0, 0));
        self.under_job = None;
        self.dl.clear();
        if let Some(gpu) = self.gpu.as_mut() {
            gpu.release_transient();
        }
        self.label = None;
        self.shown_at = None;
        self.slide = None;
        self.apps.clear();
    }

    fn start(&mut self, back: bool) {
        self.this_screen = config::switcher_this_screen();
        self.per_window = config::switcher_per_window();
        self.first = 0;
        self.mon = target_monitor();
        self.collect();
        if self.apps.is_empty() {
            self.end();
            return;
        }
        self.place();
        self.want_icons();
        self.spawn_glass();
        let n = self.apps.len();
        self.sel = if n == 1 { 0 } else if back { n - 1 } else { 1 };
        self.reveal();
        dummy_key();
        unsafe {
            SetTimer(self.hwnd, TIMER_SHOW, SHOW_DELAY_MS, None);
            SetTimer(self.hwnd, TIMER_POLL, 50, None);
        }
    }

    fn reveal(&mut self) {
        let n = self.apps.len();
        let vis = self.vis.min(n);
        if vis == 0 {
            self.first = 0;
            return;
        }
        self.first = self.first.min(n - vis);
        if self.sel < self.first {
            self.first = self.sel;
        } else if self.sel >= self.first + vis {
            self.first = self.sel + 1 - vis;
        }
    }

    fn select(&mut self, i: usize) {
        if i == self.sel || i >= self.apps.len() {
            return;
        }
        let now = Instant::now();
        self.slide = (self.shown && crate::flyout::motion()).then(|| (self.highlight_x(now), now));
        self.sel = i;
        self.reveal();
        self.render();
    }

    fn step(&mut self, back: bool) {
        let n = self.apps.len();
        if n == 0 {
            return;
        }
        self.select(if back { (self.sel + n - 1) % n } else { (self.sel + 1) % n });
    }

    fn commit(&mut self) {
        let wins = self.apps.get(self.sel).map(|a| a.wins.clone()).unwrap_or_default();
        self.end();
        let Some(&front) = wins.first() else { return };
        let hidden = crate::genie::take_hidden(&wins);
        if let Some(&first) = hidden.first() {
            crate::genie::restore_async(first, hidden);
            return;
        }
        if wins.len() > 1 && wins.iter().all(|&h| unsafe { IsIconic(h).as_bool() }) {
            crate::genie::restore_all(front, &wins);
        } else {
            shell::activate(front);
        }
    }

    fn cycle_app_windows(&mut self, back: bool) {
        let fg = unsafe { GetForegroundWindow() };
        let wins: Vec<AppWindow> = self.shell.app_windows().into_iter().filter(|w| self.lists(w.hwnd)).collect();
        let Some(cur) = wins.iter().find(|w| w.hwnd == fg) else { return };
        let key = app_key(cur);
        let group: Vec<HWND> = wins.iter().filter(|w| app_key(w) == key).map(|w| w.hwnd).collect();
        let live: Vec<HWND> = group.iter().copied().filter(|&h| !unsafe { IsIconic(h).as_bool() }).collect();
        let cycle = if live.is_empty() { group } else { live };
        let n = cycle.len();
        if n < 2 {
            return;
        }
        let next = if back { cycle[1] } else { cycle[n - 1] };
        dummy_key();
        shell::activate(next);
        if back {
            unsafe {
                let _ = SetWindowPos(fg, cycle[n - 1], 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
            }
        }
    }

    fn quit_selected(&mut self) {
        if self.sel >= self.apps.len() {
            return;
        }
        let a = self.apps.remove(self.sel);
        let targets: Vec<(isize, u32)> = a.wins.iter().map(|&h| (h.0 as isize, shell::window_pid(h))).collect();
        self.end();
        crate::alert::confirm_close_all(&a.name, targets);
    }

    fn hide_selected(&mut self) {
        if let Some(a) = self.apps.get(self.sel) {
            crate::genie::remember_hidden(&a.wins);
            crate::genie::minimize_all(&a.wins);
        }
    }
}

thread_local! {
    static STATE: std::cell::RefCell<Option<Switcher>> = const { std::cell::RefCell::new(None) };
}

fn with<R>(f: impl FnOnce(&mut Switcher) -> R) -> Option<R> {
    STATE.with(|st| st.try_borrow_mut().ok().and_then(|mut b| b.as_mut().map(f)))
}

fn key_input(vk: u16, up: bool) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(vk),
                dwFlags: if up { KEYEVENTF_KEYUP } else { KEYBD_EVENT_FLAGS(0) },
                ..Default::default()
            },
        },
    }
}

fn dummy_key() {
    unsafe {
        SendInput(&[key_input(0xE8, false), key_input(0xE8, true)], size_of::<INPUT>() as i32);
    }
}

fn down(vk: i32) -> bool {
    unsafe { GetAsyncKeyState(vk) < 0 }
}

fn post(msg: u32, wp: usize) {
    unsafe {
        let _ = PostMessageW(Switcher::hwnd(), msg, WPARAM(wp), LPARAM(0));
    }
}

unsafe extern "system" fn kb_proc(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if code < 0 {
        return CallNextHookEx(HHOOK::default(), code, wp, lp);
    }
    let k = &*(lp.0 as *const KBDLLHOOKSTRUCT);
    let vk = k.vkCode as u16;
    if vk == 0xE8 && k.flags.0 & LLKHF_INJECTED.0 != 0 {
        return CallNextHookEx(HHOOK::default(), code, wp, lp);
    }
    let is_down = matches!(wp.0 as u32, WM_KEYDOWN | WM_SYSKEYDOWN);
    let alt = k.flags.0 & LLKHF_ALTDOWN.0 != 0 || down(VK_MENU.0 as i32);
    let active = ACTIVE.load(Ordering::Relaxed);

    if vk == VK_TAB.0 && alt && !down(VK_LWIN.0 as i32) && !down(VK_RWIN.0 as i32) {
        if is_down {
            if !active {
                ACTIVE.store(true, Ordering::Relaxed);
            }
            post(WM_SW_TAB, down(VK_SHIFT.0 as i32) as usize);
        }
        return LRESULT(1);
    }
    if vk == VK_OEM_3.0 && alt && !active && BACKTICK.load(Ordering::Relaxed) && !down(VK_LWIN.0 as i32) && !down(VK_RWIN.0 as i32) {
        if is_down {
            post(WM_SW_CYCLE, down(VK_SHIFT.0 as i32) as usize);
        }
        return LRESULT(1);
    }
    if !active {
        return CallNextHookEx(HHOOK::default(), code, wp, lp);
    }
    if !is_down && (vk == VK_LMENU.0 || vk == VK_RMENU.0 || vk == VK_MENU.0) {
        ACTIVE.store(false, Ordering::Relaxed);
        post(WM_SW_COMMIT, 0);
        return CallNextHookEx(HHOOK::default(), code, wp, lp);
    }
    let msg = match VIRTUAL_KEY(vk) {
        VK_ESCAPE => Some((WM_SW_CANCEL, 0)),
        VK_LEFT => Some((WM_SW_MOVE, 0)),
        VK_RIGHT => Some((WM_SW_MOVE, 1)),
        VK_HOME => Some((WM_SW_MOVE, 2)),
        VK_END => Some((WM_SW_MOVE, 3)),
        VK_RETURN => Some((WM_SW_COMMIT, 0)),
        VK_Q => Some((WM_SW_QUIT, 0)),
        VK_H => Some((WM_SW_HIDE, 0)),
        _ => None,
    };
    if let Some((m, w)) = msg {
        if is_down {
            if m == WM_SW_CANCEL || m == WM_SW_COMMIT {
                ACTIVE.store(false, Ordering::Relaxed);
            }
            post(m, w);
        }
        return LRESULT(1);
    }
    CallNextHookEx(HHOOK::default(), code, wp, lp)
}

unsafe extern "system" fn wndproc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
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
        WM_SW_TAB => {
            with(|s| if s.apps.is_empty() { s.start(wp.0 == 1) } else { s.step(wp.0 == 1) });
            return LRESULT(0);
        }
        WM_SW_CYCLE => {
            with(|s| s.cycle_app_windows(wp.0 == 1));
            return LRESULT(0);
        }
        WM_SW_MOVE => {
            with(|s| match wp.0 {
                2 => s.select(0),
                3 => s.select(s.apps.len().saturating_sub(1)),
                _ => s.step(wp.0 == 0),
            });
            return LRESULT(0);
        }
        WM_SW_COMMIT => {
            with(|s| s.commit());
            return LRESULT(0);
        }
        WM_SW_CANCEL => {
            with(|s| s.end());
            return LRESULT(0);
        }
        WM_SW_QUIT => {
            with(|s| s.quit_selected());
            return LRESULT(0);
        }
        WM_SW_HIDE => {
            with(|s| s.hide_selected());
            return LRESULT(0);
        }
        WM_SW_ICON => {
            with(|s| s.icons_in());
            return LRESULT(0);
        }
        WM_SW_FRAME => {
            FRAME_QUEUED.store(false, Ordering::Relaxed);
            with(|s| s.render());
            return LRESULT(0);
        }
        WM_TIMER if wp.0 == TIMER_SHOW => {
            let _ = KillTimer(h, TIMER_SHOW);
            with(|s| s.show(true));
            return LRESULT(0);
        }
        WM_TIMER if wp.0 == TIMER_POLL => {
            if !down(VK_MENU.0 as i32) {
                with(|s| if !s.apps.is_empty() { s.commit() });
            }
            return LRESULT(0);
        }
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        WM_MOUSEMOVE => {
            let (x, y) = ((lp.0 & 0xFFFF) as i16 as f32, ((lp.0 >> 16) & 0xFFFF) as i16 as f32);
            with(|s| {
                if let Some(i) = s.cell_at(x, y) {
                    s.select(i);
                }
            });
            return LRESULT(0);
        }
        WM_LBUTTONUP => {
            let (x, y) = ((lp.0 & 0xFFFF) as i16 as f32, ((lp.0 >> 16) & 0xFFFF) as i16 as f32);
            with(|s| {
                if let Some(i) = s.cell_at(x, y) {
                    s.sel = i;
                    s.commit();
                }
            });
            return LRESULT(0);
        }
        _ => {}
    }
    DefWindowProcW(h, msg, wp, lp)
}

/// Whether Alt+` cycles windows (the AltBacktick setting): set on the app's thread at start and on each change.
pub fn set_backtick(on: bool) {
    BACKTICK.store(on, Ordering::Relaxed);
}

/// Start the switcher thread: its window, the keyboard hook and a message loop.
pub fn start() {
    std::thread::spawn(|| unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let hinst = GetModuleHandleW(None).unwrap();
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: hinst.into(),
            lpszClassName: w!("MacDockSwitcher"),
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            ..Default::default()
        };
        RegisterClassW(&wc);
        let Ok(hwnd) = CreateWindowExW(
            WS_EX_NOREDIRECTIONBITMAP | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST,
            w!("MacDockSwitcher"),
            w!("MacDock Switcher"),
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
        HWND_SW.store(hwnd.0 as isize, Ordering::Relaxed);
        let vdm: Option<IVirtualDesktopManager> = CoCreateInstance(&VirtualDesktopManager, None, CLSCTX_ALL).ok();
        let sw = Switcher {
            hwnd,
            shell: Shell::default(),
            icons: HashMap::new(),
            icon_px: 0,
            loader: None,
            apps: Vec::new(),
            sel: 0,
            shown: false,
            s: 1.0,
            pos: (0, 0),
            size: (1, 1),
            placed: ((i32::MIN, i32::MIN), (0, 0)),
            cell: 1.0,
            under_job: None,
            last_under: None,
            gpu: GpuSurface::new(hwnd, "Switcher").ok(),
            last_gpu_gen: 0,
            dl: GpuDrawList::new(),
            tag_seq: 0,
            label: None,
            shown_at: None,
            slide: None,
            vdm,
            mon: target_monitor(),
            this_screen: true,
            per_window: false,
            vis: 0,
            first: 0,
        };
        STATE.with(|st| *st.borrow_mut() = Some(sw));
        with(|s| {
            s.collect();
            s.place();
            s.want_icons();
            s.apps.clear();
        });
        hook_thread();
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, HWND::default(), 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    });
}

fn hook_thread() {
    std::thread::spawn(|| unsafe {
        let hinst = GetModuleHandleW(None).unwrap();
        let Ok(hook) = SetWindowsHookExW(WH_KEYBOARD_LL, Some(kb_proc), hinst, 0) else { return };
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, HWND::default(), 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        let _ = UnhookWindowsHookEx(hook);
    });
}

/// Render a representative Switcher surface frame offscreen via D3D11 readback for `--verify-surfaces`.
pub fn render_offscreen_sample(out_dir: &Path) -> Result<SurfaceTelemetry, String> {
    let s = 1.5f32;
    let cell = (ICON + 2.0 * CELL_PAD) * s;
    let n = 4usize;
    let pw = 2.0 * PAD * s + n as f32 * cell;
    let ph = PAD * s + cell + NAME_H * s + PAD * s * 0.5;
    let size = ((pw + 2.0 * MARGIN * s).ceil() as u32, (ph + 2.0 * MARGIN * s).ceil() as u32);
    let mut icons = HashMap::new();
    let colors = [
        (46, 148, 255),
        (52, 199, 89),
        (255, 149, 0),
        (175, 82, 222),
    ];
    let names = ["Code", "Finder", "Terminal", "Settings"];
    let mut apps = Vec::new();
    for (i, (&col, &nm)) in colors.iter().zip(names.iter()).enumerate() {
        let mut pm = Pixmap::new(96, 96).ok_or("Switcher sample icon")?;
        pm.fill(Color::from_rgba8(col.2, col.1, col.0, 255));
        let key = format!("sample:{i}");
        icons.insert(
            key.clone(),
            Icon { name: nm.into(), src: String::new(), exe: None, pm: Some(pm), px: 96, asked: 96 },
        );
        apps.push(App { key: key.clone(), name: nm.into(), wins: Vec::new(), icon: key });
    }
    let mut sw = Switcher {
        hwnd: HWND::default(),
        shell: Shell::default(),
        icons,
        icon_px: 96,
        loader: None,
        apps,
        sel: 1,
        shown: true,
        s,
        pos: (0, 0),
        size,
        placed: ((0, 0), size),
        cell,
        under_job: None,
        last_under: None,
        gpu: Some(GpuSurface::new_offscreen("Switcher", size.0, size.1).map_err(|e| format!("Switcher offscreen init: {e}"))?),
        last_gpu_gen: 0,
        dl: GpuDrawList::new(),
        tag_seq: 1,
        label: None,
        shown_at: None,
        slide: None,
        vdm: None,
        mon: 0,
        this_screen: false,
        per_window: false,
        vis: n,
        first: 0,
    };
    let mut under = Pixmap::new(size.0, size.1).ok_or("Switcher sample under")?;
    under.fill(Color::from_rgba8(54, 62, 82, 255));
    if let Some(gpu) = sw.gpu.as_mut() {
        let _ = gpu.upload_backdrop(1, &under);
        let _ = gpu.blur_backdrop(15.0 * s, true);
    }
    sw.ensure_label();
    sw.populate_draw_list(Instant::now());
    let pm = sw
        .gpu
        .as_mut()
        .unwrap()
        .render_offscreen(&mut sw.dl, FrameOpts::default(), size.0, size.1)
        .map_err(|e| format!("Switcher offscreen render: {e}"))?;
    if !GpuSurface::write_png(&pm, &out_dir.join("Switcher.png")) {
        return Err("Switcher write_png failed".into());
    }
    gpu_ui::snapshot_telemetry()
        .into_iter()
        .find(|t| t.name == "Switcher")
        .ok_or_else(|| "Switcher telemetry missing".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listed_keeps_current_desktop_and_optionally_this_screen() {
        assert!(listed(true, 1, true, 1));
        assert!(!listed(true, 2, true, 1));
        assert!(listed(true, 2, false, 1));
        assert!(!listed(false, 1, true, 1));
        assert!(!listed(false, 2, false, 1));
    }

    const S: f32 = 1.25;
    const PX: f32 = 40.0 * S;

    #[test]
    fn name_x_keeps_a_long_name_inside_a_one_app_panel() {
        let pw = 185.0;
        assert_eq!(name_x(PX + 16.0 * S + 72.5, 165.0, PX, pw, S), 65.0);
        assert_eq!(name_x(PX + 100.0, 300.0, PX, pw, S), 65.0);
    }

    #[test]
    fn name_x_centres_a_short_name_and_stops_at_both_edges() {
        let pw = 500.0;
        assert_eq!(name_x(PX + 100.0, 100.0, PX, pw, S), PX + 50.0);
        assert_eq!(name_x(PX + 20.0, 100.0, PX, pw, S), 65.0);
        assert_eq!(name_x(PX + 460.0, 100.0, PX, pw, S), 435.0);
    }

    #[test]
    fn switcher_offscreen_gpu_render_succeeds() {
        let dir = std::env::temp_dir().join(format!("macdock_switcher_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let tele = render_offscreen_sample(&dir).expect("switcher render_offscreen_sample");
        assert_eq!(tele.backend, "d3d11_dcomp");
        assert!(tele.frames_presented >= 1);
        assert!(dir.join("Switcher.png").is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
