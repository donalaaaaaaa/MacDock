//! macOS Tahoe look for Windows icons (port of IconTile.cs): every icon becomes the same squircle tile.
//! Icons that already are a square tile are trimmed and masked to the squircle; any other shape (circles,
//! gears, folders) sits at ~70% on a light tile, the way Tahoe frames legacy icons.

use tiny_skia::{
    Color, FillRule, FilterQuality, GradientStop, LinearGradient, Mask, Paint, Path, PathBuilder, Pixmap, PixmapPaint,
    Point, SpreadMode, Stroke, Transform,
};

const CANVAS: f32 = 256.0;
const BODY: f32 = 234.0; // tile size inside the canvas, leaving room for the shadow
const GLYPH: f32 = 0.75;

/// Fit native artwork once at load time. Balance silhouette area against span:
/// a solid square needs less room than a circle or an open line mark.
/// Keep the complete source (including translucent edges) during resampling.
pub fn native(src: Pixmap, out: u32) -> Pixmap {
    native_sized(src, out, None)
}

/// Optional manual span of the visible artwork within the existing Dock slot.
pub fn native_sized(src: Pixmap, out: u32, size: Option<u8>) -> Pixmap {
    let w = src.width();
    let (mut left, mut top, mut right, mut bottom) = (w, src.height(), 0, 0);
    let mut mass = 0u64;
    for (i, p) in src.pixels().iter().enumerate() {
        let a = p.alpha();
        if a < 16 { continue; }
        let (x, y) = (i as u32 % w, i as u32 / w);
        left = left.min(x);
        top = top.min(y);
        right = right.max(x + 1);
        bottom = bottom.max(y + 1);
        mass += u64::from(a);
    }
    if mass == 0 || out == 0 { return src; }
    let side = (right - left).max(bottom - top) as f32;
    let density = (mass as f32 / 255.0).sqrt() / side;
    let ratio = match size {
        Some(percent) => f32::from(percent.clamp(50, 100)) / 100.,
        None => (0.84 / (0.42 + 0.58 * density)).min(0.99),
    };
    let scale = out as f32 * ratio / side;
    let cw = (right - left).max(1);
    let ch = (bottom - top).max(1);
    let dw = (cw as f32 * scale).round().clamp(1.0, out as f32) as u32;
    let dh = (ch as f32 * scale).round().clamp(1.0, out as f32) as u32;
    let Some(mut crop) = Pixmap::new(cw, ch) else { return src };
    crop.draw_pixmap(-(left as i32), -(top as i32), src.as_ref(), &PixmapPaint::default(), Transform::identity(), None);
    let Some(scaled) = crate::gfx::resize_lanczos3(&crop, dw, dh) else { return src };
    let Some(mut dst) = Pixmap::new(out, out) else { return src };
    let ox = ((out as i32 - dw as i32) / 2).max(0);
    let oy = ((out as i32 - dh as i32) / 2).max(0);
    dst.draw_pixmap(ox, oy, scaled.as_ref(), &PixmapPaint::default(), Transform::identity(), None);
    dst
}

#[test]
fn native_balances_mass_without_adding_a_plate() {
    let mark = |pad: u32, hollow: bool| {
        let mut src = Pixmap::new(40 + pad * 2, 40 + pad * 2).unwrap();
        let w = src.width() as usize;
        for y in 0..40 {
            for x in 0..40 {
                if hollow && (5..35).contains(&x) && (5..35).contains(&y) { continue; }
                src.pixels_mut()[(y+pad) as usize*w+(x+pad) as usize] =
                    tiny_skia::PremultipliedColorU8::from_rgba(15, 80, 150, 255).unwrap();
            }
        }
        native(src, 40)
    };
    let solid = mark(0, false);
    let padded = mark(10, false);
    let ring = mark(10, true);
    let span = |p: &Pixmap| p.pixels()[..800].iter().position(|v| v.alpha() > 128).unwrap()/40;
    assert_eq!(span(&solid), span(&padded));
    assert!(span(&ring) < span(&solid));
    assert_eq!(ring.pixels()[820].alpha(), 0);
    assert_eq!(padded.pixels()[820].green(), 80);
    assert_eq!(solid.pixels()[0].alpha(), 0);
}


fn adapt_monochrome(icon: &mut Pixmap) {
    // Premultiplied white has RGB equal to alpha. Ignore faint shadows.
    if icon.data().chunks_exact(4).any(|p| p[3] > 40 && p[..3].iter().any(|&c| c < p[3] - 5)) {
        return;
    }
    for p in icon.data_mut().chunks_exact_mut(4) {
        p[..3].fill(0);
    }
}

#[test]
fn only_white_marks_change_and_coverage_is_preserved() {
    let mut icon = Pixmap::new(3, 1).unwrap();
    icon.data_mut().copy_from_slice(&[255,255,255,255, 92,92,92,92, 0,0,0,0]);
    let mut colored = icon.clone();
    colored.data_mut()[0] = 0;
    let before = colored.clone();
    adapt_monochrome(&mut colored);
    assert_eq!(colored.data(), before.data());
    adapt_monochrome(&mut icon);
    assert_eq!(icon.data(), &[0,0,0,255, 0,0,0,92, 0,0,0,0]);
}

// Optical compensation for narrow or sparse marks. Leave enough space for the corners.
fn optical_size(coverage: f32) -> f32 {
    (GLYPH * (0.68 / coverage.max(0.01)).powf(0.22)).clamp(0.735, 0.80)
}

#[test]
fn sparse_marks_are_compensated_without_overflow() {
    assert!(optical_size(0.32) > optical_size(0.78));
    assert!(optical_size(0.0) <= 0.83);
    assert!(optical_size(1.0) >= 0.735);
    let mut p = Pixmap::new(64, 64).unwrap();
    assert!(make(&p, 44).is_none());
    p.data_mut()[3] = 41;
    assert!(make(&p, 44).is_some());
}

/// Superellipse |x|^5 + |y|^5 = 1: close to Apple's continuous-corner icon shape.
fn squircle(x: f32, y: f32, w: f32, h: f32) -> Option<Path> {
    const N: usize = 160;
    const E: f64 = 4.05;
    let (cx, cy, a, b) = ((x + w / 2.0) as f64, (y + h / 2.0) as f64, (w / 2.0) as f64, (h / 2.0) as f64);
    let mut p = PathBuilder::new();
    for i in 0..N {
        let t = 2.0 * std::f64::consts::PI * i as f64 / N as f64;
        let (c, s) = (t.cos(), t.sin());
        let px = cx + a * c.signum() * c.abs().powf(2.0 / E);
        let py = cy + b * s.signum() * s.abs().powf(2.0 / E);
        if i == 0 {
            p.move_to(px as f32, py as f32);
        } else {
            p.line_to(px as f32, py as f32);
        }
    }
    p.close();
    p.finish()
}

/// The tile for an icon at `out` px (the 256 canvas scaled down). Input and output are premultiplied BGRA.
pub fn make(src: &Pixmap, out: u32) -> Option<Pixmap> {
    let (w, h) = (src.width() as usize, src.height() as usize);
    let data = src.data();
    // bounding box of the visible pixels, and how much of it is solid
    let (mut l, mut t, mut r, mut btm) = (w, h, 0usize, 0usize);
    let mut any = false;
    for y in 0..h {
        for x in 0..w {
            if data[(y * w + x) * 4 + 3] > 40 {
                any = true;
                l = l.min(x);
                r = r.max(x);
                t = t.min(y);
                btm = btm.max(y);
            }
        }
    }
    if !any {
        return None;
    }
    let (bw, bh) = (r - l + 1, btm - t + 1);
    let mut solid = 0usize;
    let (mut mass, mut mx, mut my) = (0u64, 0u64, 0u64);
    for y in t..=btm {
        for x in l..=r {
            let alpha = data[(y * w + x) * 4 + 3];
            let weight = alpha.saturating_sub(40) as u64;
            mass += weight;
            mx += weight * (x - l) as u64;
            my += weight * (y - t) as u64;
            if alpha > 200 {
                solid += 1;
            }
        }
    }
    let fill = solid as f64 / (bw * bh) as f64;
    let square = (bw as f64 - bh as f64).abs() <= 0.08 * bw.max(bh) as f64;
    // a rounded square covers ~86-95% of its box (more with tighter corners), a circle 78.5%
    let is_tile = square && fill > 0.84;
    // A saturated backing competes with circular, multicolour logos.
    // Give dense emblems a neutral porcelain rim, sparse marks a tonal base.
    let emblem=square && fill>0.67 && !is_tile;
    let tint = if is_tile || emblem {None}else{dominant(data, w, (l, t, r, btm))};

    let k = out as f32 / CANVAS;
    let base = Transform::from_scale(k, k);
    let (tx, ty) = ((CANVAS - BODY) / 2.0, (CANVAS - BODY) / 2.0 - 3.0);
    let shape = squircle(tx, ty, BODY, BODY)?;
    let mut pm = Pixmap::new(out, out)?;

    // Soft contact shadow on the cached tile.
    if let Some(scaled) = shape.clone().transform(base.pre_translate(0.0, 3.0)) {
        if let Some((sh, ox, oy)) = crate::gfx::shadow(&scaled, 6.5 * k, (0, 0, 0, 0x30)) {
            pm.draw_pixmap(ox.round() as i32, oy.round() as i32, sh.as_ref(), &PixmapPaint::default(), Transform::identity(), None);
        }
    }

    let paint_img = PixmapPaint { quality: FilterQuality::Bicubic, ..Default::default() };
    // the cropped icon as its own pixmap so it can be scaled from (0, 0)
    let mut crop = Pixmap::new(bw as u32, bh as u32)?;
    crop.draw_pixmap(-(l as i32), -(t as i32), src.as_ref(), &PixmapPaint::default(), Transform::identity(), None);

    if is_tile {
        // a hair larger than the tile so the icon's own rounded corners fall outside the mask
        let over = BODY * 0.009;
        let (ox, oy, ow, oh) = (tx - over, ty - over, BODY + over * 2.0, BODY + over * 2.0);
        let mut mask = Mask::new(out, out)?;
        mask.fill_path(&shape, FillRule::Winding, true, base);
        let tf = base.pre_translate(ox, oy).pre_scale(ow / bw as f32, oh / bh as f32);
        pm.draw_pixmap(0, 0, crop.as_ref(), &paint_img, tf, Some(&mask));
    } else {
        // Windows can supply the white, dark-theme variant of an unplated glyph.
        // Use black ink on our pale tile. Keep alpha intact, including antialiased edges.
        adapt_monochrome(&mut crop);
        let mut paint = Paint::default();
        paint.anti_alias = true;
        // a pale tile tinted with the icon's own main colour, a touch deeper at the bottom, so each icon
        // reads as its own app instead of a sticker on the same white card (colours are BGRA)
        let mix = |c: (f32, f32, f32), k: f32| Color::from_rgba8(
            (255.0 - (255.0 - c.0) * k) as u8, (255.0 - (255.0 - c.1) * k) as u8, (255.0 - (255.0 - c.2) * k) as u8, 255,
        );
        let (top, bottom) = match tint {
            Some(c) => (mix(c,0.075),mix(c,0.44)),
            None => (Color::from_rgba8(255, 255, 255, 255), Color::from_rgba8(0xEC, 0xE7, 0xE6, 255)),
        };
        paint.shader = LinearGradient::new(
            Point::from_xy(0.0, ty), Point::from_xy(0.0, ty + BODY),
            vec![GradientStop::new(0.0, top),
                GradientStop::new(0.48,tint.map_or(top,|c|mix(c,0.16))),
                GradientStop::new(1.0, bottom)],
            SpreadMode::Pad, Transform::identity(),
        )?;
        pm.fill_path(&shape, &paint, FillRule::Winding, base, None);
        let span = bw.max(bh) as f32;
        // Rounded, densely painted marks can use more of the tile without
        // clipping their outer strokes. Keep sparse glyphs optically centred.
        let coverage=mass as f32/(215.*span*span);
        let use_body=if emblem {0.91} else {(optical_size(coverage)+0.065).min(0.865)};
        let s=BODY*use_body/span;
        let offset = |extent: usize, moment: u64| {
            let half = extent as f32 * 0.5;
            let centroid = moment as f32 / mass as f32 + 0.5;
            let correction = ((half - centroid) * s * 0.34).clamp(-0.025 * BODY, 0.025 * BODY);
            BODY * 0.5 - half * s + correction
        };
        let tf = base.pre_translate(tx + offset(bw, mx), ty + offset(bh, my)).pre_scale(s, s);
        // Bake contact occlusion once at icon resolution, keeping the mark sharp.
        if out >= 32 {
            if let Some(mut shade)=Pixmap::new(out,out) {
                shade.draw_pixmap(0,(3.*k).round().max(1.) as i32,crop.as_ref(),&paint_img,tf,None);
                for p in shade.data_mut().chunks_exact_mut(4) {
                    let a=p[3]/6;
                    p.copy_from_slice(&[a/12,a/10,a/6,a]);
                }
                crate::gfx::blur(&mut shade,(4.*k).max(1.));
                crate::gfx::blit_over(&mut pm.as_mut(),&shade,0,0);
            }
        }
        pm.draw_pixmap(0, 0, crop.as_ref(), &paint_img, tf, None);
    }
    // Cache a grazing highlight and a soft lower bevel in the icon itself.
    // The middle stays untouched, including fine black and white glyphs.
    let mut bevel=Paint{anti_alias:true,..Default::default()};
    bevel.shader=LinearGradient::new(Point::from_xy(0.,ty),Point::from_xy(0.,ty+BODY),
        vec![GradientStop::new(0.,Color::from_rgba8(255,255,255,56)),
            GradientStop::new(0.26,Color::TRANSPARENT),
            GradientStop::new(0.81,Color::TRANSPARENT),
            GradientStop::new(1.,Color::from_rgba8(71,40,28,21))],
        SpreadMode::Pad,Transform::identity())?;
    pm.fill_path(&shape,&bevel,FillRule::Winding,base,None);
    // thin light rim, like the glass edge on Tahoe icons
    let mut rim = Paint::default();
    rim.anti_alias = true;
    rim.shader=LinearGradient::new(Point::from_xy(tx,ty),Point::from_xy(tx+BODY*0.28,ty+BODY),
        vec![GradientStop::new(0.,Color::from_rgba8(255,255,255,154)),
             GradientStop::new(0.54,Color::from_rgba8(255,255,255,28)),
             GradientStop::new(1.,Color::from_rgba8(225,215,210,86))],
        SpreadMode::Pad,Transform::identity())?;
    pm.stroke_path(&shape, &rim, &Stroke { width: 2.5, ..Default::default() }, base, None);
    Some(pm)
}

/// The icon's main colour (b, g, r) in its box: the most common hue among its saturated, opaque pixels,
/// averaged. None for grey / monochrome icons, which keep the neutral tile.
fn dominant(data: &[u8], w: usize, (l, t, r, b): (usize, usize, usize, usize)) -> Option<(f32, f32, f32)> {
    let mut bins = [(0u32, 0f32, 0f32, 0f32); 12];
    let mut total = 0u32;
    for y in (t..=b).step_by(2) {
        for x in (l..=r).step_by(2) {
            let i = (y * w + x) * 4;
            let a = data[i + 3];
            if a < 200 {
                continue;
            }
            total += 1;
            let (bb, gg, rr) = (data[i] as f32, data[i + 1] as f32, data[i + 2] as f32);
            let (mx, mn) = (rr.max(gg).max(bb), rr.min(gg).min(bb));
            if mx < 40.0 || (mx - mn) / mx < 0.35 {
                continue;
            }
            let d = mx - mn;
            let h = if mx == rr { ((gg - bb) / d).rem_euclid(6.0) } else if mx == gg { (bb - rr) / d + 2.0 } else { (rr - gg) / d + 4.0 };
            let k = ((h * 2.0) as usize).min(11);
            bins[k].0 += 1;
            bins[k].1 += bb;
            bins[k].2 += gg;
            bins[k].3 += rr;
        }
    }
    let best = bins.iter().max_by_key(|b| b.0)?;
    if total == 0 || (best.0 as f32) < total as f32 * 0.08 {
        return None;
    }
    let n = best.0 as f32;
    Some((best.1 / n, best.2 / n, best.3 / n))
}

/// A user-picked icon: trimmed to its visible pixels and fitted into the tile's box, no plate or mask
/// (it brings its own shape, e.g. a macOS-style PNG).
pub fn fit(src: &Pixmap, out: u32) -> Option<Pixmap> {
    let (w, h) = (src.width() as usize, src.height() as usize);
    let data = src.data();
    let (mut l, mut t, mut r, mut b) = (w, h, 0usize, 0usize);
    for y in 0..h {
        for x in 0..w {
            if data[(y * w + x) * 4 + 3] > 8 {
                l = l.min(x);
                r = r.max(x);
                t = t.min(y);
                b = b.max(y);
            }
        }
    }
    if r < l || b < t {
        return None;
    }
    let (bw, bh) = ((r - l + 1) as f32, (b - t + 1) as f32);
    let k = out as f32 / CANVAS;
    let s = BODY / bw.max(bh);
    let (ox, oy) = ((CANVAS - bw * s) / 2.0, (CANVAS - bh * s) / 2.0 - 3.0);
    let mut pm = Pixmap::new(out, out)?;
    let tf = Transform::from_scale(k, k).pre_translate(ox, oy).pre_scale(s, s).pre_translate(-(l as f32), -(t as f32));
    let paint = PixmapPaint { quality: FilterQuality::Bicubic, ..Default::default() };
    pm.draw_pixmap(0, 0, src.as_ref(), &paint, tf, None);
    Some(pm)
}
