//! Crisp pixel-snapped vector icons + high-clarity separable Lanczos-3 icon resampler (premultiplied BGRA).

use std::hash::{Hash, Hasher};

use tiny_skia::{Color, FillRule, IntSize, LineCap, LineJoin, Paint, PathBuilder, Pixmap, Stroke, Transform};

fn rgba_to_bgra(pm: &mut Pixmap) {
    for p in pm.data_mut().chunks_exact_mut(4) {
        p.swap(0, 2);
    }
}

pub fn hash_key(tag: &str, parts: &[u64]) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    tag.hash(&mut h);
    parts.hash(&mut h);
    h.finish()
}

/// High-clarity separable Lanczos-3 resampler for premultiplied BGRA icons.
/// Produces noticeably crisper icon edges than bilinear/mipmaps at 150% DPI.
pub fn resize_lanczos3(src: &Pixmap, dst_w: u32, dst_h: u32) -> Option<Pixmap> {
    let (sw, sh) = (src.width() as usize, src.height() as usize);
    let (dw, dh) = (dst_w as usize, dst_h as usize);
    if sw == 0 || sh == 0 || dw == 0 || dh == 0 {
        return None;
    }
    if sw == dw && sh == dh {
        return Some(src.clone());
    }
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

    let mut tmp = vec![0.0f32; sh * dw * 4];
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

    let mut out = vec![0u8; dh * dw * 4];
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
pub fn start_logo(px: u32) -> Pixmap {
    let s = px.max(24);
    let mut pm = Pixmap::new(s, s).unwrap();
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
    pm
}

/// Crisp pixel-grid-aligned Windows 11 battery icon: slender razor-sharp outline,
/// clean inner margin, vivid charging green core, and razor-sharp bolt.
pub fn battery_icon(w: u32, h: u32, pct: u8, charging: bool, rgb: [u8; 3]) -> Pixmap {
    let w = w.max(24);
    let h = h.max(14);
    let mut pm = Pixmap::new(w, h).unwrap();
    let (fw, fh) = (w as f32, h as f32);

    // Snap stroke width and coordinates onto pixel centers so borders never smear
    let sw = if fh >= 18.0 { 1.5 } else { 1.2 };
    let cap_w = (fw * 0.085).round().max(2.0);
    let cap_gap = 1.0;
    let bx = 1.5;
    let by = (fh * 0.14).round() + 0.5;
    let bw = (fw - cap_w - cap_gap - bx - 1.0).floor();
    let bh = (fh - by * 2.0).floor().max(8.0);
    let br = (bh * 0.24).clamp(2.0, 4.0);

    stroke_rrect(&mut pm, bx, by, bw, bh, br, sw, Color::from_rgba8(rgb[0], rgb[1], rgb[2], 240));

    // Positive battery cap
    let cap_h = (bh * 0.40).round().max(4.0);
    let cap_y = by + ((bh - cap_h) * 0.5).round();
    fill_rrect(
        &mut pm,
        bx + bw + cap_gap + 0.5,
        cap_y,
        cap_w,
        cap_h,
        1.2,
        Color::from_rgba8(rgb[0], rgb[1], rgb[2], 225),
    );

    // Inner charge fill with crisp 2px breathing gap from outline
    let inset = (sw + 1.2).ceil();
    let fx = (bx + inset).round();
    let fy = (by + inset).round();
    let fmax_w = (bw - inset * 2.0).max(2.0);
    let fh_in = (bh - inset * 2.0).max(3.0);
    let fill_w = (fmax_w * (pct.clamp(5, 100) as f32 / 100.0)).round().max(2.0);
    let fill_col = if charging {
        Color::from_rgba8(34, 197, 94, 255)
    } else if pct <= 20 {
        Color::from_rgba8(239, 68, 68, 255)
    } else {
        Color::from_rgba8(rgb[0], rgb[1], rgb[2], 235)
    };
    fill_rrect(&mut pm, fx, fy, fill_w, fh_in, 1.3, fill_col);

    if charging {
        // Crisp single-pass high-contrast bolt (no muddy thick halo)
        let cx = (bx + bw * 0.50).round();
        let cy = (by + bh * 0.50).round();
        let mut pb = PathBuilder::new();
        pb.move_to(cx + 1.2, by - 0.8);
        pb.line_to(cx - 3.0, cy + 0.6);
        pb.line_to(cx - 0.1, cy + 0.6);
        pb.line_to(cx - 1.2, by + bh + 0.8);
        pb.line_to(cx + 3.0, cy - 0.6);
        pb.line_to(cx + 0.1, cy - 0.6);
        pb.close();
        if let Some(bolt) = pb.finish() {
            let mut p_in = Paint::default();
            // High contrast bolt against green fill: crisp white on dark glass, crisp dark on light glass
            let bolt_col = if (rgb[0] as u32 + rgb[1] as u32 + rgb[2] as u32) > 380 {
                Color::from_rgba8(255, 255, 255, 255)
            } else {
                Color::from_rgba8(18, 20, 26, 255)
            };
            p_in.set_color(bolt_col);
            p_in.anti_alias = true;
            pm.fill_path(&bolt, &p_in, FillRule::Winding, Transform::identity(), None);
        }
    }
    rgba_to_bgra(&mut pm);
    pm
}

/// Simple fallback app tile if an app's icon fails to extract.
pub fn fallback_app_icon(px: u32) -> Pixmap {
    let s = px.max(24);
    let mut pm = Pixmap::new(s, s).unwrap();
    let f = s as f32;
    fill_rrect(&mut pm, f * 0.1, f * 0.1, f * 0.8, f * 0.8, f * 0.22, Color::from_rgba8(100, 116, 139, 235));
    fill_rrect(&mut pm, f * 0.28, f * 0.28, f * 0.44, f * 0.44, f * 0.1, Color::from_rgba8(248, 250, 252, 235));
    rgba_to_bgra(&mut pm);
    pm
}
