//! Lightweight native Rust Volume & Mute HUD OSD.
//!
//! Replaces Windows's heavy `ShellExperienceHost.exe` volume flyout with a sleek macOS-style
//! translucent pill that renders strictly on demand and frees its pixel surface when hidden
//! (0 bytes of graphics memory when idle).

use std::cell::RefCell;
use std::time::Instant;

use tiny_skia::{Color, FillRule, LineCap, Paint, PathBuilder, PixmapPaint, Stroke, Transform};
use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, KillTimer, RegisterClassW, SetTimer, ShowWindow, HMENU, SW_HIDE,
    SW_SHOWNOACTIVATE, WM_TIMER, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_EX_TRANSPARENT, WS_POPUP,
};

use crate::display::Display;
use crate::gfx::{self, Font, Surface};
use crate::sysctl;

const W_DIP: f32 = 224.0;
const H_DIP: f32 = 48.0;
const PAD_DIP: f32 = 12.0; // shadow room
const HOLD_MS: f32 = 1250.0;
const FADE_MS: f32 = 240.0;

const TIMER_SETTLE: usize = 1;
const TIMER_FADE: usize = 2;

struct OsdState {
    hwnd: HWND,
    surface: Option<Surface>,
    shown_at: Instant,
    visible: bool,
}

thread_local! {
    static OSD: RefCell<Option<OsdState>> = const { RefCell::new(None) };
}

fn ensure_hwnd() -> Option<HWND> {
    OSD.with(|cell| {
        if let Some(st) = cell.borrow().as_ref() {
            return Some(st.hwnd);
        }
        unsafe {
            let hinst = GetModuleHandleW(None).ok()?;
            let class = w!("MacDockRustOsd");
            let wc = WNDCLASSW {
                lpfnWndProc: Some(osd_wndproc),
                hInstance: hinst.into(),
                lpszClassName: class,
                ..Default::default()
            };
            RegisterClassW(&wc);
            let hwnd = CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE,
                class,
                w!(""),
                WS_POPUP,
                0,
                0,
                1,
                1,
                HWND::default(),
                HMENU::default(),
                hinst,
                None,
            )
            .ok()?;
            *cell.borrow_mut() = Some(OsdState {
                hwnd,
                surface: None,
                shown_at: Instant::now(),
                visible: false,
            });
            Some(hwnd)
        }
    })
}

/// Schedule an OSD refresh after a brief 25ms settle so Core Audio reflects the new step.
pub fn trigger_volume() {
    let Some(hwnd) = ensure_hwnd() else { return };
    unsafe {
        let _ = SetTimer(hwnd, TIMER_SETTLE, 25, None);
    }
}

pub fn shutdown() {
    OSD.with(|cell| {
        if let Some(mut st) = cell.borrow_mut().take() {
            st.surface = None;
            unsafe {
                let _ = KillTimer(st.hwnd, TIMER_SETTLE);
                let _ = KillTimer(st.hwnd, TIMER_FADE);
                let _ = DestroyWindow(st.hwnd);
            }
        }
    });
}

fn paint_and_show() {
    let Some(vol) = sysctl::volume() else { return };
    let pct = (vol * 100.0).round().clamp(0.0, 100.0) as u32;
    let muted = vol <= 0.001;

    let disp = Display::primary();
    let (_, _, dpi) = disp.dimensions();
    let s = dpi as f32;
    let total_w = ((W_DIP + PAD_DIP * 2.0) * s).ceil() as u32;
    let total_h = ((H_DIP + PAD_DIP * 2.0) * s).ceil() as u32;

    let mut sf = match Surface::new(total_w, total_h) {
        Some(sf) => sf,
        None => return,
    };

    {
        let mut pm = sf.pixmap();
        pm.fill(Color::TRANSPARENT);

        let ox = PAD_DIP * s;
        let oy = PAD_DIP * s;
        let pw = W_DIP * s;
        let ph = H_DIP * s;
        let r = ph * 0.5;

        // Soft drop shadow
        if let Some(sh_path) = gfx::rrect(ox, oy + 3.0 * s, pw, ph, r) {
            let mut sh = Paint::default();
            sh.anti_alias = true;
            sh.set_color_rgba8(0, 0, 0, 82);
            pm.fill_path(&sh_path, &sh, FillRule::Winding, Transform::identity(), None);
        }

        // Dark frosted pill body (BGRA)
        if let Some(body) = gfx::rrect(ox, oy, pw, ph, r) {
            let mut fill = Paint::default();
            fill.anti_alias = true;
            fill.set_color_rgba8(0x22, 0x1E, 0x1D, 0xE6);
            pm.fill_path(&body, &fill, FillRule::Winding, Transform::identity(), None);

            // Crisp specular 1px rim
            let mut rim = Paint::default();
            rim.anti_alias = true;
            rim.set_color_rgba8(255, 255, 255, 58);
            pm.stroke_path(
                &body,
                &rim,
                &Stroke { width: (1.0 * s).max(1.0), ..Default::default() },
                Transform::identity(),
                None,
            );
        }

        // Vector speaker glyph on the left
        draw_speaker(&mut pm, ox + 16.0 * s, oy + ph * 0.5, s, vol, muted);

        // Rounded volume track + fill bar
        let bx = ox + 46.0 * s;
        let bw = pw - 96.0 * s;
        let bh = 6.0 * s;
        let by = oy + (ph - bh) * 0.5;
        if let Some(track) = gfx::rrect(bx, by, bw, bh, bh * 0.5) {
            let mut p = Paint::default();
            p.anti_alias = true;
            p.set_color_rgba8(255, 255, 255, 56);
            pm.fill_path(&track, &p, FillRule::Winding, Transform::identity(), None);
        }
        if !muted && vol > 0.01 {
            let fw = (bw * vol.clamp(0.0, 1.0)).max(bh);
            if let Some(bar) = gfx::rrect(bx, by, fw, bh, bh * 0.5) {
                let mut p = Paint::default();
                p.anti_alias = true;
                // Crisp luminous white-silver fill (macOS HUD style)
                p.set_color_rgba8(255, 250, 248, 245);
                pm.fill_path(&bar, &p, FillRule::Winding, Transform::identity(), None);
            }
        }

        // Percentage readout on the right
        let label = if muted { "0%".to_string() } else { format!("{pct}%") };
        let font = Font {
            face: gfx::ui_face(),
            px: (12.5 * s).round() as i32,
            weight: 600,
        };
        if let Some(txt) = gfx::text_ex(&label, font, (240, 240, 245)) {
            let tx = (ox + pw - 16.0 * s - txt.width() as f32).round() as i32;
            let ty = (oy + (ph - txt.height() as f32) * 0.5).round() as i32;
            pm.draw_pixmap(tx, ty, txt.as_ref(), &PixmapPaint::default(), Transform::identity(), None);
        }
    }

    // Center horizontally above the dock region (84% down the primary screen)
    let r = disp.rect;
    let x = r.left + ((r.right - r.left) - total_w as i32) / 2;
    let y = r.top + (((r.bottom - r.top) as f32) * 0.84) as i32 - total_h as i32;

    OSD.with(|cell| {
        if let Some(st) = cell.borrow_mut().as_mut() {
            sf.present_alpha(st.hwnd, x, y, 255);
            st.surface = Some(sf);
            st.shown_at = Instant::now();
            if !st.visible {
                st.visible = true;
                unsafe {
                    let _ = ShowWindow(st.hwnd, SW_SHOWNOACTIVATE);
                }
            }
            unsafe {
                let _ = SetTimer(st.hwnd, TIMER_FADE, 16, None);
            }
        }
    });
}

fn draw_speaker(pm: &mut tiny_skia::PixmapMut<'_>, x: f32, cy: f32, s: f32, vol: f32, muted: bool) {
    let mut pb = PathBuilder::new();
    pb.move_to(x, cy - 3.5 * s);
    pb.line_to(x + 4.5 * s, cy - 3.5 * s);
    pb.line_to(x + 9.5 * s, cy - 8.0 * s);
    pb.line_to(x + 9.5 * s, cy + 8.0 * s);
    pb.line_to(x + 4.5 * s, cy + 3.5 * s);
    pb.line_to(x, cy + 3.5 * s);
    pb.close();
    if let Some(cone) = pb.finish() {
        let mut p = Paint::default();
        p.anti_alias = true;
        if muted {
            p.set_color_rgba8(170, 170, 178, 195);
        } else {
            p.set_color_rgba8(248, 248, 252, 245);
        }
        pm.fill_path(&cone, &p, FillRule::Winding, Transform::identity(), None);
    }

    let mut stroke_p = Paint::default();
    stroke_p.anti_alias = true;
    let stroke = Stroke {
        width: (1.6 * s).max(1.2),
        line_cap: LineCap::Round,
        ..Default::default()
    };

    if muted {
        // Red diagonal mute cross
        stroke_p.set_color_rgba8(58, 69, 255, 245); // BGRA for #FF453A
        let mut xb = PathBuilder::new();
        xb.move_to(x + 12.5 * s, cy - 4.0 * s);
        xb.line_to(x + 18.5 * s, cy + 4.0 * s);
        xb.move_to(x + 18.5 * s, cy - 4.0 * s);
        xb.line_to(x + 12.5 * s, cy + 4.0 * s);
        if let Some(xp) = xb.finish() {
            pm.stroke_path(&xp, &stroke_p, &stroke, Transform::identity(), None);
        }
    } else {
        stroke_p.set_color_rgba8(248, 248, 252, 230);
        let levels = if vol > 0.65 { 2 } else if vol > 0.05 { 1 } else { 0 };
        for lv in 0..levels {
            let rad = (4.5 + lv as f32 * 3.8) * s;
            let cx = x + 10.5 * s;
            let mut ab = PathBuilder::new();
            for step in 0..=10 {
                let a = (-0.75 + 1.5 * step as f32 / 10.0) as f32;
                let px = cx + rad * a.cos();
                let py = cy + rad * a.sin();
                if step == 0 {
                    ab.move_to(px, py);
                } else {
                    ab.line_to(px, py);
                }
            }
            if let Some(arc) = ab.finish() {
                pm.stroke_path(&arc, &stroke_p, &stroke, Transform::identity(), None);
            }
        }
    }
}

fn fade_tick(hwnd: HWND) {
    OSD.with(|cell| {
        let mut guard = cell.borrow_mut();
        let Some(st) = guard.as_mut() else { return };
        let ms = st.shown_at.elapsed().as_secs_f32() * 1000.0;
        if ms < HOLD_MS {
            return;
        }
        let t = ((ms - HOLD_MS) / FADE_MS).clamp(0.0, 1.0);
        if t >= 1.0 {
            st.visible = false;
            st.surface = None; // Release DIB memory immediately when hidden!
            unsafe {
                let _ = KillTimer(hwnd, TIMER_FADE);
                let _ = ShowWindow(hwnd, SW_HIDE);
            }
        } else {
            let alpha = ((1.0 - t) * 255.0).round() as u8;
            gfx::set_alpha(hwnd, alpha);
        }
    });
}

unsafe extern "system" fn osd_wndproc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_TIMER {
        if wp.0 == TIMER_SETTLE {
            let _ = KillTimer(h, TIMER_SETTLE);
            paint_and_show();
            return LRESULT(0);
        }
        if wp.0 == TIMER_FADE {
            fade_tick(h);
            return LRESULT(0);
        }
    }
    DefWindowProcW(h, msg, wp, lp)
}
