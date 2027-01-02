//! Crisp pixel-snapped vector icons + high-clarity separable Lanczos-3 icon resampler (premultiplied BGRA).

use std::hash::{Hash, Hasher};

use tiny_skia::{
    Color, FillRule, GradientStop, IntSize, LineCap, LineJoin, LinearGradient, Paint, PathBuilder, Pixmap, Point,
    SpreadMode, Stroke, Transform,
};

fn rgba_to_bgra(pm: &mut Pixmap) {
    for p in pm.data_mut().as_chunks_mut::<4>().0 {
        p.swap(0, 2);
    }
}

pub fn hash_key(tag: &str, parts: &[u64]) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    tag.hash(&mut h);
    parts.hash(&mut h);
    h.finish()
}

const MAX_RESIZE_DIM: u32 = 8192;
const MAX_ICON_DIM: u32 = 1024;

/// High-clarity separable Lanczos-3 resampler for premultiplied BGRA icons.
/// Produces noticeably crisper icon edges than bilinear/mipmaps at 150% DPI.
pub fn resize_lanczos3(src: &Pixmap, dst_w: u32, dst_h: u32) -> Option<Pixmap> {
    if dst_w == 0 || dst_h == 0 || dst_w > MAX_RESIZE_DIM || dst_h > MAX_RESIZE_DIM {
        return None;
    }
    let (sw, sh) = (src.width() as usize, src.height() as usize);
    let (dw, dh) = (dst_w as usize, dst_h as usize);
    if sw == 0 || sh == 0 || dw == 0 || dh == 0 {
        return None;
    }
    if sw == dw && sh == dh {
        return Some(src.clone());
    }
    let tmp_len = sh.checked_mul(dw)?.checked_mul(4)?;
    let out_len = dh.checked_mul(dw)?.checked_mul(4)?;
    const A: f32 = 3.0;
    let lanczos = |x: f32| -> f32 {
        let ax = x.abs();
        if ax < 1e-6 {
            1.0
        } else if ax >= A {
            0.0
        } else {
            let px = std::f32::consts::PI * ax;
            (px.sin() / px) * ((px / A).sin() / (px / A))
        }
    };
    let build_taps = |src_n: usize, dst_n: usize| -> Vec<(usize, Vec<f32>)> {
        let scale = src_n as f32 / dst_n as f32;
        let support = (A * scale.max(1.0)).ceil();
        let inv_scale = 1.0 / scale.max(1.0);
        (0..dst_n)
            .map(|i| {
                let center = (i as f32 + 0.5) * scale - 0.5;
                let left = (center - support).floor().max(0.0) as usize;
                let right = (center + support).ceil().min((src_n - 1) as f32) as usize;
                let mut w = Vec::with_capacity(right - left + 1);
                let mut sum = 0.0f32;
                for s in left..=right {
                    let v = lanczos((s as f32 - center) * inv_scale);
                    w.push(v);
                    sum += v;
                }
                let norm = if sum.abs() > 1e-6 { 1.0 / sum } else { 1.0 };
                for v in &mut w {
                    *v *= norm;
                }
                (left, w)
            })
            .collect()
    };

    let x_taps = build_taps(sw, dw);
    let y_taps = build_taps(sh, dh);
    let sdata = src.data();

    let mut tmp = vec![0.0f32; tmp_len];
    for y in 0..sh {
        let srow = y * sw * 4;
        let trow = y * dw * 4;
        for (x, (left, weights)) in x_taps.iter().enumerate() {
            let (mut b, mut g, mut r, mut a) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
            for (k, &w) in weights.iter().enumerate() {
                let o = srow + (*left + k) * 4;
                b += sdata[o] as f32 * w;
                g += sdata[o + 1] as f32 * w;
                r += sdata[o + 2] as f32 * w;
                a += sdata[o + 3] as f32 * w;
            }
            let o = trow + x * 4;
            tmp[o] = b;
            tmp[o + 1] = g;
            tmp[o + 2] = r;
            tmp[o + 3] = a;
        }
    }

    let mut out = vec![0u8; out_len];
    for (y, (top, weights)) in y_taps.iter().enumerate() {
        let orow = y * dw * 4;
        for x in 0..dw {
            let (mut b, mut g, mut r, mut a) = (0.0f32, 0.0f32, 0.0f32, 0.0f32);
            for (k, &w) in weights.iter().enumerate() {
                let o = ((*top + k) * dw + x) * 4;
                b += tmp[o] * w;
                g += tmp[o + 1] * w;
                r += tmp[o + 2] * w;
                a += tmp[o + 3] * w;
            }
            let au = a.round().clamp(0.0, 255.0) as u8;
            let max_c = au as f32;
            let o = orow + x * 4;
            out[o] = b.round().clamp(0.0, max_c) as u8;
            out[o + 1] = g.round().clamp(0.0, max_c) as u8;
            out[o + 2] = r.round().clamp(0.0, max_c) as u8;
            out[o + 3] = au;
        }
    }
    Pixmap::from_vec(out, IntSize::from_wh(dst_w, dst_h)?)
}

fn fill_rrect(pm: &mut Pixmap, x: f32, y: f32, w: f32, h: f32, r: f32, color: Color) {
    let r = r.min(w * 0.5).min(h * 0.5);
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.quad_to(x + w, y, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.quad_to(x + w, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.quad_to(x, y + h, x, y + h - r);
    pb.line_to(x, y + r);
    pb.quad_to(x, y, x + r, y);
    pb.close();
    if let Some(path) = pb.finish() {
        let mut paint = Paint::default();
        paint.set_color(color);
        paint.anti_alias = true;
        pm.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
    }
}

#[allow(clippy::too_many_arguments)]
fn stroke_rrect(pm: &mut Pixmap, x: f32, y: f32, w: f32, h: f32, r: f32, width: f32, color: Color) {
    let r = r.min(w * 0.5).min(h * 0.5);
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.quad_to(x + w, y, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.quad_to(x + w, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.quad_to(x, y + h, x, y + h - r);
    pb.line_to(x, y + r);
    pb.quad_to(x, y, x + r, y);
    pb.close();
    if let Some(path) = pb.finish() {
        let mut paint = Paint::default();
        paint.set_color(color);
        paint.anti_alias = true;
        let stroke = Stroke {
            width,
            line_cap: LineCap::Round,
            line_join: LineJoin::Round,
            ..Default::default()
        };
        pm.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
    }
}

/// Windows 11 crisp pixel-grid-aligned 4-pane blue Start logo (premultiplied BGRA).
pub fn start_logo(px: u32) -> Option<Pixmap> {
    let s = px.clamp(24, MAX_ICON_DIM);
    let mut pm = Pixmap::new(s, s)?;
    let pad = ((s as f32) * 0.12).round();
    let gap = ((s as f32) * 0.065).round().max(2.0);
    let cell = (((s as f32) - pad * 2.0 - gap) * 0.5).floor().max(4.0);
    let total = cell * 2.0 + gap;
    let x0 = (((s as f32) - total) * 0.5).round();
    let y0 = x0;
    let rad = (cell * 0.16).clamp(1.5, 4.0);
    fill_rrect(&mut pm, x0, y0, cell, cell, rad, Color::from_rgba8(14, 165, 233, 255));
    fill_rrect(&mut pm, x0 + cell + gap, y0, cell, cell, rad, Color::from_rgba8(56, 189, 248, 255));
    fill_rrect(&mut pm, x0, y0 + cell + gap, cell, cell, rad, Color::from_rgba8(2, 132, 199, 255));
    fill_rrect(&mut pm, x0 + cell + gap, y0 + cell + gap, cell, cell, rad, Color::from_rgba8(14, 165, 233, 255));
    rgba_to_bgra(&mut pm);
    Some(pm)
}

/// Crisp pixel-grid-aligned macOS / Liquid Glass battery icon:
/// sleek translucent rounded capsule, D-shaped terminal nub, generous Apple semantic fill bar,
/// and clean pure-white interior charging bolt (zero muddy halo).
pub fn battery_icon(w: u32, h: u32, pct: u8, charging: bool, rgb: [u8; 3]) -> Option<Pixmap> {
    let w = w.clamp(24, MAX_ICON_DIM);
    let h = h.clamp(14, MAX_ICON_DIM);
    let mut pm = Pixmap::new(w, h)?;
    let (fw, fh) = (w as f32, h as f32);

    let light_ink = (rgb[0] as u32 + rgb[1] as u32 + rgb[2] as u32) > 380;
    let sw = if fh >= 18.0 { 1.25 } else { 1.1 };
    let cap_w = (fw * 0.068).round().clamp(2.0, 2.6);
    let cap_gap = 1.2;
    let bx = 1.0;
    let by = (fh * 0.08).round() + 0.5;
    let bw = (fw - cap_w - cap_gap - bx - 1.0).floor();
    let bh = (fh - by * 2.0).floor().max(11.0);
    let br = (bh * 0.34).clamp(3.0, 5.2);

    // Subtle frosted empty-track interior
    let track_a = if light_ink { 30 } else { 16 };
    fill_rrect(
        &mut pm,
        bx + 0.5,
        by + 0.5,
        bw - 1.0,
        bh - 1.0,
        (br - 0.5).max(1.8),
        Color::from_rgba8(rgb[0], rgb[1], rgb[2], track_a),
    );
    // Crisp outer capsule border
    let border_a = if light_ink { 210 } else { 155 };
    stroke_rrect(&mut pm, bx, by, bw, bh, br, sw, Color::from_rgba8(rgb[0], rgb[1], rgb[2], border_a));

    // Classic right-side D-shaped positive terminal nub
    let cap_h = (bh * 0.40).round().max(4.0);
    let cap_y = by + ((bh - cap_h) * 0.5).round();
    let cap_x = bx + bw + cap_gap;
    let mut cpb = PathBuilder::new();
    let cr = (cap_w * 0.88).min(cap_h * 0.5);
    cpb.move_to(cap_x, cap_y);
    cpb.line_to(cap_x + cap_w - cr, cap_y);
    cpb.quad_to(cap_x + cap_w, cap_y, cap_x + cap_w, cap_y + cr);
    cpb.line_to(cap_x + cap_w, cap_y + cap_h - cr);
    cpb.quad_to(cap_x + cap_w, cap_y + cap_h, cap_x + cap_w - cr, cap_y + cap_h);
    cpb.line_to(cap_x, cap_y + cap_h);
    cpb.close();
    if let Some(cap_path) = cpb.finish() {
        let mut p = Paint::default();
        p.set_color(Color::from_rgba8(rgb[0], rgb[1], rgb[2], if light_ink { 185 } else { 145 }));
        p.anti_alias = true;
        pm.fill_path(&cap_path, &p, FillRule::Winding, Transform::identity(), None);
    }

    // Generous inner charge bar with tight macOS breathing ring
    let inset = (sw + 0.9).max(2.0);
    let fx = bx + inset;
    let fy = by + inset;
    let fmax_w = (bw - inset * 2.0).max(2.0);
    let fh_in = (bh - inset * 2.0).max(5.0);
    let fill_w = (fmax_w * (pct.clamp(8, 100) as f32 / 100.0)).max(3.2).min(fmax_w);
    let fill_col = if charging {
        if light_ink {
            Color::from_rgba8(48, 209, 88, 255) // Apple systemGreen
        } else {
            Color::from_rgba8(22, 163, 74, 255) // Rich emerald for light glass
        }
    } else if pct <= 15 {
        Color::from_rgba8(255, 69, 58, 255) // Apple systemRed
    } else if pct <= 28 {
        Color::from_rgba8(255, 159, 10, 255) // Apple systemOrange
    } else {
        Color::from_rgba8(rgb[0], rgb[1], rgb[2], if light_ink { 244 } else { 220 })
    };
    fill_rrect(&mut pm, fx, fy, fill_w, fh_in, (fh_in * 0.28).clamp(1.6, 3.0), fill_col);

    if charging {
        // Pure crisp Apple-style lightning bolt (clean solid white over emerald — zero muddy halo)
        let cx = (bx + bw * 0.50).round();
        let cy = (by + bh * 0.50).round();
        let bh_half = (bh * 0.34).clamp(3.6, 6.4);
        let bw_half = (bh_half * 0.62).max(2.4);
        let mut pb = PathBuilder::new();
        pb.move_to(cx + bw_half * 0.24, cy - bh_half);
        pb.line_to(cx - bw_half * 0.92, cy + bh_half * 0.14);
        pb.line_to(cx - bw_half * 0.06, cy + bh_half * 0.14);
        pb.line_to(cx - bw_half * 0.24, cy + bh_half);
        pb.line_to(cx + bw_half * 0.92, cy - bh_half * 0.14);
        pb.line_to(cx + bw_half * 0.06, cy - bh_half * 0.14);
        pb.close();
        if let Some(bolt) = pb.finish() {
            let mut p_in = Paint::default();
            p_in.set_color(if pct >= 48 || light_ink {
                Color::from_rgba8(255, 255, 255, 255)
            } else {
                Color::from_rgba8(15, 23, 42, 235)
            });
            p_in.anti_alias = true;
            pm.fill_path(&bolt, &p_in, FillRule::Winding, Transform::identity(), None);
        }
    }
    rgba_to_bgra(&mut pm);
    Some(pm)
}

/// Crisp, vivid Bluetooth peripheral battery pill icon (unified macOS / Liquid Glass language):
/// clean translucent capsule shell + D-shaped nub + generous semantic emerald/amber/red fill bar.
pub fn bt_battery_icon(w: u32, h: u32, pct: u8, dark: bool) -> Option<Pixmap> {
    let w = w.clamp(22, MAX_ICON_DIM);
    let h = h.clamp(12, MAX_ICON_DIM);
    let mut pm = Pixmap::new(w, h)?;
    let (fw, fh) = (w as f32, h as f32);

    let sw = if fh >= 16.0 { 1.15 } else { 1.05 };
    let cap_w = (fw * 0.072).round().clamp(1.8, 2.5);
    let cap_gap = 1.0;
    let bx = 1.0;
    let by = 1.0;
    let bw = (fw - cap_w - cap_gap - bx - 0.5).floor();
    let bh = (fh - by * 2.0).floor().max(10.0);
    let br = (bh * 0.34).clamp(2.6, 4.5);

    let (border_c, track_c, cap_c) = if dark {
        (
            Color::from_rgba8(240, 245, 255, 185),
            Color::from_rgba8(255, 255, 255, 26),
            Color::from_rgba8(240, 245, 255, 165),
        )
    } else {
        (
            Color::from_rgba8(30, 41, 59, 135),
            Color::from_rgba8(15, 23, 42, 14),
            Color::from_rgba8(30, 41, 59, 125),
        )
    };

    fill_rrect(&mut pm, bx + 0.5, by + 0.5, bw - 1.0, bh - 1.0, (br - 0.5).max(1.5), track_c);
    stroke_rrect(&mut pm, bx, by, bw, bh, br, sw, border_c);

    // Classic D-shaped right terminal nub
    let cap_h = (bh * 0.40).round().max(4.0);
    let cap_y = by + ((bh - cap_h) * 0.5).round();
    let cap_x = bx + bw + cap_gap;
    let mut cpb = PathBuilder::new();
    let cr = (cap_w * 0.88).min(cap_h * 0.5);
    cpb.move_to(cap_x, cap_y);
    cpb.line_to(cap_x + cap_w - cr, cap_y);
    cpb.quad_to(cap_x + cap_w, cap_y, cap_x + cap_w, cap_y + cr);
    cpb.line_to(cap_x + cap_w, cap_y + cap_h - cr);
    cpb.quad_to(cap_x + cap_w, cap_y + cap_h, cap_x + cap_w - cr, cap_y + cap_h);
    cpb.line_to(cap_x, cap_y + cap_h);
    cpb.close();
    if let Some(cap_path) = cpb.finish() {
        let mut p = Paint::default();
        p.set_color(cap_c);
        p.anti_alias = true;
        pm.fill_path(&cap_path, &p, FillRule::Winding, Transform::identity(), None);
    }

    // Generous vivid semantic interior charge bar
    let inset = (sw + 0.75).max(1.8);
    let fx = bx + inset;
    let fy = by + inset;
    let fmax_w = (bw - inset * 2.0).max(2.0);
    let fh_in = (bh - inset * 2.0).max(5.0);
    let fill_w = (fmax_w * (pct.clamp(8, 100) as f32 / 100.0)).max(3.0).min(fmax_w);
    let fill_col = if pct <= 15 {
        Color::from_rgba8(255, 69, 58, 255)
    } else if pct <= 34 {
        Color::from_rgba8(245, 158, 11, 255)
    } else if dark {
        Color::from_rgba8(48, 209, 88, 255)
    } else {
        Color::from_rgba8(22, 163, 74, 255)
    };
    fill_rrect(&mut pm, fx, fy, fill_w, fh_in, (fh_in * 0.28).clamp(1.4, 2.6), fill_col);

    rgba_to_bgra(&mut pm);
    Some(pm)
}

/// Crisp macOS-inspired Liquid Glass Recycle Bin icon (empty vs full with folded paper).
/// Outputs premultiplied BGRA ready for Direct3D 11 `B8G8R8A8_UNORM` upload.
pub fn trash_icon(px: u32, full: bool) -> Option<Pixmap> {
    let s = px.clamp(24, MAX_ICON_DIM);
    let mut pm = Pixmap::new(s, s)?;
    let f = s as f32;

    // 1. Soft floor shadow under bin base
    fill_rrect(
        &mut pm,
        f * 0.24,
        f * 0.85,
        f * 0.52,
        f * 0.08,
        f * 0.04,
        Color::from_rgba8(12, 16, 24, 72),
    );

    // 2. When full: crumpled paper sheets peeking out from the top of the bin (drawn behind front glass rim)
    if full {
        // Back tilted sheet (cool off-white)
        let mut pb = PathBuilder::new();
        pb.move_to(f * 0.24, f * 0.29);
        pb.line_to(f * 0.34, f * 0.13);
        pb.line_to(f * 0.56, f * 0.18);
        pb.line_to(f * 0.52, f * 0.32);
        pb.close();
        if let Some(path) = pb.finish() {
            let mut paint = Paint { anti_alias: true, ..Paint::default() };
            paint.set_color(Color::from_rgba8(226, 234, 244, 242));
            pm.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
        }

        // Front crinkled sheet (bright crisp white with soft blue crease)
        let mut pb2 = PathBuilder::new();
        pb2.move_to(f * 0.42, f * 0.30);
        pb2.line_to(f * 0.49, f * 0.11);
        pb2.line_to(f * 0.72, f * 0.16);
        pb2.line_to(f * 0.75, f * 0.29);
        pb2.close();
        if let Some(path) = pb2.finish() {
            let mut paint = Paint { anti_alias: true, ..Paint::default() };
            paint.set_color(Color::from_rgba8(248, 251, 255, 250));
            pm.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
        }

        // Subtle paper crease line
        let mut pb3 = PathBuilder::new();
        pb3.move_to(f * 0.50, f * 0.16);
        pb3.line_to(f * 0.65, f * 0.21);
        if let Some(path) = pb3.finish() {
            let mut paint = Paint { anti_alias: true, ..Paint::default() };
            paint.set_color(Color::from_rgba8(148, 163, 184, 130));
            let stroke = Stroke {
                width: (f * 0.028).max(1.0),
                line_cap: LineCap::Round,
                ..Stroke::default()
            };
            pm.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
        }
    }

    // 3. Tapered frosted-glass bin body (trapezoid with rounded bottom corners)
    let mut body = PathBuilder::new();
    body.move_to(f * 0.19, f * 0.27);
    body.line_to(f * 0.81, f * 0.27);
    body.line_to(f * 0.74, f * 0.80);
    body.quad_to(f * 0.73, f * 0.88, f * 0.64, f * 0.88);
    body.line_to(f * 0.36, f * 0.88);
    body.quad_to(f * 0.27, f * 0.88, f * 0.26, f * 0.80);
    body.close();
    if let Some(path) = body.finish() {
        let mut paint = Paint { anti_alias: true, ..Paint::default() };
        if let Some(grad) = LinearGradient::new(
            Point::from_xy(f * 0.20, f * 0.27),
            Point::from_xy(f * 0.80, f * 0.88),
            vec![
                GradientStop::new(0.0, Color::from_rgba8(236, 242, 250, 224)),
                GradientStop::new(0.45, Color::from_rgba8(192, 204, 220, 214)),
                GradientStop::new(1.0, Color::from_rgba8(136, 150, 170, 228)),
            ],
            SpreadMode::Pad,
            Transform::identity(),
        ) {
            paint.shader = grad;
        } else {
            paint.set_color(Color::from_rgba8(192, 204, 220, 220));
        }
        pm.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);

        // Crisp outer rim stroke
        let mut rim_paint = Paint { anti_alias: true, ..Paint::default() };
        rim_paint.set_color(Color::from_rgba8(255, 255, 255, 175));
        let stroke = Stroke {
            width: (f * 0.032).max(1.0),
            line_join: LineJoin::Round,
            ..Stroke::default()
        };
        pm.stroke_path(&path, &rim_paint, &stroke, Transform::identity(), None);
    }

    // 4. Inside translucent paper glow when full (visible through frosted basket)
    if full {
        fill_rrect(
            &mut pm,
            f * 0.30,
            f * 0.35,
            f * 0.40,
            f * 0.36,
            f * 0.08,
            Color::from_rgba8(250, 252, 255, 128),
        );
    }

    // 5. Three vertical fluted mesh ribs (taper slightly toward bottom)
    let rib_w = (f * 0.044).max(1.2);
    let ribs: &[(f32, f32)] = &[(0.36, 0.39), (0.50, 0.50), (0.64, 0.61)];
    for &(tx, bx) in ribs {
        let mut rp = PathBuilder::new();
        rp.move_to(f * tx, f * 0.38);
        rp.line_to(f * bx, f * 0.77);
        if let Some(path) = rp.finish() {
            let mut paint = Paint { anti_alias: true, ..Paint::default() };
            paint.set_color(Color::from_rgba8(78, 92, 114, if full { 145 } else { 170 }));
            let stroke = Stroke {
                width: rib_w,
                line_cap: LineCap::Round,
                ..Stroke::default()
            };
            pm.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
        }
    }

    // 6. Left-edge glass specular highlight
    let mut hi = PathBuilder::new();
    hi.move_to(f * 0.24, f * 0.33);
    hi.line_to(f * 0.29, f * 0.78);
    if let Some(path) = hi.finish() {
        let mut paint = Paint { anti_alias: true, ..Paint::default() };
        paint.set_color(Color::from_rgba8(255, 255, 255, 155));
        let stroke = Stroke {
            width: (f * 0.036).max(1.0),
            line_cap: LineCap::Round,
            ..Stroke::default()
        };
        pm.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
    }

    // 7. Top metallic-glass rim bar + subtle lid handle (only when empty, so full papers emerge cleanly)
    fill_rrect(
        &mut pm,
        f * 0.14,
        f * 0.22,
        f * 0.72,
        f * 0.09,
        f * 0.045,
        Color::from_rgba8(242, 246, 252, 238),
    );
    fill_rrect(
        &mut pm,
        f * 0.16,
        f * 0.29,
        f * 0.68,
        f * 0.025,
        f * 0.012,
        Color::from_rgba8(82, 96, 118, 120),
    );
    if !full {
        let mut handle = PathBuilder::new();
        handle.move_to(f * 0.38, f * 0.22);
        handle.quad_to(f * 0.50, f * 0.10, f * 0.62, f * 0.22);
        if let Some(path) = handle.finish() {
            let mut paint = Paint { anti_alias: true, ..Paint::default() };
            paint.set_color(Color::from_rgba8(232, 238, 248, 226));
            let stroke = Stroke {
                width: (f * 0.052).max(1.4),
                line_cap: LineCap::Round,
                ..Stroke::default()
            };
            pm.stroke_path(&path, &paint, &stroke, Transform::identity(), None);
        }
    }

    rgba_to_bgra(&mut pm);
    Some(pm)
}

/// Simple fallback app tile if an app's icon fails to extract.
pub fn fallback_app_icon(px: u32) -> Option<Pixmap> {
    let s = px.clamp(24, MAX_ICON_DIM);
    let mut pm = Pixmap::new(s, s)?;
    let f = s as f32;
    fill_rrect(&mut pm, f * 0.1, f * 0.1, f * 0.8, f * 0.8, f * 0.22, Color::from_rgba8(100, 116, 139, 235));
    fill_rrect(&mut pm, f * 0.28, f * 0.28, f * 0.44, f * 0.44, f * 0.1, Color::from_rgba8(248, 250, 252, 235));
    rgba_to_bgra(&mut pm);
    Some(pm)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trash_icons_render_distinct_empty_and_full_pixels() {
        let empty = trash_icon(36, false).expect("empty trash icon");
        let full = trash_icon(36, true).expect("full trash icon");
        let empty_opaque = empty.data().as_chunks::<4>().0.iter().filter(|px| px[3] > 180).count();
        let full_opaque = full.data().as_chunks::<4>().0.iter().filter(|px| px[3] > 180).count();
        assert!(empty_opaque > 200, "expected crisp empty trash icon, got {empty_opaque}");
        assert!(full_opaque > 200, "expected crisp full trash icon, got {full_opaque}");
        assert_ne!(empty.data(), full.data(), "empty and full trash icons must differ visually");
        assert_eq!(trash_icon(0, false).expect("clamped min trash").width(), 24);
        assert_eq!(trash_icon(9999, true).expect("clamped max trash").width(), MAX_ICON_DIM);
    }

    #[test]
    fn battery_and_bt_battery_icons_render_vivid_pixels() {
        let b_chg = battery_icon(36, 20, 100, true, [255, 255, 255]).expect("charging battery");
        let b_low = battery_icon(36, 20, 12, false, [255, 255, 255]).expect("low battery");
        let bt_ok = bt_battery_icon(30, 17, 75, false).expect("bt battery light");
        let bt_dark = bt_battery_icon(30, 17, 25, true).expect("bt battery dark");
        for pm in [&b_chg, &b_low, &bt_ok, &bt_dark] {
            let opaque = pm.data().as_chunks::<4>().0.iter().filter(|px| px[3] > 180).count();
            assert!(opaque > 40, "expected crisp visible battery icon pixels, got {opaque}");
        }

        // Optional visual inspection sheet when MACDOCK_PREVIEW_BAT=<path> is set
        if let Ok(out_path) = std::env::var("MACDOCK_PREVIEW_BAT") {
            let (cw, ch) = (520u32, 260u32);
            let mut sheet = Pixmap::new(cw, ch).unwrap();
            // Top half: dark glass background; bottom half: light glass background
            fill_rrect(&mut sheet, 0.0, 0.0, cw as f32, 130.0, 0.0, Color::from_rgba8(44, 38, 42, 255));
            fill_rrect(&mut sheet, 0.0, 130.0, cw as f32, 130.0, 0.0, Color::from_rgba8(242, 246, 250, 255));
            let blit_bgra = |dst: &mut Pixmap, src: &Pixmap, ox: u32, oy: u32, scale: u32| {
                let (dw, dh) = (dst.width(), dst.height());
                let (sw, sh) = (src.width(), src.height());
                let sdata = src.data();
                let ddata = dst.data_mut();
                for y in 0..sh {
                    for x in 0..sw {
                        let si = ((y * sw + x) * 4) as usize;
                        // src is premultiplied BGRA -> convert to RGBA for PNG
                        let (sb, sg, sr, sa) = (sdata[si], sdata[si + 1], sdata[si + 2], sdata[si + 3]);
                        let af = sa as f32 / 255.0;
                        for sy in 0..scale {
                            for sx in 0..scale {
                                let (dx, dy) = (ox + x * scale + sx, oy + y * scale + sy);
                                if dx < dw && dy < dh {
                                    let di = ((dy * dw + dx) * 4) as usize;
                                    let (dr, dg, db) = (ddata[di] as f32, ddata[di + 1] as f32, ddata[di + 2] as f32);
                                    ddata[di] = (sr as f32 + dr * (1.0 - af)).clamp(0.0, 255.0) as u8;
                                    ddata[di + 1] = (sg as f32 + dg * (1.0 - af)).clamp(0.0, 255.0) as u8;
                                    ddata[di + 2] = (sb as f32 + db * (1.0 - af)).clamp(0.0, 255.0) as u8;
                                    ddata[di + 3] = 255;
                                }
                            }
                        }
                    }
                }
            };
            let dark_samples = [
                battery_icon(36, 20, 100, true, [255, 255, 255]).unwrap(),
                battery_icon(36, 20, 55, true, [255, 255, 255]).unwrap(),
                battery_icon(36, 20, 75, false, [255, 255, 255]).unwrap(),
                battery_icon(36, 20, 15, false, [255, 255, 255]).unwrap(),
            ];
            let light_samples = [
                battery_icon(32, 17, 100, true, [18, 22, 30]).unwrap(),
                bt_battery_icon(30, 17, 75, false).unwrap(),
                bt_battery_icon(30, 17, 28, false).unwrap(),
                bt_battery_icon(30, 17, 12, false).unwrap(),
            ];
            for (i, s) in dark_samples.iter().enumerate() {
                let x = 20 + i as u32 * 124;
                blit_bgra(&mut sheet, s, x, 16, 1);
                blit_bgra(&mut sheet, s, x, 50, 3);
            }
            for (i, s) in light_samples.iter().enumerate() {
                let x = 20 + i as u32 * 124;
                blit_bgra(&mut sheet, s, x, 146, 1);
                blit_bgra(&mut sheet, s, x, 180, 3);
            }
            let mut ppm = format!("P6\n{cw} {ch}\n255\n").into_bytes();
            for px in sheet.data().as_chunks::<4>().0 {
                ppm.extend_from_slice(&px[..3]);
            }
            let _ = std::fs::write(out_path, ppm);
        }
    }

    #[test]
    fn resize_lanczos3_rejects_zero_and_huge_dimensions_without_oom() {
        let pm = Pixmap::new(16, 16).unwrap();
        assert!(resize_lanczos3(&pm, 0, 16).is_none());
        assert!(resize_lanczos3(&pm, 16, 0).is_none());
        assert!(resize_lanczos3(&pm, u32::MAX, 16).is_none());
        assert!(resize_lanczos3(&pm, 16, MAX_RESIZE_DIM + 1).is_none());
        let ok = resize_lanczos3(&pm, 32, 32).expect("valid resize");
        assert_eq!((ok.width(), ok.height()), (32, 32));
        let one = resize_lanczos3(&pm, 1, 1).expect("16x16 -> 1x1");
        assert_eq!((one.width(), one.height()), (1, 1));
        let up = resize_lanczos3(&one, 8, 8).expect("1x1 -> 8x8");
        assert_eq!((up.width(), up.height()), (8, 8));
    }

    #[test]
    fn icon_generators_clamp_extreme_dimensions() {
        let logo = start_logo(u32::MAX).expect("clamped start logo");
        assert_eq!((logo.width(), logo.height()), (MAX_ICON_DIM, MAX_ICON_DIM));
        let fb = fallback_app_icon(0).expect("clamped fallback icon");
        assert_eq!((fb.width(), fb.height()), (24, 24));
    }
}
