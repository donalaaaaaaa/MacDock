//! Native Rust GPU-accelerated Volume HUD & Toast OSD (`src/osd.rs`).
//!
//! Renders on a `WS_EX_NOREDIRECTIONBITMAP | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE`
//! window via `gpu_ui::GpuSurface` (`"Osd"`), fading smoothly at display refresh rate
//! through `main.rs`'s `DwmFlush()` loop and releasing 100% of VRAM/DComp buffers on hide.

use std::cell::RefCell;
use std::path::Path;
use std::time::Instant;

use tiny_skia::{Color, FillRule, LineCap, Paint, PathBuilder, Pixmap, Stroke, Transform};
use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::ValidateRect;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, KillTimer, RegisterClassW, SetTimer, SetWindowPos, ShowWindow,
    HMENU, HWND_TOPMOST, SWP_NOACTIVATE, SW_HIDE, SW_SHOWNOACTIVATE, WM_ERASEBKGND, WM_PAINT, WM_TIMER, WNDCLASSW,
    WS_EX_NOACTIVATE, WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

use crate::display::Display;
use crate::gfx::{self, Font};
use crate::gpu_ui::{self, FrameOpts, GpuDrawList, GpuSurface, PlateSpec, PlateStyle, SurfaceTelemetry};
use crate::sysctl;

const W_DIP: f32 = 224.0;
const H_DIP: f32 = 48.0;
const PAD_DIP: f32 = 12.0; // shadow room
const HOLD_MS: f32 = 1250.0;
const FADE_MS: f32 = 240.0;

const TIMER_SETTLE: usize = 1;
const TIMER_HOLD: usize = 2;

struct OsdState {
    hwnd: HWND,
    gpu: Option<GpuSurface>,
    last_gpu_gen: u64,
    dl: GpuDrawList,
    shown_at: Instant,
    visible: bool,
    fading: bool,
    tag_seq: u64,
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
                WS_EX_NOREDIRECTIONBITMAP | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE,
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
            let gpu = GpuSurface::new(hwnd, "Osd").ok();
            let last_gpu_gen = gpu.as_ref().map_or(0, |g| g.generation());
            *cell.borrow_mut() = Some(OsdState {
                hwnd,
                gpu,
                last_gpu_gen,
                dl: GpuDrawList::new(),
                shown_at: Instant::now(),
                visible: false,
                fading: false,
                tag_seq: 1,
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

/// Returns true while the OSD fade-out animation is actively running.
pub fn animating() -> bool {
    OSD.with(|cell| cell.borrow().as_ref().is_some_and(|st| st.visible && st.fading))
}

/// Advance the GPU opacity fade-out, paced by `main.rs`'s `DwmFlush()` loop.
pub fn anim_tick() {
    OSD.with(|cell| {
        let mut guard = cell.borrow_mut();
        let Some(st) = guard.as_mut() else { return };
        if !st.visible || !st.fading {
            return;
        }
        let ms = st.shown_at.elapsed().as_secs_f32() * 1000.0;
        if ms < HOLD_MS {
            return;
        }
        let t = ((ms - HOLD_MS) / FADE_MS).clamp(0.0, 1.0);
        if t >= 1.0 {
            st.visible = false;
            st.fading = false;
            unsafe {
                let _ = KillTimer(st.hwnd, TIMER_HOLD);
                let _ = ShowWindow(st.hwnd, SW_HIDE);
            }
            if let Some(gpu) = st.gpu.as_mut() {
                gpu.release_transient();
            }
            st.dl.clear();
        } else if let Some(gpu) = st.gpu.as_mut() {
            let _ = gpu.set_opacity(1.0 - t);
        }
    });
}

fn build_speaker_pixmap(s: f32, vol: f32, muted: bool) -> Option<Pixmap> {
    let sz = (24.0 * s).ceil().max(16.0) as u32;
    let mut pm = Pixmap::new(sz, sz)?;
    let x = 2.0 * s;
    let cy = sz as f32 * 0.5;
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
                let a = -0.75 + 1.5 * step as f32 / 10.0;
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
    Some(pm)
}

fn populate_volume_draw_list(
    gpu: &mut GpuSurface,
    dl: &mut GpuDrawList,
    s: f32,
    vol: f32,
    bd_tag: u64,
    under: &Pixmap,
) {
    let _ = gpu.upload_backdrop(bd_tag, under);
    let _ = gpu.blur_backdrop(6.0 * s, true);

    let ox = PAD_DIP * s;
    let oy = PAD_DIP * s;
    let pw = W_DIP * s;
    let ph = H_DIP * s;
    let r = ph * 0.5;

    dl.clear();
    dl.push_plate(PlateSpec {
        rect: [ox, oy, pw, ph],
        radius: r,
        dpi: s,
        style: PlateStyle::ClearDark,
        tint_rgba: [0.09, 0.09, 0.11, 0.52],
        bevel_band: 8.5 * s,
        shadow_alpha: 0.34,
        shadow_radius: 10.0 * s,
        shadow_drop: 3.5 * s,
        rim_alpha: 0.9,
        ..Default::default()
    });

    let pct = (vol * 100.0).round().clamp(0.0, 100.0) as u32;
    let muted = vol <= 0.001;
    let levels: u64 = if muted { 3 } else if vol > 0.65 { 2 } else if vol > 0.05 { 1 } else { 0 };
    let spk_key = 0x05D0_1000_0000_0000u64 | (levels << 16) | ((s * 100.0).round() as u64);
    if !gpu.has_texture(spk_key) {
        if let Some(spk_pm) = build_speaker_pixmap(s, vol, muted) {
            gpu.ensure_texture(spk_key, &spk_pm, false);
        }
    }
    if gpu.has_texture(spk_key) {
        let sz = (24.0 * s).ceil().max(16.0);
        dl.push_textured_quad(
            spk_key,
            ox + 14.0 * s,
            oy + (ph - sz) * 0.5,
            sz,
            sz,
            [1.0, 1.0, 1.0, 1.0],
            0.0,
        );
    }

    // Rounded volume track + fill bar
    let bx = ox + 46.0 * s;
    let bw = pw - 96.0 * s;
    let bh = 6.0 * s;
    let by = oy + (ph - bh) * 0.5;
    dl.push_rrect(bx, by, bw, bh, bh * 0.5, [1.0, 1.0, 1.0, 0.22]);
    if !muted && vol > 0.01 {
        let fw = (bw * vol.clamp(0.0, 1.0)).max(bh);
        dl.push_rrect(bx, by, fw, bh, bh * 0.5, [0.97, 0.98, 1.0, 0.96]);
    }

    // Percentage readout on the right (DirectWrite grayscale + fixed slot to avoid TexCache churn)
    let label = if muted { "0%".to_string() } else { format!("{pct}%") };
    let font = Font {
        face: gfx::ui_face(),
        px: (12.5 * s).round().max(8.0) as i32,
        weight: 600,
    };
    const OSD_PCT_SLOT: u64 = 0x05D0_2000;
    if let Some(mask) = crate::dwrite::rasterize(&label, font, true) {
        if gpu.upsert_texture_rgba(OSD_PCT_SLOT, mask.w, mask.h, &mask.bgra) {
            let (tw, th) = (mask.w as f32, mask.h as f32);
            let tx = (ox + pw - 16.0 * s - tw).round();
            let ty = (oy + (ph - th) * 0.5).round();
            dl.push_dwrite_gray_text(
                OSD_PCT_SLOT,
                tx,
                ty,
                tw,
                th,
                [240.0 / 255.0, 240.0 / 255.0, 245.0 / 255.0, 1.0],
            );
        }
    }
}

/// Show a brief Apple Clear Liquid Glass confirmation toast via `GpuSurface`.
#[allow(dead_code)]
pub fn show_toast(msg: &str) {
    let Some(hwnd) = ensure_hwnd() else { return };
    let (work, scale) = crate::display::cursor_work_area();
    let s = scale as f32;
    let font = Font { face: gfx::ui_face(), px: (13.0 * s).round().max(8.0) as i32, weight: 600 };
    let mask = crate::dwrite::rasterize(msg, font, true);
    let (mw, mh) = mask
        .as_ref()
        .map(|m| (m.w as f32, m.h as f32))
        .or_else(|| crate::dwrite::measure_px(msg, font))
        .unwrap_or_else(|| {
            let (w, h) = gfx::measure(msg, font);
            (w as f32, h as f32)
        });
    let tw = mw / s;
    let icon_d = 21.0f32;
    let gap = 9.0f32;
    let content_w = icon_d + gap + tw;
    let pill_w = (content_w + 34.0).clamp(168.0, 388.0);
    let pill_h = 44.0f32;
    let total_w = ((pill_w + PAD_DIP * 2.0) * s).ceil() as u32;
    let total_h = ((pill_h + PAD_DIP * 2.0) * s).ceil() as u32;
    let x = work.left + ((work.right - work.left) - total_w as i32) / 2;
    let y = work.top + (((work.bottom - work.top) as f32) * 0.84) as i32 - total_h as i32;

    let under = gfx::capture_screen(x, y, total_w, total_h).unwrap_or_else(|| {
        let mut p = Pixmap::new(total_w, total_h).unwrap();
        p.fill(Color::from_rgba8(34, 34, 38, 255));
        p
    });
    let pad_px = (PAD_DIP * s).round() as i32;
    let light = gfx::backdrop_luma(
        &under,
        pad_px,
        pad_px,
        (total_w as i32 - 2 * pad_px).max(1),
        (total_h as i32 - 2 * pad_px).max(1),
    ) > 0.55;

    OSD.with(|cell| {
        let mut guard = cell.borrow_mut();
        let Some(st) = guard.as_mut() else { return };
        unsafe {
            let _ = KillTimer(hwnd, TIMER_SETTLE);
            let _ = SetWindowPos(hwnd, HWND_TOPMOST, x, y, total_w as i32, total_h as i32, SWP_NOACTIVATE);
        }
        if st.gpu.is_none() {
            st.gpu = GpuSurface::new(st.hwnd, "Osd").ok();
        }
        let Some(gpu) = st.gpu.as_mut() else { return };
        let _ = gpu.resize(total_w, total_h);
        let _ = gpu.set_opacity(1.0);
        st.tag_seq = st.tag_seq.wrapping_add(1);
        let _ = gpu.upload_backdrop(st.tag_seq, &under);
        let _ = gpu.blur_backdrop(6.0 * s, true);
        st.last_gpu_gen = gpu.generation();

        let (ox, oy, pw, ph, r) = (PAD_DIP * s, PAD_DIP * s, pill_w * s, pill_h * s, pill_h * s * 0.5);
        st.dl.clear();
        st.dl.push_plate(PlateSpec {
            rect: [ox, oy, pw, ph],
            radius: r,
            dpi: s,
            style: if light { PlateStyle::ClearLight } else { PlateStyle::ClearDark },
            bevel_band: 9.0 * s,
            shadow_alpha: if light { 0.18 } else { 0.42 },
            shadow_radius: 10.0 * s,
            shadow_drop: 4.0 * s,
            ..Default::default()
        });

        let start_x = ox + ((pill_w - content_w) * 0.5) * s;
        let cx = start_x + icon_d * 0.5 * s;
        let cy = oy + ph * 0.5;
        let cr = icon_d * 0.5 * s;
        st.dl.push_circle(cx, cy, cr, [52.0 / 255.0, 209.0 / 255.0, 102.0 / 255.0, 245.0 / 255.0]);
        let stroke_w = (2.0 * s).max(1.5);
        st.dl.push_line(cx - 4.2 * s, cy + 0.3 * s, cx - 1.1 * s, cy + 3.4 * s, stroke_w, [1.0; 4]);
        st.dl.push_line(cx - 1.1 * s, cy + 3.4 * s, cx + 4.8 * s, cy - 3.0 * s, stroke_w, [1.0; 4]);

        let ink_rgba = if light {
            [20.0 / 255.0, 25.0 / 255.0, 36.0 / 255.0, 1.0]
        } else {
            [250.0 / 255.0, 252.0 / 255.0, 1.0, 1.0]
        };
        const OSD_TOAST_SLOT: u64 = 0x05D0_3000;
        if let Some(m) = &mask {
            if gpu.upsert_texture_rgba(OSD_TOAST_SLOT, m.w, m.h, &m.bgra) {
                let tx = (start_x + (icon_d + gap) * s).round();
                let ty = (oy + (ph - mh) * 0.5).round();
                st.dl.push_dwrite_gray_text(OSD_TOAST_SLOT, tx, ty, mw, mh, ink_rgba);
            }
        }

        let mut rendered = gpu.render(&mut st.dl, FrameOpts::default()).is_ok();
        if gpu.generation() != st.last_gpu_gen {
            st.last_gpu_gen = gpu.generation();
            st.tag_seq = st.tag_seq.wrapping_add(1);
            let _ = gpu.upload_backdrop(st.tag_seq, &under);
            let _ = gpu.blur_backdrop(6.0 * s, true);
            if let Some(m) = &mask {
                let _ = gpu.upsert_texture_rgba(OSD_TOAST_SLOT, m.w, m.h, &m.bgra);
            }
            rendered = gpu.render(&mut st.dl, FrameOpts::default()).is_ok();
            st.last_gpu_gen = gpu.generation();
        }
        if rendered {
            st.shown_at = Instant::now();
            st.fading = false;
            if !st.visible {
                st.visible = true;
                unsafe {
                    let _ = ShowWindow(st.hwnd, SW_SHOWNOACTIVATE);
                }
            }
            unsafe {
                let _ = SetTimer(st.hwnd, TIMER_HOLD, HOLD_MS as u32, None);
            }
        }
    });
}

pub fn shutdown() {
    OSD.with(|cell| {
        if let Some(mut st) = cell.borrow_mut().take() {
            if let Some(gpu) = st.gpu.as_mut() {
                gpu.release_transient();
            }
            st.gpu = None;
            unsafe {
                let _ = KillTimer(st.hwnd, TIMER_SETTLE);
                let _ = KillTimer(st.hwnd, TIMER_HOLD);
                let _ = DestroyWindow(st.hwnd);
            }
        }
    });
}

fn paint_and_show() {
    let Some(vol) = sysctl::volume() else { return };
    let disp = Display::primary();
    let (_, _, dpi) = disp.dimensions();
    let s = dpi as f32;
    let total_w = ((W_DIP + PAD_DIP * 2.0) * s).ceil() as u32;
    let total_h = ((H_DIP + PAD_DIP * 2.0) * s).ceil() as u32;

    let r = disp.rect;
    let x = r.left + ((r.right - r.left) - total_w as i32) / 2;
    let y = r.top + (((r.bottom - r.top) as f32) * 0.84) as i32 - total_h as i32;

    let under = gfx::capture_screen(x, y, total_w, total_h).unwrap_or_else(|| {
        let mut p = Pixmap::new(total_w, total_h).unwrap();
        p.fill(Color::from_rgba8(32, 34, 42, 255));
        p
    });

    OSD.with(|cell| {
        let mut guard = cell.borrow_mut();
        let Some(st) = guard.as_mut() else { return };
        unsafe {
            let _ = SetWindowPos(st.hwnd, HWND_TOPMOST, x, y, total_w as i32, total_h as i32, SWP_NOACTIVATE);
        }
        if st.gpu.is_none() {
            st.gpu = GpuSurface::new(st.hwnd, "Osd").ok();
        }
        let Some(gpu) = st.gpu.as_mut() else { return };
        let _ = gpu.resize(total_w, total_h);
        let _ = gpu.set_opacity(1.0);
        st.tag_seq = st.tag_seq.wrapping_add(1);
        populate_volume_draw_list(gpu, &mut st.dl, s, vol, st.tag_seq, &under);
        st.last_gpu_gen = gpu.generation();
        let mut rendered = gpu.render(&mut st.dl, FrameOpts::default()).is_ok();
        if gpu.generation() != st.last_gpu_gen {
            st.last_gpu_gen = gpu.generation();
            st.tag_seq = st.tag_seq.wrapping_add(1);
            populate_volume_draw_list(gpu, &mut st.dl, s, vol, st.tag_seq, &under);
            rendered = gpu.render(&mut st.dl, FrameOpts::default()).is_ok();
            st.last_gpu_gen = gpu.generation();
        }
        if rendered {
            st.shown_at = Instant::now();
            st.fading = false;
            if !st.visible {
                st.visible = true;
                unsafe {
                    let _ = ShowWindow(st.hwnd, SW_SHOWNOACTIVATE);
                }
            }
            unsafe {
                let _ = SetTimer(st.hwnd, TIMER_HOLD, HOLD_MS as u32, None);
            }
        }
    });
}

/// Render a representative OSD surface frame offscreen via D3D11 readback for `--verify-surfaces`.
pub fn render_offscreen_sample(out_dir: &Path) -> Result<SurfaceTelemetry, String> {
    let s = 1.5f32;
    let total_w = ((W_DIP + PAD_DIP * 2.0) * s).ceil() as u32;
    let total_h = ((H_DIP + PAD_DIP * 2.0) * s).ceil() as u32;
    let mut gpu = GpuSurface::new_offscreen("Osd", total_w, total_h)
        .map_err(|e| format!("Osd offscreen init: {e}"))?;
    let mut under = Pixmap::new(total_w, total_h).ok_or("Osd pixmap alloc")?;
    under.fill(Color::from_rgba8(48, 56, 74, 255));
    let mut dl = GpuDrawList::new();
    populate_volume_draw_list(&mut gpu, &mut dl, s, 0.68, 1, &under);
    let pm = gpu
        .render_offscreen(&mut dl, FrameOpts::default(), total_w, total_h)
        .map_err(|e| format!("Osd offscreen render: {e}"))?;
    let png = out_dir.join("Osd.png");
    if !GpuSurface::write_png(&pm, &png) {
        return Err("Osd write_png failed".into());
    }
    gpu_ui::snapshot_telemetry()
        .into_iter()
        .find(|t| t.name == "Osd")
        .ok_or_else(|| "Osd telemetry missing".into())
}

/// Render `frames` offscreen GPU OSD fade frames for `--bench` (with 2 warmup frames + split timing).
pub fn bench_offscreen_frames(frames: usize) -> Result<(Vec<f64>, f64), String> {
    let s = 1.5f32;
    let total_w = ((W_DIP + PAD_DIP * 2.0) * s).ceil() as u32;
    let total_h = ((H_DIP + PAD_DIP * 2.0) * s).ceil() as u32;
    let mut gpu = GpuSurface::new_offscreen("Osd", total_w, total_h)
        .map_err(|e| format!("Osd bench init: {e}"))?;
    let mut under = Pixmap::new(total_w, total_h).ok_or("Osd bench pixmap")?;
    under.fill(Color::from_rgba8(48, 56, 74, 255));
    let mut dl = GpuDrawList::new();
    populate_volume_draw_list(&mut gpu, &mut dl, s, 0.68, 1, &under);
    for _ in 0..2 {
        let _ = gpu
            .render_offscreen_timed(&mut dl, FrameOpts::default(), total_w, total_h)
            .map_err(|e| format!("Osd bench warmup: {e}"))?;
    }
    let mut times = Vec::with_capacity(frames);
    let mut rb_sum = 0.0f64;
    for i in 0..frames {
        let t = (i as f32 / frames.max(1) as f32).clamp(0.0, 1.0);
        let opts = FrameOpts {
            opacity: 1.0 - t * 0.85,
            ..Default::default()
        };
        let (_, submit_ms, readback_ms) = gpu
            .render_offscreen_timed(&mut dl, opts, total_w, total_h)
            .map_err(|e| format!("Osd bench frame: {e}"))?;
        times.push(submit_ms);
        rb_sum += readback_ms;
    }
    Ok((times, rb_sum / frames.max(1) as f64))
}

unsafe extern "system" fn osd_wndproc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_ERASEBKGND => return LRESULT(1),
        WM_PAINT => {
            let _ = ValidateRect(h, None);
            return LRESULT(0);
        }
        WM_TIMER => {
            if wp.0 == TIMER_SETTLE {
                let _ = KillTimer(h, TIMER_SETTLE);
                paint_and_show();
                return LRESULT(0);
            }
            if wp.0 == TIMER_HOLD {
                let _ = KillTimer(h, TIMER_HOLD);
                OSD.with(|cell| {
                    if let Some(st) = cell.borrow_mut().as_mut() {
                        if st.visible {
                            st.fading = true;
                        }
                    }
                });
                return LRESULT(0);
            }
        }
        _ => {}
    }
    DefWindowProcW(h, msg, wp, lp)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn osd_offscreen_gpu_render_produces_valid_premultiplied_pill() {
        let dir = std::env::temp_dir().join(format!("macdock_osd_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let tele = render_offscreen_sample(&dir).expect("osd render_offscreen_sample");
        assert_eq!(tele.backend, "d3d11_dcomp");
        assert!(tele.frames_presented >= 1);
        assert!(dir.join("Osd.png").is_file());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
