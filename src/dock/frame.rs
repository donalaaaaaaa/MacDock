//! Analytical spring physics frame step, magnification wave, drop zones, and picker dwell.

use super::*;

impl Dock {
    // -------------------------------------------------------------- frame (analytical physics + GPU render)

    pub fn frame(&mut self) {
        if self.hidden {
            self.awake = false;
            return;
        }
        let t = self.clock.elapsed().as_secs_f64();
        let dt = (t - self.last_t).clamp(0.0, 0.05);
        self.last_t = t;
        let now = Instant::now();
        let instant = self.cfg.reduce_motion;

        if self.pressed.is_some() {
            self.track_drag(dt);
        } else if self.drag_tilt.advance(0.0, anim::DRAG_TILT, dt, instant) {
            // settle pendulum back to upright
        }

        let (b, gap, plate_h, mag) = (self.b(), self.gap(), self.plate_h(), self.cfg.magnify);
        let (mx, my) = self.cursor();
        let edge = self.edge();
        let side = edge.vertical();
        let span = if side { self.win_h } else { self.win_w };
        let pointer = self.along(mx, my);
        let plate_bottom = self.win_h - self.bottom_gap();
        let plate_top = plate_bottom - plate_h;
        let tallest = self.items.iter().map(|i| i.size).fold(b, f64::max);
        let (px0, _, pw0, _) = self.plate_box();

        let mut hovering = self.hide.value < 0.5
            && pointer >= self.plate_left
            && pointer <= self.plate_left + self.plate_w
            && match edge {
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

        // Auto-hide analytical spring with approach-velocity boost
        let cross = match edge {
            DockEdge::Bottom => my,
            DockEdge::Left => -mx,
            DockEdge::Right => mx,
        };
        let toward = (cross - self.last_cross.replace(cross).unwrap_or(cross)) / dt.max(0.004);
        let boost = if self.hide.value > 0.0 && !self.fullscreen { (toward / 900.0).clamp(0.0, 1.0) } else { 0.0 };
        let hide_spec = anim::AUTO_HIDE.scaled((1.0 + 0.45 * boost) * self.cfg.hide_speed.clamp(0.25, 4.0));
        let slides = self.cfg.auto_hide || self.fullscreen;
        let mut show = true;
        let mut moving = false;
        let prev_wing_cap = if self.hide.value < 0.5 && !self.dragging && !self.menu_up {
            self.wing_layout.hit_capsule(mx, my)
        } else {
            None
        };
        if slides {
            if hovering
                || prev_wing_cap.is_some()
                || self.wing_pressed.is_some()
                || self.dragging
                || self.pressed.is_some()
                || self.at_bottom_edge()
                || crate::picker::is_open()
            {
                self.last_near = now;
            }
            show = (now < self.peek_until && !self.fullscreen)
                || now_secs(now, self.last_near) < self.cfg.hide_delay_ms / 1000.0;
            let goal = if show { 0.0 } else { 1.0 };
            moving |= self.hide.advance(goal, hide_spec, dt, instant);
            self.hide.value = self.hide.value.clamp(0.0, 1.0);
        } else {
            moving |= self.hide.advance(0.0, hide_spec, dt, instant);
            self.hide.value = self.hide.value.clamp(0.0, 1.0);
        }

        // Precompute shared analytical spring matrices ONCE per frame for all icons!
        let speed = self.cfg.magnify_speed.clamp(0.25, 4.0);
        let scale_coeff = (if hovering { anim::MAGNIFY_IN } else { anim::MAGNIFY_OUT }).scaled(speed).coeff(dt, instant);
        let pres_coeff = anim::PRESENCE.coeff(dt, instant);
        let press_coeff = anim::PRESS.coeff(dt, instant);
        let dot_coeff = anim::DOT.coeff(dt, instant);
        let slot_coeff = anim::SLOT_REORDER.coeff(dt, instant);

        // Liquid lens smooth tracking
        let lit = hovering && !instant && !self.dragging;
        if lit {
            if !self.lens_active {
                self.lens_x.snap(pointer);
                self.lens_active = true;
            } else {
                moving |= self.lens_x.advance(pointer, anim::LENS_TRACK.scaled(speed.sqrt()), dt, false);
            }
        }
        moving |= self.lens_power.advance(if lit { 1.0 } else { 0.0 }, anim::FADE, dt, instant);
        self.lens_power.value = self.lens_power.value.clamp(0.0, 1.0);
        if self.lens_power.value <= 0.001 && !lit {
            self.lens_active = false;
        }

        // Magnification wave from resting layout (zero feedback oscillation)
        let rest_w = self.width(|_| 1.0) + self.along_pad() * 2.0;
        let mut x = (span - rest_w) / 2.0 + self.along_pad();
        let r = (b + gap) * 3.0;
        let mut shift = 0.0;
        let fg = unsafe { GetForegroundWindow() };
        let fg_root = unsafe { GetAncestor(fg, GA_ROOTOWNER) };
        let pressed_key = self.pressed.as_deref();
        let dots_on = self.cfg.window_dots;

        for it in &mut self.items {
            if it.sep_before {
                x += gap + 1.0;
            }
            let center = x + b * it.presence.value * 0.5;
            x += (b + gap) * it.presence.value;

            let target_scale = if hovering { 1.0 + (mag - 1.0) * anim::wave(pointer - center, r) } else { 1.0 };
            shift += focus_offset(center - pointer, b, b + gap, target_scale, it.presence.value);

            moving |= it.scale.step(target_scale, scale_coeff);
            it.scale.value = it.scale.value.clamp(1.0, (mag + 0.08).max(1.0));

            moving |= it.presence.step(if it.leaving { 0.0 } else { 1.0 }, pres_coeff);
            it.presence.value = it.presence.value.clamp(0.0, 1.0);

            let is_pressed = pressed_key == Some(it.key.as_str()) && !self.dragging;
            moving |= it.press.step(if is_pressed { 1.0 } else { 0.0 }, press_coeff);

            if it.attention {
                let timed_out = !self.cfg.attention_repeat
                    && it.attention_started.elapsed().as_secs_f64() > ATTENTION_CYCLE * 5.0;
                if it.wins.is_empty() || it.wins.iter().any(|w| w.hwnd == fg || w.hwnd == fg_root) || timed_out {
                    it.attention = false;
                }
            }
            if (it.launching && self.cfg.launch_bounce) || it.attention || it.bounce_t > 0.0 {
                moving = true;
            }
        }
        self.items.retain(|i| !(i.leaving && i.presence.value < 0.008));

        let content_w = self.width(|i| i.scale.value);
        self.plate_w = content_w + self.along_pad() * 2.0;
        let margin = (span - self.plate_w) * 0.5;
        let room = margin.max(0.0).min(b * 0.65);
        let shift_goal = shift.clamp(-room, room);
        moving |= self.focus_shift.step(shift_goal, scale_coeff);
        self.focus_shift.value = self.focus_shift.value.clamp(-room, room);
        self.plate_left = margin + self.focus_shift.value;

        // Compute bottom Dock Left (Music) & Right (Desktop / Snip / Lock) wing capsules
        let want_expand = if self.wing_media.is_some() { 1.0 } else { 0.0 };
        moving |= self.wing_expand.advance(want_expand, anim::FADE, dt, instant);
        self.wing_expand.value = self.wing_expand.value.clamp(0.0, 1.0);
        self.wing_layout = if self.main_dock() && edge == DockEdge::Bottom {
            let mag_exc = 1.125 * b * (mag - 1.0).max(0.0);
            WingLayout::compute(
                self.screen_w,
                self.win_w,
                rest_w,
                mag_exc,
                self.plate_left,
                plate_top,
                self.plate_w,
                plate_h,
                self.wing_expand.value,
            )
        } else {
            WingLayout::default()
        };
        let wing_active = self.hide.value < 0.5 && !self.dragging && !self.menu_up;
        self.wing_hover = if wing_active { self.wing_layout.hit(mx, my) } else { None };
        self.wing_capsule_hover = if wing_active { self.wing_layout.hit_capsule(mx, my) } else { None };

        // Place icons along the dock with smooth spring reorder
        self.hovered = None;
        self.seps.clear();
        let mut x = self.plate_left + self.along_pad();
        for (idx, it) in self.items.iter_mut().enumerate() {
            if it.sep_before {
                self.seps.push(x + 0.5);
                x += gap + 1.0;
            }
            let size = b * it.scale.value * it.presence.value;
            it.slot_x = x;
            if it.displaced {
                let still = it.pos_x.step(x, slot_coeff);
                it.displaced = still;
                moving |= still;
            } else {
                it.pos_x.snap(x);
            }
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
                it.bounce_t += dt * if it.launching || it.folder { 1.0 } else { 1.45 };
                let cur = it.bounce_t % LAUNCH_PERIOD;
                if !it.launching && cur < prev {
                    it.bounce_t = 0.0;
                }
            }

            let want_dot = if it.running() { 1.0 } else { 0.0 };
            moving |= it.dot.step(want_dot, dot_coeff);
            let want_dots = if dots_on { it.wins.len().clamp(1, MAX_DOTS) as f64 } else { 1.0 };
            moving |= it.dots.step(want_dots, dot_coeff);

            if hovering && !self.dragging && pointer >= x - gap * 0.5 && pointer < x + size + gap * 0.5 {
                self.hovered = Some(idx);
            }
            x += (b * it.scale.value + gap) * it.presence.value;
        }

        if self.drag_files {
            self.publish_drop_zones(gap);
            self.spring_tick();
        } else {
            self.spring = None;
            self.picker_tick();
        }
        if self.cfg.attention_repeat && self.items.iter().any(|i| i.attention) {
            self.peek(ATTENTION_CYCLE);
        }

        // Morphing hover tooltip pill (spring-interpolated X / Y / Width + Opacity)
        let wing_tip = if self.hovered.is_none() && !self.menu_up && !crate::picker::is_open() {
            self.wing_hover
        } else {
            None
        };
        let want_label = if (self.hovered.is_some() || wing_tip.is_some()) && !self.menu_up && !crate::picker::is_open() {
            1.0
        } else {
            0.0
        };
        if let Some(i) = self.hovered {
            let item = &self.items[i];
            let name = if item.key == "trash" || item.key == "downloads" || item.launch.as_deref() == Some(APPS_ITEM) {
                crate::i18n::t(&item.name)
            } else {
                &item.name
            };
            if self.label.as_ref().map(|l| l.0.as_str()) != Some(name) {
                let font = Font { face: gfx::ui_face(), px: (14.0 * self.dpi).round().max(9.0) as i32, weight: 500 };
                self.label = crate::dwrite::rasterize(name, font, true).map(|m| (name.to_string(), m));
                self.label_ver = self.label_ver.wrapping_add(1);
            }
            if let Some((_, txt)) = &self.label {
                let it = &self.items[i];
                let (lw, lh) = (txt.w as f64 / self.dpi + 22.0, txt.h as f64 / self.dpi + 10.0);
                let (ix, iy) = self.icon_xy(it.pos_x.value, it.size, 0.0);
                let (tx, ty) = match edge {
                    DockEdge::Bottom => (
                        (it.pos_x.value + it.size * 0.5 - lw * 0.5).clamp(4.0, (self.win_w - lw - 4.0).max(4.0)),
                        iy - lh - 10.0,
                    ),
                    DockEdge::Left => (
                        (ix + it.size + 10.0).min((self.win_w - lw - 4.0).max(4.0)),
                        (it.pos_x.value + it.size * 0.5 - lh * 0.5).clamp(4.0, (self.win_h - lh - 4.0).max(4.0)),
                    ),
                    DockEdge::Right => (
                        (ix - lw - 10.0).max(4.0),
                        (it.pos_x.value + it.size * 0.5 - lh * 0.5).clamp(4.0, (self.win_h - lh - 4.0).max(4.0)),
                    ),
                };
                if self.label_alpha.value <= 0.05 || instant || self.label_w.value <= 1.0 {
                    self.label_x.snap(tx);
                    self.label_y.snap(ty);
                    self.label_w.snap(lw);
                } else {
                    let lc = anim::LABEL_GLIDE.coeff(dt, false);
                    moving |= self.label_x.step(tx, lc);
                    moving |= self.label_y.step(ty, lc);
                    moving |= self.label_w.step(lw, lc);
                }
                self.label_h = lh;
            }
        } else if let Some(btn) = wing_tip {
            let playing = self.wing_media.as_ref().is_some_and(|m| m.playing);
            let name = btn.label(playing);
            if self.label.as_ref().map(|l| l.0.as_str()) != Some(name) {
                let font = Font { face: gfx::ui_face(), px: (14.0 * self.dpi).round().max(9.0) as i32, weight: 500 };
                self.label = crate::dwrite::rasterize(name, font, true).map(|m| (name.to_string(), m));
                self.label_ver = self.label_ver.wrapping_add(1);
            }
            if let (Some((_, txt)), Some((bx, by, bw, _))) = (&self.label, self.wing_layout.button_rect(btn)) {
                let (lw, lh) = (txt.w as f64 / self.dpi + 22.0, txt.h as f64 / self.dpi + 10.0);
                let tx = (bx + bw * 0.5 - lw * 0.5).clamp(4.0, (self.win_w - lw - 4.0).max(4.0));
                let ty = by - lh - 10.0;
                if self.label_alpha.value <= 0.05 || instant || self.label_w.value <= 1.0 {
                    self.label_x.snap(tx);
                    self.label_y.snap(ty);
                    self.label_w.snap(lw);
                } else {
                    let lc = anim::LABEL_GLIDE.coeff(dt, false);
                    moving |= self.label_x.step(tx, lc);
                    moving |= self.label_y.step(ty, lc);
                    moving |= self.label_w.step(lw, lc);
                }
                self.label_h = lh;
            }
        }
        moving |= self.label_alpha.advance(want_label, anim::FADE, dt, instant);
        self.label_alpha.value = self.label_alpha.value.clamp(0.0, 1.0);

        self.render_gpu();

        if self.fullscreen && !show && self.hide.value >= 0.995 {
            self.conceal();
            return;
        }
        let peeking = now < self.peek_until && !self.fullscreen;
        let hide_target = if slides && !peeking && now_secs(now, self.last_near) >= self.cfg.hide_delay_ms / 1000.0 {
            1.0
        } else {
            0.0
        };
        if !moving
            && !self.dragging
            && self.pressed.is_none()
            && self.wing_pressed.is_none()
            && self.wing_capsule_hover.is_none()
            && (self.hide.value - hide_target).abs() < 0.001
            && self.hide.velocity == 0.0
            && !hovering
            && self.items.iter().all(|i| !i.leaving)
        {
            self.awake = false;
            if let Some(g) = self.gpu.as_mut() {
                g.trim_cache(64);
            }
        }
    }

    fn publish_drop_zones(&self, gap: f64) {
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
        let zones = self
            .items
            .iter()
            .filter(|it| !it.leaving && !it.stack && !it.folder && (it.trash || it.launch.is_some() || it.exe.is_some() || it.aumid.is_some()))
            .map(|it| {
                let g = gap * 0.5;
                let cross = crate::config::icon_cross(edge, outer, icon_pad(edge), it.size, 0.0);
                let (ix, iy) = match edge {
                    DockEdge::Bottom => (it.pos_x.value, cross),
                    DockEdge::Left | DockEdge::Right => (cross, it.pos_x.value),
                };
                let (l, t, r, btm) = match edge {
                    DockEdge::Bottom => (it.pos_x.value - g, iy - 8.0, it.pos_x.value + it.size + g, win_h),
                    DockEdge::Left => (px, it.pos_x.value - g, ix + it.size + 8.0, it.pos_x.value + it.size + g),
                    DockEdge::Right => (ix - 8.0, it.pos_x.value - g, px + pw, it.pos_x.value + it.size + g),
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
        let wins = &self.items[i].wins;
        let h = wins.iter().find(|w| unsafe { !IsIconic(w.hwnd).as_bool() }).unwrap_or(&wins[0]).hwnd;
        shell::bring_up(h);
    }

    fn picker_tick(&mut self) {
        let cand = self
            .hovered
            .filter(|_| self.cfg.window_preview && !self.menu_up && !self.dragging && self.pressed.is_none() && self.hide.value < 0.05)
            .filter(|&i| !self.items[i].leaving && self.items[i].wins.len() >= 2);
        let Some(i) = cand else {
            self.picker_hover = None;
            return;
        };
        let key = self.items[i].key.clone();
        match &mut self.picker_hover {
            Some((k, since, done)) if *k == key => {
                if *done || since.elapsed().as_secs_f64() < PICKER_DWELL {
                    return;
                }
                *done = true;
            }
            _ => {
                self.picker_hover = Some((key, Instant::now(), false));
                return;
            }
        }
        if !crate::picker::available() || crate::picker::open_for(&self.items[i].key) {
            return;
        }
        let it = &self.items[i];
        let d = self.dpi;
        let (sx, sy, w, h) = self.icon_screen(it.pos_x.value, it.size);
        let (ox, oy) = self.slide_offset();
        let anchor = RECT {
            left: ((sx + ox) * d).round() as i32,
            top: ((sy + oy) * d).round() as i32,
            right: ((sx + ox + w) * d).round() as i32,
            bottom: ((sy + oy + h) * d).round() as i32,
        };
        let mut wins: Vec<(isize, String)> = it.wins.iter().map(|w| (w.hwnd.0 as isize, w.title.clone())).collect();
        wins.sort_by_key(|w| it.ring.iter().position(|h| *h == w.0).unwrap_or(usize::MAX));
        crate::picker::show(crate::picker::Request {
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
        });
    }

    fn width(&self, scale: impl Fn(&Item) -> f64) -> f64 {
        let (b, gap) = (self.b(), self.gap());
        let mut w = 0.0;
        for it in &self.items {
            if it.sep_before {
                w += gap + 1.0;
            }
            w += (b * scale(it) + gap) * it.presence.value;
        }
        (w - gap).max(0.0)
    }

}
