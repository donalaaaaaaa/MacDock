//! GPU draw-list submission, backdrop sync, fixed-slot texture uploads, and DComp present.

use super::*;

impl Dock {
    fn compute_frame_hash(&self, pw: u32, ph: u32, win_x: f64, win_y: f64) -> u64 {
        let mut h: u64 = 0xcbf29ce484222325;
        let mut mix = |v: u64| {
            h ^= v;
            h = h.wrapping_mul(0x100000001b3);
        };
        mix(pw as u64);
        mix(ph as u64);
        mix(win_x.to_bits());
        mix(win_y.to_bits());
        mix(self.hide.value.to_bits());
        mix(self.plate_left.to_bits());
        mix(self.plate_w.to_bits());
        mix(self.lens_x.value.to_bits());
        mix(self.lens_power.value.to_bits());
        mix(self.label_alpha.value.to_bits());
        mix(self.label_x.value.to_bits());
        mix(self.label_y.value.to_bits());
        mix(self.label_w.value.to_bits());
        mix(self.drag_x.to_bits());
        mix(self.drag_tilt.value.to_bits());
        mix(
            (self.dragging as u64)
                | ((self.drag_out as u64) << 1)
                | ((self.system_dark as u64) << 2)
                | ((self.cfg.dock_transparent as u64) << 3),
        );
        mix(self.backdrop_gen);
        mix(self.label_ver);
        mix(self.wing_expand.value.to_bits());
        mix(self.wing_media.as_ref().map_or(0, crate::music::Media::key_hash));
        mix(
            self.wing_hover.map_or(0u64, |b| (b as u64) + 1)
                | (self.wing_pressed.map_or(0u64, |b| (b as u64) + 1) << 8)
                | (self.wing_capsule_hover.map_or(0u64, |c| (c as u64) + 1) << 16)
                | ((self.wing_dark_ink[0] as u64) << 24)
                | ((self.wing_dark_ink[1] as u64) << 25),
        );
        if let Some(wr) = self.wing_layout.left {
            mix(wr.x.to_bits());
            mix(wr.w.to_bits());
        }
        if let Some(wr) = self.wing_layout.right {
            mix(wr.x.to_bits());
            mix(wr.w.to_bits());
        }
        if self.wing_capsule_hover.is_some() {
            let (mx, _) = self.cursor();
            mix((mx.round() as i64) as u64);
        }
        for it in &self.items {
            mix(it.pos_x.value.to_bits());
            mix(it.size.to_bits());
            mix(it.presence.value.to_bits());
            mix(it.press.value.to_bits());
            mix(it.dot.value.to_bits());
            mix(it.dots.value.to_bits());
            mix(it.bounce_t.to_bits());
            mix(it.badge as u64);
            mix(it.icon.as_ref().map_or(0, |i| Rc::as_ptr(i) as u64));
        }
        h.max(1)
    }

    pub(super) fn render_gpu(&mut self) {
        self.render_gpu_inner(false);
    }

    fn render_gpu_inner(&mut self, retried: bool) {
        let dpi = self.dpi;
        let d = dpi as f32;
        let (pw, ph) = ((self.win_w * dpi).round().max(1.0) as u32, (self.win_h * dpi).round().max(1.0) as u32);
        let (win_x, win_y) = (self.win_x(), self.win_y());
        let (wx_px, wy_px) = ((win_x * dpi).round() as i32, (win_y * dpi).round() as i32);

        // Rasterize badge numbers lazily only when count or DPI/scale changes (DirectWrite grayscale)
        let b = self.b();
        let badge_h = b * 0.38;
        let badge_px = (badge_h * 0.64 * dpi * self.cfg.magnify).round().max(8.0) as i32;
        for it in &mut self.items {
            if it.badge > 0 && it.badge_text.as_ref().map(|t| (t.0, t.1)) != Some((it.badge, badge_px)) {
                let s = if it.badge > 999 { "999+".to_string() } else { it.badge.to_string() };
                it.badge_text = crate::dwrite::rasterize(&s, Font { face: gfx::ui_face(), px: badge_px, weight: 600 }, true)
                    .map(|m| (it.badge, badge_px, m));
            }
        }

        let edge = self.edge();
        let vertical = edge.vertical();
        let (sox, soy) = self.slide_offset();
        let (plx, ply, plw, plh) = self.plate_box();
        let radius = plate_radius(edge) as f32;

        // Compute tight screen-pixel interactive hit bounds for the invisible input window (`self.hwnd`).
        // The DirectComposition visual window (`vis_hwnd`) is WS_EX_LAYERED | WS_EX_TRANSPARENT so all
        // transparent headroom above/beside the dock and gaps between wing capsules pass clicks straight through.
        let tallest = self.items.iter().map(|i| i.size).fold(b, f64::max);
        let want_rect = (wx_px, wy_px, pw as i32, ph as i32);
        let dr = self.display.rect;
        let clamp_rect = |raw: RECT| -> Option<RECT> {
            let r = RECT {
                left: raw.left.max(dr.left),
                top: raw.top.max(dr.top),
                right: raw.right.min(dr.right),
                bottom: raw.bottom.min(dr.bottom),
            };
            (r.right > r.left && r.bottom > r.top).then_some(r)
        };
        let mut hit_rects: Vec<RECT> = Vec::with_capacity(3);
        if self.hide.value < 0.98 && plw > 1.0 && plh > 1.0 {
            let main_raw = match edge {
                DockEdge::Bottom => {
                    let top_dip = (ply + soy - 2.0).min(ply + soy + plh - icon_pad(edge) - tallest - 2.0);
                    RECT {
                        left: wx_px + ((plx + sox - 2.0) * dpi).floor() as i32,
                        top: wy_px + (top_dip * dpi).floor() as i32,
                        right: wx_px + ((plx + sox + plw + 2.0) * dpi).ceil() as i32,
                        bottom: wy_px + ph as i32,
                    }
                }
                DockEdge::Left => {
                    let right_dip = (plx + sox + plw + 2.0).max(plx + sox + icon_pad(edge) + tallest + 2.0);
                    RECT {
                        left: wx_px,
                        top: wy_px + ((ply + soy - 2.0) * dpi).floor() as i32,
                        right: wx_px + (right_dip * dpi).ceil() as i32,
                        bottom: wy_px + ((ply + soy + plh + 2.0) * dpi).ceil() as i32,
                    }
                }
                DockEdge::Right => {
                    let left_dip = (plx + sox - 2.0).min(plx + sox + plw - icon_pad(edge) - tallest - 2.0);
                    RECT {
                        left: wx_px + (left_dip * dpi).floor() as i32,
                        top: wy_px + ((ply + soy - 2.0) * dpi).floor() as i32,
                        right: wx_px + pw as i32,
                        bottom: wy_px + ((ply + soy + plh + 2.0) * dpi).ceil() as i32,
                    }
                }
            };
            if let Some(r) = clamp_rect(main_raw) {
                hit_rects.push(r);
            }
            for wr in [self.wing_layout.left, self.wing_layout.right].into_iter().flatten() {
                let raw = RECT {
                    left: wx_px + ((wr.x + sox - 2.0) * dpi).floor() as i32,
                    top: wy_px + ((wr.y + soy - 2.0) * dpi).floor() as i32,
                    right: wx_px + ((wr.x + wr.w + sox + 2.0) * dpi).ceil() as i32,
                    bottom: wy_px + ((wr.y + wr.h + soy + 2.0) * dpi).ceil() as i32,
                };
                if let Some(r) = clamp_rect(raw) {
                    hit_rects.push(r);
                }
            }
        }
        let want_hit = if hit_rects.is_empty() {
            (wx_px, wy_px + ph as i32, 0, 0)
        } else {
            let l = hit_rects.iter().map(|r| r.left).min().unwrap();
            let t = hit_rects.iter().map(|r| r.top).min().unwrap();
            let r = hit_rects.iter().map(|r| r.right).max().unwrap();
            let bt = hit_rects.iter().map(|r| r.bottom).max().unwrap();
            (l, t, r - l, bt - t)
        };

        // Skip redundant GPU present if nothing moved
        let frame_hash = self.compute_frame_hash(pw, ph, win_x, win_y);
        if self.drawn_hash == frame_hash
            && self.placed_rect == want_rect
            && self.placed_hit_rect == want_hit
            && self.placed_hit_rects == hit_rects
        {
            return;
        }
        self.drawn_hash = frame_hash;

        // Recover D3D11 device seamlessly if GPU reset occurred
        if self.gpu.as_ref().is_none_or(|g| !g.is_healthy()) {
            self.gpu = DockGpu::new().ok();
            self.placed_rect = (0, 0, 0, 0);
            if let Some(g) = &self.gpu {
                if !self.hidden {
                    g.show();
                }
            }
        }
        let Some(_) = self.gpu.as_ref() else { return };

        // Move/resize click-through visual window and tight hit window ONLY when bounds actually change
        if self.placed_rect != want_rect {
            if let Some(g) = &self.gpu {
                g.set_bounds(want_rect.0, want_rect.1, want_rect.2, want_rect.3, !self.menu_up);
            }
            self.placed_rect = want_rect;
        }
        if self.placed_hit_rect != want_hit || self.placed_hit_rects != hit_rects {
            let flags = if self.menu_up { SWP_NOACTIVATE | SWP_NOZORDER } else { SWP_NOACTIVATE };
            unsafe {
                let _ = SetWindowPos(self.hwnd, HWND_TOPMOST, want_hit.0, want_hit.1, want_hit.2, want_hit.3, flags);
                if hit_rects.len() <= 1 {
                    let _ = SetWindowRgn(self.hwnd, HRGN::default(), false);
                } else {
                    let mut acc = HRGN::default();
                    for rc in &hit_rects {
                        let part = CreateRectRgn(
                            rc.left - want_hit.0,
                            rc.top - want_hit.1,
                            rc.right - want_hit.0,
                            rc.bottom - want_hit.1,
                        );
                        if !part.is_invalid() {
                            if acc.is_invalid() {
                                acc = part;
                            } else {
                                let _ = CombineRgn(acc, acc, part, RGN_OR);
                                let _ = DeleteObject(part);
                            }
                        }
                    }
                    if !acc.is_invalid() && SetWindowRgn(self.hwnd, acc, false) == 0 {
                        let _ = DeleteObject(acc);
                    }
                }
            }
            self.placed_hit_rect = want_hit;
            self.placed_hit_rects = hit_rects;
        }

        let transparent = self.cfg.dock_transparent;
        // Prepare crisp 1:1 native wallpaper + live window backdrop texture (with 16 DIP refraction margin)
        if transparent {
            self.behind = None;
        } else {
            let pad_dip = 16.0;
            let (rl, rt, rr, rb) = match edge {
                DockEdge::Bottom => (win_x, win_y + ply - pad_dip, win_x + self.win_w, win_y + ply + plh + pad_dip),
                DockEdge::Left | DockEdge::Right => (
                    win_x + plx - pad_dip,
                    win_y + ply - pad_dip,
                    win_x + plx + plw + pad_dip,
                    win_y + ply + plh + pad_dip,
                ),
            };
            let dr = self.display.rect;
            let region = RECT {
                left: ((rl * dpi).floor() as i32).max(dr.left),
                top: ((rt * dpi).floor() as i32).max(dr.top),
                right: ((rr * dpi).ceil() as i32).min(dr.right),
                bottom: ((rb * dpi).ceil() as i32).min(dr.bottom),
            };
            let glass_id = self.glass.as_ref().map_or(0, |g| g.data().as_ptr() as usize);
            let bd_cached = self.behind.as_ref().is_some_and(|c| c.0 == region && c.1 == self.backdrop_gen && c.2 == glass_id)
                && self.backdrop.as_ref().filter(|_| self.cfg.live_glass).is_none_or(|b| b.region() == region);
            if !bd_cached {
                let prev = self.behind.take();
                if let Some(g) = &self.glass {
                    if self.wall_strip.as_ref().is_none_or(|w| w.0 != region || w.1 != glass_id) {
                        if let Some(mut strip) = Pixmap::new((region.right - region.left).max(1) as u32, (region.bottom - region.top).max(1) as u32) {
                            let (sx, sy, ox, oy) = self.glass_map;
                            let dx = (self.display.rect.left - region.left) as f32 + ox;
                            let dy = (self.display.rect.top - region.top) as f32 + oy;
                            let quality = if (sx - 1.0).abs() < 0.001 && (sy - 1.0).abs() < 0.001 {
                                FilterQuality::Nearest
                            } else {
                                FilterQuality::Bilinear
                            };
                            strip.draw_pixmap(
                                0,
                                0,
                                g.as_ref(),
                                &PixmapPaint { quality, ..Default::default() },
                                Transform::from_scale(sx, sy).post_translate(dx, dy),
                                None,
                            );
                            self.wall_strip = Some((region, glass_id, strip));
                        }
                    }
                    if let Some((_, _, strip)) = &self.wall_strip {
                        let mut comp = match prev {
                            Some((_, _, _, mut old_pm))
                                if old_pm.width() == strip.width() && old_pm.height() == strip.height() =>
                            {
                                old_pm.data_mut().copy_from_slice(strip.data());
                                old_pm
                            }
                            _ => strip.clone(),
                        };
                        if let Some(bd) = self.backdrop.as_mut().filter(|_| self.cfg.live_glass) {
                            if region != bd.region() {
                                bd.update(region);
                            }
                            bd.draw(region, &mut comp);
                        }
                        // Zero CPU acrylic blur: keep full 1:1 native sharpness for Apple Clear Liquid Glass optics.
                        self.behind = Some((region, self.backdrop_gen, glass_id, comp));
                    }
                }
            }

            // Update contrast-aware running dot brightness from the cached backdrop strip (O(1) array lookup)
            if let Some((reg, _, _, comp)) = &self.behind {
                let (bw, bh) = (comp.width() as i32, comp.height() as i32);
                let data = comp.data();
                for it in &mut self.items {
                    if it.size < 0.5 {
                        continue;
                    }
                    let (dcx, dcy) = match edge {
                        DockEdge::Bottom => (it.pos_x.value + it.size * 0.5, ply + plh - 5.0),
                        DockEdge::Left => (plx + 3.5, it.pos_x.value + it.size * 0.5),
                        DockEdge::Right => (plx + plw - 3.5, it.pos_x.value + it.size * 0.5),
                    };
                    let sx = ((win_x + dcx + sox) * dpi).round() as i32 - reg.left;
                    let sy = ((win_y + dcy + soy) * dpi).round() as i32 - reg.top;
                    if sx >= 0 && sx < bw && sy >= 0 && sy < bh {
                        let off = ((sy * bw + sx) * 4) as usize;
                        let lum = 0.0722 * data[off] as f32 + 0.7152 * data[off + 1] as f32 + 0.2126 * data[off + 2] as f32;
                        let thresh = if it.dot_dark { 132.0 } else { 154.0 };
                        it.dot_dark = lum > thresh;
                    }
                }

                // Sample average backdrop luma under Left & Right wing capsules for adaptive glyph contrast
                for (wi, wr) in [self.wing_layout.left, self.wing_layout.right].into_iter().enumerate() {
                    let Some(wr) = wr else { continue };
                    let x0 = (((win_x + wr.x + sox) * dpi).round() as i32 - reg.left).clamp(0, (bw - 1).max(0));
                    let y0 = (((win_y + wr.y + soy) * dpi).round() as i32 - reg.top).clamp(0, (bh - 1).max(0));
                    let x1 = (((win_x + wr.x + wr.w + sox) * dpi).round() as i32 - reg.left).clamp(x0 + 1, bw.max(1));
                    let y1 = (((win_y + wr.y + wr.h + soy) * dpi).round() as i32 - reg.top).clamp(y0 + 1, bh.max(1));
                    let step_x = ((x1 - x0) / 8).max(1);
                    let step_y = ((y1 - y0) / 4).max(1);
                    let (mut sum, mut cnt) = (0.0f32, 0u32);
                    let mut sy = y0;
                    while sy < y1 {
                        let mut sx = x0;
                        while sx < x1 {
                            let off = ((sy * bw + sx) * 4) as usize;
                            sum += 0.0722 * data[off] as f32 + 0.7152 * data[off + 1] as f32 + 0.2126 * data[off + 2] as f32;
                            cnt += 1;
                            sx += step_x;
                        }
                        sy += step_y;
                    }
                    if cnt > 0 {
                        let avg = sum / cnt as f32;
                        let thresh = if self.wing_dark_ink[wi] { 136.0 } else { 160.0 };
                        self.wing_dark_ink[wi] = avg > thresh;
                    }
                }
            }
        }

        // Pre-compute icon reflection RGB & stable content-addressed texture key (never raw Rc pointer)
        for it in &mut self.items {
            if let Some(ic) = &it.icon {
                let ptr = Rc::as_ptr(ic) as usize;
                if it.reflection.is_none_or(|(_, p)| p != ptr) {
                    let rgb = gfx::icon_reflection(ic);
                    it.reflection = Some(([rgb[0] as f32 / 255.0, rgb[1] as f32 / 255.0, rgb[2] as f32 / 255.0], ptr));
                }
                if it.icon_tex_key.is_none_or(|(p, _)| p != ptr) {
                    it.icon_tex_key = Some((ptr, dock_icon_key(&it.key, ic)));
                }
            } else {
                it.icon_tex_key = None;
            }
        }

        let tint = self.cfg.dock_tint_rgba(self.system_dark).map_or([0.0; 4], |(r, g, b, a)| {
            [r as f32 / 255.0, g as f32 / 255.0, b as f32 / 255.0, a as f32 / 255.0]
        });

        let (cmx, _) = self.cursor();
        let Some(gpu) = self.gpu.as_mut() else { return };
        if gpu.ensure_size(pw, ph).is_err() {
            if !retried {
                crate::gfx::reset_d3d();
                self.gpu = DockGpu::new().ok();
                self.placed_rect = (0, 0, 0, 0);
                self.drawn_hash = 0;
                if let Some(g) = &self.gpu {
                    if !self.hidden {
                        g.show();
                    }
                }
                self.render_gpu_inner(true);
            }
            return;
        }
        let bd_xform = if let Some((reg, gen, gid, comp)) = &self.behind {
            gpu.sync_backdrop((*gen, *gid ^ ((reg.left as usize) << 16) ^ (reg.top as usize)), comp);
            let ox = (reg.left - wx_px) as f32;
            let oy = (reg.top - wy_px) as f32;
            [ox, oy, 1.0 / comp.width().max(1) as f32, 1.0 / comp.height().max(1) as f32]
        } else {
            gpu.clear_backdrop();
            [0.0, 0.0, 1.0, 1.0]
        };

        gpu.begin_frame();

        // 1. Separators (analytical dual-contrast SDF hairline: crisp over both light and dark wallpapers)
        let sep_rgba = [1.0, 1.0, 1.0, 0.44];
        for &sx in &self.seps {
            let pad = if vertical { (plh.min(plw) * 0.24) as f32 } else { (plh * 0.20).round() as f32 };
            if vertical {
                gpu.push_rrect(
                    ((plx + sox) as f32 + pad) * d,
                    ((sx + soy) as f32) * d,
                    (plw as f32 - 2.0 * pad) * d,
                    1.5 * d,
                    0.75 * d,
                    [0.0, 0.0, 0.0, 0.22],
                    0.0,
                    0.0,
                );
                gpu.push_rrect(
                    ((plx + sox) as f32 + pad) * d,
                    ((sx + soy - 0.5) as f32) * d,
                    (plw as f32 - 2.0 * pad) * d,
                    1.0 * d,
                    0.5 * d,
                    sep_rgba,
                    0.0,
                    0.0,
                );
            } else {
                gpu.push_rrect(
                    ((sx + sox) as f32) * d,
                    ((ply + soy) as f32 + pad) * d,
                    1.5 * d,
                    (plh as f32 - 2.0 * pad) * d,
                    0.75 * d,
                    [0.0, 0.0, 0.0, 0.22],
                    0.0,
                    0.0,
                );
                gpu.push_rrect(
                    ((sx + sox - 0.5) as f32) * d,
                    ((ply + soy) as f32 + pad) * d,
                    1.0 * d,
                    (plh as f32 - 2.0 * pad) * d,
                    0.5 * d,
                    sep_rgba,
                    0.0,
                    0.0,
                );
            }
        }

        // 2. Icons, contact reflection glows, running dots (dragged icon floats on top)
        let pressed_key = self.pressed.clone();
        let last = pressed_key.as_ref().and_then(|k| self.items.iter().position(|i| &i.key == k));
        let mut badges_to_draw = Vec::new();
        let outer = match edge {
            DockEdge::Bottom => ply + plh,
            DockEdge::Left => plx,
            DockEdge::Right => plx + plw,
        };

        for idx in (0..self.items.len()).filter(|&i| Some(i) != last).chain(last) {
            let it = &self.items[idx];
            if it.size < 0.5 {
                continue;
            }
            let is_pressed = pressed_key.as_deref() == Some(it.key.as_str());
            let (bounce, squash_x, squash_y) = if it.attention_bounce {
                let cur = it.bounce_t % ATTENTION_CYCLE;
                let h = if cur < ATTENTION_HOP {
                    b * 0.88 * (std::f64::consts::PI * cur / ATTENTION_HOP).sin()
                } else {
                    0.0
                };
                (h, 1.0, 1.0)
            } else if it.bounce_t > 0.0 {
                let (hr, sx, sy) = anim::launch_bounce(it.bounce_t, LAUNCH_PERIOD);
                (b * hr, sx, sy)
            } else {
                (0.0, 1.0, 1.0)
            };

            // Tactile spring press squash (shrinks ~6% on mouse-down, elastic rebound on release)
            let press_scale = 1.0 - 0.065 * it.press.value;
            let drag_lift = if is_pressed && self.dragging { 1.06 } else { 1.0 };
            let draw_w = it.size * squash_x * press_scale * drag_lift;
            let draw_h = it.size * squash_y * press_scale * drag_lift;
            let along = if is_pressed && self.dragging {
                self.drag_x - it.size * 0.5
            } else {
                it.pos_x.value
            };
            let cross = crate::config::icon_cross(edge, outer, icon_pad(edge), it.size, bounce);
            let (base_x, base_y) = match edge {
                DockEdge::Bottom => (along, cross),
                DockEdge::Left | DockEdge::Right => (cross, along),
            };
            let ix = base_x + (it.size - draw_w) * 0.5;
            let iy = base_y + (it.size - draw_h);

            let opacity = if is_pressed && self.dragging {
                if self.drag_out { 0.45 } else { 0.94 }
            } else {
                (it.presence.value * 1.3).min(1.0)
            } as f32;
            let dim = (it.press.value * 0.24).clamp(0.0, 0.3) as f32;
            let tilt = if is_pressed && self.dragging { self.drag_tilt.value as f32 } else { 0.0 };

            // Grounded ambient drop shadow (transparent dock) or colored optical glass reflection (glass plate)
            if !vertical && !(is_pressed && self.dragging) && it.size >= 8.0 {
                let lift_fade = (1.0 - (bounce / b * 1.4).clamp(0.0, 1.0)) as f32;
                let fx = ((ix + draw_w * 0.5 + sox) * dpi) as f32;
                if transparent {
                    let fy = ((iy + draw_h + soy + 1.2) * dpi) as f32;
                    let sh_a = opacity * (0.24 + 0.08 * (it.scale.value - 1.0).clamp(0.0, 1.0) as f32) * lift_fade;
                    gpu.push_contact_glow(fx, fy, (draw_w * 0.42 * dpi) as f32, (draw_h * 0.11 * dpi) as f32, [0.0, 0.0, 0.0], sh_a);
                } else if let Some((rgb, _)) = it.reflection {
                    let glow_a = opacity * (0.28 + 0.14 * (it.scale.value - 1.0).clamp(0.0, 1.0) as f32) * lift_fade;
                    let fy = ((ply + plh - icon_pad(edge) + soy + 1.5) * dpi) as f32;
                    gpu.push_contact_glow(fx, fy, (draw_w * 0.48 * dpi) as f32, (draw_h * 0.16 * dpi) as f32, rgb, glow_a);
                }
            }

            if let Some(ic) = &it.icon {
                let key = it.icon_tex_key.map_or_else(|| dock_icon_key(&it.key, ic), |(_, k)| k);
                if gpu.ensure_texture(key, ic, true) {
                    gpu.push_texture(
                        key,
                        ((ix + sox) * dpi) as f32,
                        ((iy + soy) * dpi) as f32,
                        (draw_w * dpi) as f32,
                        (draw_h * dpi) as f32,
                        opacity,
                        dim,
                        tilt,
                    );
                }
            }

            // Running indicator dots (analytical SDF circles)
            let da = (it.dot.value * it.presence.value) as f32;
            if da > 0.01 {
                let count = it.dots.value.max(1.0);
                let rad = (2.05 - 0.22 * (count - 1.0).min(1.0)) as f32;
                for k in 0..count.ceil() as usize {
                    let ak = da * (count - k as f64).clamp(0.0, 1.0) as f32;
                    let dx = (k as f64 - (count - 1.0) * 0.5) * DOT_STEP;
                    let (dcx, dcy) = match edge {
                        DockEdge::Bottom => (base_x + it.size * 0.5 + dx, ply + plh - 5.2),
                        DockEdge::Left => (plx + 4.0, base_y + it.size * 0.5 + dx),
                        DockEdge::Right => (plx + plw - 4.0, base_y + it.size * 0.5 + dx),
                    };
                    let rgba = if transparent {
                        [0.98, 0.98, 1.0, 0.96 * ak]
                    } else if it.dot_dark {
                        [0.12, 0.12, 0.14, 0.88 * ak]
                    } else {
                        [0.96, 0.96, 0.98, 0.90 * ak]
                    };
                    if transparent {
                        let hrad = rad + 1.05;
                        let hdiam = hrad * 2.0 * d;
                        gpu.push_rrect(
                            ((dcx + sox) * dpi) as f32 - hrad * d,
                            ((dcy + soy + 0.4) * dpi) as f32 - hrad * d,
                            hdiam,
                            hdiam,
                            hrad * d,
                            [0.0, 0.0, 0.0, 0.52 * ak],
                            0.0,
                            0.0,
                        );
                    }
                    let diam = rad * 2.0 * d;
                    gpu.push_rrect(
                        ((dcx + sox) * dpi) as f32 - rad * d,
                        ((dcy + soy) * dpi) as f32 - rad * d,
                        diam,
                        diam,
                        rad * d,
                        rgba,
                        0.0,
                        0.0,
                    );
                }
            }

            if it.badge > 0 {
                badges_to_draw.push((idx, ix, iy, draw_w, opacity));
            }
        }

        // 3. Unread badges (SDF pill + fixed-slot DirectWrite grayscale text)
        for (idx, ix, iy, draw_w, op) in badges_to_draw {
            let it = &mut self.items[idx];
            let Some((b_val, b_px, txt)) = &it.badge_text else { continue };
            let (b_val, b_px) = (*b_val, *b_px);
            let s = draw_w / b;
            let h = badge_h * s;
            let text_scale = s / self.cfg.magnify;
            let (tw, th) = (txt.w as f64 / dpi * text_scale, txt.h as f64 / dpi * text_scale);
            let bw = (tw + 2.0 * 0.26 * h).max(h);
            let bx = ix + draw_w * 0.94 - bw * 0.72;
            let by = iy + draw_w * 0.05 - h * 0.32;
            // Subtle drop shadow
            gpu.push_rrect(
                ((bx - 0.5 + sox) * dpi) as f32,
                ((by + 0.8 + soy) * dpi) as f32,
                ((bw + 1.0) * dpi) as f32,
                ((h + 1.0) * dpi) as f32,
                ((h * 0.5 + 0.5) * dpi) as f32,
                [0.0, 0.0, 0.0, 0.24 * op],
                0.0,
                0.0,
            );
            // macOS system red pill (#FF3B30)
            gpu.push_rrect(
                ((bx + sox) * dpi) as f32,
                ((by + soy) * dpi) as f32,
                (bw * dpi) as f32,
                (h * dpi) as f32,
                (h * 0.5 * dpi) as f32,
                [1.0, 0.23, 0.19, op],
                0.0,
                0.0,
            );
            let slot = dock_badge_slot(&it.key);
            let ok = if !gpu.has_texture(slot) || it.badge_uploaded != Some((b_val, b_px)) {
                let up = gpu.upsert_slot_rgba(slot, txt.w, txt.h, &txt.bgra);
                if up {
                    it.badge_uploaded = Some((b_val, b_px));
                }
                up
            } else {
                true
            };
            if ok {
                let tx = bx + (bw - tw) * 0.5;
                let ty = by + (h - th) * 0.5 - h * 0.02;
                gpu.push_dwrite_text(
                    slot,
                    ((tx + sox) * dpi).round() as f32,
                    ((ty + soy) * dpi).round() as f32,
                    (tw * dpi) as f32,
                    (th * dpi) as f32,
                    [1.0, 1.0, 1.0, op],
                );
            }
        }

        // 3b. Bottom Dock wing capsule foregrounds (Music controls + Desktop / Snip / Lock)
        // Uses fixed slots SLOT_WING_LEFT / SLOT_WING_RIGHT updated in-place via UpdateSubresource (zero orphan keys).
        let wing_op = (1.0 - self.hide.value * 0.6).clamp(0.0, 1.0) as f32;
        if wing_op > 0.01 {
            if let Some(lr) = self.wing_layout.left {
                if let Some(pm) = self.wing_cache.left_pixmap(
                    lr,
                    self.wing_layout.extra_w,
                    dpi,
                    self.wing_media.as_ref(),
                    self.wing_hover,
                    self.wing_pressed,
                    self.wing_dark_ink[0],
                ) {
                    let sig = Arc::as_ptr(&pm) as usize;
                    let ok = if !gpu.has_texture(SLOT_WING_LEFT) || self.wing_tex_sig[0] != sig {
                        let up = gpu.upsert_slot_rgba(SLOT_WING_LEFT, pm.width(), pm.height(), pm.data());
                        if up {
                            self.wing_tex_sig[0] = sig;
                        }
                        up
                    } else {
                        true
                    };
                    if ok {
                        gpu.push_texture(
                            SLOT_WING_LEFT,
                            ((lr.x + sox) * dpi).round() as f32,
                            ((lr.y + soy) * dpi).round() as f32,
                            pm.width() as f32,
                            pm.height() as f32,
                            wing_op,
                            0.0,
                            0.0,
                        );
                    }
                }
            }
            if let Some(rr) = self.wing_layout.right {
                if let Some(pm) = self.wing_cache.right_pixmap(
                    rr,
                    dpi,
                    self.wing_hover,
                    self.wing_pressed,
                    self.wing_dark_ink[1],
                ) {
                    let sig = Arc::as_ptr(&pm) as usize;
                    let ok = if !gpu.has_texture(SLOT_WING_RIGHT) || self.wing_tex_sig[1] != sig {
                        let up = gpu.upsert_slot_rgba(SLOT_WING_RIGHT, pm.width(), pm.height(), pm.data());
                        if up {
                            self.wing_tex_sig[1] = sig;
                        }
                        up
                    } else {
                        true
                    };
                    if ok {
                        gpu.push_texture(
                            SLOT_WING_RIGHT,
                            ((rr.x + sox) * dpi).round() as f32,
                            ((rr.y + soy) * dpi).round() as f32,
                            pm.width() as f32,
                            pm.height() as f32,
                            wing_op,
                            0.0,
                            0.0,
                        );
                    }
                }
            }
        }

        // 4. Morphing Hover Tooltip Pill (Dynamic-Island style spring glide + DirectWrite fixed slot)
        let la = self.label_alpha.value as f32;
        if la > 0.01 {
            if let Some((_, txt)) = &self.label {
                let mut lx = self.label_x.value;
                let mut ly = self.label_y.value;
                let lw = self.label_w.value;
                let lh = self.label_h;
                let lift = if self.cfg.reduce_motion { 0.0 } else { (1.0 - la as f64) * 4.5 };
                match edge {
                    DockEdge::Bottom => ly += lift,
                    DockEdge::Left => lx -= lift,
                    DockEdge::Right => lx += lift,
                }
                // Soft shadow under pill
                gpu.push_rrect(
                    ((lx - 1.0 + sox) * dpi) as f32,
                    ((ly + 1.5 + soy) * dpi) as f32,
                    ((lw + 2.0) * dpi) as f32,
                    ((lh + 2.0) * dpi) as f32,
                    (8.5 * dpi) as f32,
                    [0.0, 0.0, 0.0, 0.22 * la],
                    0.0,
                    0.0,
                );
                // Dark frosted pill with crisp 1px specular border
                gpu.push_rrect(
                    ((lx + sox) * dpi) as f32,
                    ((ly + soy) * dpi) as f32,
                    (lw * dpi) as f32,
                    (lh * dpi) as f32,
                    (7.5 * dpi) as f32,
                    [0.14, 0.14, 0.16, 0.86 * la],
                    0.9 * d,
                    0.26,
                );
                let ok = if !gpu.has_texture(SLOT_TOOLTIP) || self.label_uploaded_ver != self.label_ver {
                    let up = gpu.upsert_slot_rgba(SLOT_TOOLTIP, txt.w, txt.h, &txt.bgra);
                    if up {
                        self.label_uploaded_ver = self.label_ver;
                    }
                    up
                } else {
                    true
                };
                if ok {
                    let tw = txt.w as f32;
                    let th = txt.h as f32;
                    let tx = ((lx + (lw - tw as f64 / dpi) * 0.5 + sox) * dpi).round() as f32;
                    let ty = ((ly + (lh - th as f64 / dpi) * 0.5 + soy) * dpi).round() as f32;
                    gpu.push_dwrite_text(SLOT_TOOLTIP, tx, ty, tw, th, [1.0, 1.0, 1.0, la]);
                }
            }
        }

        let plate_alpha = if transparent { 0.0 } else { (1.0 - self.hide.value * 0.35).clamp(0.0, 1.0) as f32 };
        let mut plates = Vec::with_capacity(3);
        plates.push(PlateUniforms {
            win_size: [pw as f32, ph as f32],
            plate_pos: [((plx + sox) * dpi) as f32, ((ply + soy) * dpi) as f32],
            plate_size: [(plw * dpi) as f32, (plh * dpi) as f32],
            plate_radius: radius * d,
            dpi: d,
            tint_rgba: tint,
            lens_pos: if vertical {
                [((plx + plw * 0.5 + sox) * dpi) as f32, ((self.lens_x.value + soy) * dpi) as f32]
            } else {
                [((self.lens_x.value + sox) * dpi) as f32, ((ply + plh * 0.44 + soy) * dpi) as f32]
            },
            lens_power: if transparent { 0.0 } else { self.lens_power.value as f32 },
            plate_alpha,
            bd_xform,
            has_backdrop: 0.0,
            dark_mode: if self.system_dark { 1.0 } else { 0.0 },
            vertical: if vertical { 1.0 } else { 0.0 },
            pad0: 0.0,
        });
        for (wi, wr) in [self.wing_layout.left, self.wing_layout.right].into_iter().enumerate() {
            let Some(wr) = wr else { continue };
            let cap_hot = self.wing_capsule_hover == Some(wi) && !self.cfg.reduce_motion && !transparent;
            plates.push(PlateUniforms {
                win_size: [pw as f32, ph as f32],
                plate_pos: [((wr.x + sox) * dpi) as f32, ((wr.y + soy) * dpi) as f32],
                plate_size: [(wr.w * dpi) as f32, (wr.h * dpi) as f32],
                plate_radius: (wr.r * dpi) as f32,
                dpi: d,
                tint_rgba: tint,
                lens_pos: [((cmx + sox) * dpi) as f32, ((wr.y + wr.h * 0.44 + soy) * dpi) as f32],
                lens_power: if cap_hot { 0.85 } else { 0.0 },
                plate_alpha,
                bd_xform,
                has_backdrop: 0.0,
                dark_mode: if self.system_dark { 1.0 } else { 0.0 },
                vertical: 0.0,
                pad0: 0.0,
            });
        }

        if gpu.finish_and_present(&plates).is_err() && !retried {
            self.gpu = DockGpu::new().ok();
            self.placed_rect = (0, 0, 0, 0);
            self.drawn_hash = 0;
            if let Some(g) = &self.gpu {
                if !self.hidden {
                    g.show();
                }
            }
            self.render_gpu_inner(true);
        }
    }

}
