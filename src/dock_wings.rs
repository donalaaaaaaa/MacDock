//! Floating Clear Liquid Glass wing capsules flanking the bottom Dock:
//! - Left capsule: Music playback controls (Prev, Play/Pause, Next) expanding smoothly into a Now Playing card.
//! - Right capsule: Quick system actions (Show Desktop, Screenshot, Lock Screen).

use std::sync::Arc;

use tiny_skia::{
    Color, FillRule, FilterQuality, LineCap, Mask, Paint, PathBuilder, Pixmap, PixmapMut, PixmapPaint, Stroke, Transform,
};

use crate::gfx::{self, Font};
use crate::music::Media;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WingBtn {
    Prev,
    PlayPause,
    Next,
    Desktop,
    Snip,
    Lock,
}

impl WingBtn {
    pub fn is_media(self) -> bool {
        matches!(self, Self::Prev | Self::PlayPause | Self::Next)
    }

    pub fn label(self, playing: bool) -> &'static str {
        let key = match self {
            Self::Prev => "Previous Track",
            Self::PlayPause => {
                if playing {
                    "Pause"
                } else {
                    "Play"
                }
            }
            Self::Next => "Next Track",
            Self::Desktop => "Show Desktop",
            Self::Snip => "Screenshot",
            Self::Lock => "Lock Screen",
        };
        crate::i18n::t(key)
    }

    pub fn run(self, media: Option<&Media>) {
        match self {
            Self::Prev => crate::music::music_cmd_or_key(0, media),
            Self::PlayPause => crate::music::music_cmd_or_key(1, media),
            Self::Next => crate::music::music_cmd_or_key(2, media),
            Self::Desktop => toggle_desktop(),
            Self::Snip => crate::push(crate::Ev::StartSnip),
            Self::Lock => confirm_lock(),
        }
    }
}

/// Toggle desktop (Win+D) safely only when modifier keys are released so it never becomes Win+Ctrl+D.
pub fn toggle_desktop() {
    use windows::Win32::UI::Input::KeyboardAndMouse::*;
    let mods_clear = [VK_SHIFT, VK_MENU, VK_CONTROL, VK_LWIN, VK_RWIN]
        .iter()
        .all(|k| unsafe { GetAsyncKeyState(k.0 as i32) >= 0 });
    if mods_clear {
        crate::menubar::key(&[0x5B, b'D']);
    }
}

/// Show the pure-Rust Clear Liquid Glass lock confirmation modal before calling `LockWorkStation`.
pub fn confirm_lock() {
    crate::alert::confirm_lock();
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct WingRect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
    pub r: f64,
}

impl WingRect {
    pub fn contains(self, mx: f64, my: f64) -> bool {
        mx >= self.x && mx <= self.x + self.w && my >= self.y && my <= self.y + self.h
    }
}

#[derive(Clone, Debug, Default)]
pub struct WingLayout {
    pub left: Option<WingRect>,
    pub right: Option<WingRect>,
    pub extra_w: f64,
    pub buttons: Vec<(WingBtn, f64, f64, f64, f64)>,
}

/// Shared concentric wing metrics so outer buttons align exactly with semicircle end caps (`cx0 == r`).
fn wing_metrics(h: f64) -> (f64, f64) {
    let btn_w = (h * 0.64).clamp(32.0, 40.0);
    let pad_x = ((h - btn_w) * 0.5).clamp(10.0, 14.0);
    (btn_w, pad_x)
}

impl WingLayout {
    #[allow(clippy::too_many_arguments)]
    pub fn compute(
        screen_w: f64,
        win_w: f64,
        rest_w: f64,
        mag_exc: f64,
        plx: f64,
        ply: f64,
        plw: f64,
        plh: f64,
        expand_t: f64,
    ) -> Self {
        let mut out = Self::default();
        if plw <= 1.0 || plh <= 1.0 {
            return out;
        }
        let h = plh.clamp(40.0, 68.0);
        let y = ply + (plh - h) * 0.5;
        let r = h * 0.5;
        let (btn_w, pad_x) = wing_metrics(h);
        let compact_w = 3.0 * btn_w + 2.0 * pad_x;
        let edge_pad = 16.0;
        let max_extra_cap = 168.0;

        // Adaptive symmetric breathing gap anchored to the resting Dock edges so wings stay rock-steady
        // during icon magnification instead of jittering sideways every frame.
        let rest_plx = (win_w - rest_w) * 0.5;
        let rest_pr = rest_plx + rest_w;
        let scr_margin = (screen_w - rest_w) * 0.5;
        let t = ((scr_margin - 240.0) / 500.0).clamp(0.0, 1.0);
        let clear_mag = 18.0 + 16.0 * t;
        let rest_floor = 32.0 + 12.0 * t;
        let mut wing_gap = (mag_exc + clear_mag).max(rest_floor);
        wing_gap = wing_gap.min(64.0_f64.max(mag_exc + 18.0));

        // On narrow displays, gracefully tighten the gap before hiding wings
        let max_fit_gap = rest_plx - edge_pad - compact_w;
        if max_fit_gap < wing_gap {
            wing_gap = max_fit_gap.max(16.0);
        }

        // Static resting anchor + live collision safety floor
        let live_floor = 16.0;
        let left_anchor = (rest_plx - wing_gap).min(plx - live_floor);
        let right_anchor = (rest_pr + wing_gap).max(plx + plw + live_floor);

        // Left capsule: Music playback [Prev, PlayPause, Next], right edge anchored at `left_anchor`
        let left_space = left_anchor - edge_pad;
        if left_space >= compact_w {
            let max_extra = (left_space - compact_w).clamp(0.0, max_extra_cap);
            let extra = if max_extra >= 92.0 {
                max_extra * expand_t.clamp(0.0, 1.0)
            } else {
                0.0
            };
            let lw = compact_w + extra;
            let lx = left_anchor - lw;
            out.left = Some(WingRect { x: lx, y, w: lw, h, r });
            out.extra_w = extra;
            let tx0 = lx + lw - pad_x - 3.0 * btn_w;
            for (i, btn) in [WingBtn::Prev, WingBtn::PlayPause, WingBtn::Next].into_iter().enumerate() {
                out.buttons.push((btn, tx0 + i as f64 * btn_w, y, btn_w, h));
            }
        }

        // Right capsule: Quick actions [Show Desktop, Screenshot, Lock Screen], left edge at `right_anchor`
        let right_space = win_w - right_anchor - edge_pad;
        if right_space >= compact_w {
            let rx = right_anchor;
            out.right = Some(WingRect { x: rx, y, w: compact_w, h, r });
            for (i, btn) in [WingBtn::Desktop, WingBtn::Snip, WingBtn::Lock].into_iter().enumerate() {
                out.buttons.push((btn, rx + pad_x + i as f64 * btn_w, y, btn_w, h));
            }
        }

        out
    }

    pub fn hit(&self, mx: f64, my: f64) -> Option<WingBtn> {
        for &(btn, x, y, w, h) in &self.buttons {
            if mx >= x && mx < x + w && my >= y && my < y + h {
                return Some(btn);
            }
        }
        None
    }

    pub fn hit_capsule(&self, mx: f64, my: f64) -> Option<usize> {
        if self.left.is_some_and(|r| r.contains(mx, my)) {
            return Some(0);
        }
        if self.right.is_some_and(|r| r.contains(mx, my)) {
            return Some(1);
        }
        None
    }

    pub fn button_rect(&self, target: WingBtn) -> Option<(f64, f64, f64, f64)> {
        self.buttons
            .iter()
            .find(|(b, ..)| *b == target)
            .map(|&(_, x, y, w, h)| (x, y, w, h))
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.left.is_none() && self.right.is_none()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct CacheKey {
    pw: u32,
    ph: u32,
    dpi_milli: u32,
    media_hash: u64,
    hover: Option<WingBtn>,
    press: Option<WingBtn>,
    dark_ink: bool,
    extra_px: u32,
}

#[derive(Default)]
pub struct WingCache {
    left: Option<(CacheKey, Arc<Pixmap>)>,
    right: Option<(CacheKey, Arc<Pixmap>)>,
}

impl WingCache {
    pub fn clear(&mut self) {
        self.left = None;
        self.right = None;
    }

    pub fn left_pixmap(
        &mut self,
        rect: WingRect,
        extra_w: f64,
        dpi: f64,
        media: Option<&Media>,
        hover: Option<WingBtn>,
        press: Option<WingBtn>,
        dark_ink: bool,
    ) -> Option<Arc<Pixmap>> {
        let pw = (rect.w * dpi).round().max(1.0) as u32;
        let ph = (rect.h * dpi).round().max(1.0) as u32;
        let hover = hover.filter(|b| b.is_media());
        let press = press.filter(|b| b.is_media());
        let key = CacheKey {
            pw,
            ph,
            dpi_milli: (dpi * 1000.0).round() as u32,
            media_hash: media.map_or(0, Media::key_hash),
            hover,
            press,
            dark_ink,
            extra_px: (extra_w * dpi).round().max(0.0) as u32,
        };
        if let Some((k, pm)) = &self.left {
            if *k == key {
                return Some(pm.clone());
            }
        }
        let pm = Arc::new(render_left_fg(rect, extra_w, dpi as f32, media, hover, press, dark_ink)?);
        self.left = Some((key, pm.clone()));
        Some(pm)
    }

    pub fn right_pixmap(
        &mut self,
        rect: WingRect,
        dpi: f64,
        hover: Option<WingBtn>,
        press: Option<WingBtn>,
        dark_ink: bool,
    ) -> Option<Arc<Pixmap>> {
        let pw = (rect.w * dpi).round().max(1.0) as u32;
        let ph = (rect.h * dpi).round().max(1.0) as u32;
        let hover = hover.filter(|b| !b.is_media());
        let press = press.filter(|b| !b.is_media());
        let key = CacheKey {
            pw,
            ph,
            dpi_milli: (dpi * 1000.0).round() as u32,
            media_hash: 0,
            hover,
            press,
            dark_ink,
            extra_px: 0,
        };
        if let Some((k, pm)) = &self.right {
            if *k == key {
                return Some(pm.clone());
            }
        }
        let pm = Arc::new(render_right_fg(rect, dpi as f32, hover, press, dark_ink)?);
        self.right = Some((key, pm.clone()));
        Some(pm)
    }
}

/// Premultiplied BGRA helper (`tiny_skia::Color::from_rgba8(b, g, r, a)` in this BGRA codebase).
#[inline]
fn bgra(r: u8, g: u8, b: u8, a: u8) -> Color {
    Color::from_rgba8(b, g, r, a)
}

fn fill_rrect(pm: &mut PixmapMut, x: f32, y: f32, w: f32, h: f32, r: f32, c: Color, tf: Transform) {
    if let Some(path) = gfx::rrect(x, y, w, h, r) {
        let mut paint = Paint::default();
        paint.set_color(c);
        paint.anti_alias = true;
        pm.fill_path(&path, &paint, FillRule::Winding, tf, None);
    }
}

fn draw_hover_disc(pm: &mut PixmapMut, cx: f32, cy: f32, rad: f32, hot: bool, pressed: bool, dark_ink: bool, s: f32) {
    if !hot && !pressed {
        return;
    }
    let c = match (dark_ink, pressed) {
        (true, true) => bgra(15, 23, 42, 46),
        (true, false) => bgra(15, 23, 42, 24),
        (false, true) => bgra(255, 255, 255, 62),
        (false, false) => bgra(255, 255, 255, 34),
    };
    fill_rrect(pm, cx - rad, cy - rad, rad * 2.0, rad * 2.0, rad, c, Transform::from_scale(s, s));
}

fn render_left_fg(
    rect: WingRect,
    extra_w: f64,
    s: f32,
    media: Option<&Media>,
    hover: Option<WingBtn>,
    press: Option<WingBtn>,
    dark_ink: bool,
) -> Option<Pixmap> {
    let pw = (rect.w as f32 * s).round().max(1.0) as u32;
    let ph = (rect.h as f32 * s).round().max(1.0) as u32;
    let mut pm = Pixmap::new(pw, ph)?;
    let (w, h) = (rect.w as f32, rect.h as f32);
    let cy = h * 0.5;
    let (btn_w_f64, pad_x_f64) = wing_metrics(rect.h);
    let btn_w = btn_w_f64 as f32;
    let pad_x = pad_x_f64 as f32;
    let playing = media.is_some_and(|m| m.playing);

    // Optional expanded song info (album cover + title + artist) on the left side
    let extra = extra_w as f32;
    if extra >= 74.0 {
        if let Some(m) = media {
            let fade = ((extra - 74.0) / 28.0).clamp(0.0, 1.0);
            let art_sz = (h - 18.0).clamp(28.0, 40.0);
            let ay = (h - art_sz) * 0.5;
            let ax = ay.max(10.0);
            let art_r = (art_sz * 0.24).clamp(6.0, 10.0);

            if let Some(art) = &m.art {
                if let Some(mut mask) = Mask::new(pw, ph) {
                    if let Some(p) = gfx::rrect(ax * s, ay * s, art_sz * s, art_sz * s, art_r * s) {
                        mask.fill_path(&p, FillRule::Winding, true, Transform::identity());
                    }
                    let side = art.width().min(art.height()).max(1) as f32;
                    let sw = art_sz * art.width() as f32 / side;
                    let sh = art_sz * art.height() as f32 / side;
                    let dx = ax - (sw - art_sz) * 0.5;
                    let dy = ay - (sh - art_sz) * 0.5;
                    let tf = Transform::from_row(sw * s / art.width() as f32, 0.0, 0.0, sh * s / art.height() as f32, dx * s, dy * s);
                    let paint = PixmapPaint {
                        opacity: fade,
                        quality: FilterQuality::Bicubic,
                        ..Default::default()
                    };
                    pm.draw_pixmap(0, 0, (**art).as_ref(), &paint, tf, Some(&mask));
                }
            } else {
                fill_rrect(
                    &mut pm.as_mut(),
                    ax,
                    ay,
                    art_sz,
                    art_sz,
                    art_r,
                    bgra(48, 128, 245, (230.0 * fade) as u8),
                    Transform::from_scale(s, s),
                );
                let note_f = Font {
                    face: "Segoe Fluent Icons",
                    px: (16.0 * s).round() as i32,
                    weight: 400,
                };
                if let Some(g) = gfx::text_ex("\u{E8D6}", note_f, (255, 255, 255)) {
                    let gx = ((ax + art_sz * 0.5) * s - g.width() as f32 * 0.5).round() as i32;
                    let gy = ((ay + art_sz * 0.5) * s - g.height() as f32 * 0.5).round() as i32;
                    pm.draw_pixmap(gx, gy, g.as_ref(), &PixmapPaint { opacity: fade, ..Default::default() }, Transform::identity(), None);
                }
            }

            let tx = ax + art_sz + 8.0;
            let ctrl_left = w - pad_x - 3.0 * btn_w - 8.0;
            let max_tw = (ctrl_left - tx).max(0.0);
            if max_tw >= 24.0 {
                let (title_rgb, artist_rgb) = if dark_ink {
                    ((18, 24, 36), (52, 62, 78))
                } else {
                    ((252, 253, 255), (222, 232, 246))
                };
                draw_clipped_line(
                    &mut pm.as_mut(),
                    &m.title,
                    tx,
                    cy - 7.0,
                    max_tw,
                    12.5,
                    600,
                    title_rgb,
                    fade,
                    !dark_ink,
                    s,
                );
                if !m.artist.trim().is_empty() {
                    draw_clipped_line(
                        &mut pm.as_mut(),
                        &m.artist,
                        tx,
                        cy + 8.0,
                        max_tw,
                        10.5,
                        400,
                        artist_rgb,
                        fade * 0.88,
                        !dark_ink,
                        s,
                    );
                }
            }
        }
    }

    // Transport buttons anchored to right side of left capsule
    let tx0 = w - pad_x - 3.0 * btn_w;
    let disc_r = (btn_w * 0.44).min(h * 0.36);
    for (i, btn) in [WingBtn::Prev, WingBtn::PlayPause, WingBtn::Next].into_iter().enumerate() {
        let cx = tx0 + (i as f32 + 0.5) * btn_w;
        let hot = hover == Some(btn);
        let down = press == Some(btn);
        draw_hover_disc(&mut pm.as_mut(), cx, cy, disc_r, hot, down, dark_ink, s);
        let scale = if down { 0.88 } else if hot { 1.06 } else { 1.0 };
        draw_glyph(&mut pm.as_mut(), cx, cy, btn, playing, scale, dark_ink, s);
    }

    Some(pm)
}

fn render_right_fg(
    rect: WingRect,
    s: f32,
    hover: Option<WingBtn>,
    press: Option<WingBtn>,
    dark_ink: bool,
) -> Option<Pixmap> {
    let pw = (rect.w as f32 * s).round().max(1.0) as u32;
    let ph = (rect.h as f32 * s).round().max(1.0) as u32;
    let mut pm = Pixmap::new(pw, ph)?;
    let h = rect.h as f32;
    let cy = h * 0.5;
    let (btn_w_f64, pad_x_f64) = wing_metrics(rect.h);
    let btn_w = btn_w_f64 as f32;
    let pad_x = pad_x_f64 as f32;
    let disc_r = (btn_w * 0.44).min(h * 0.36);

    for (i, btn) in [WingBtn::Desktop, WingBtn::Snip, WingBtn::Lock].into_iter().enumerate() {
        let cx = pad_x + (i as f32 + 0.5) * btn_w;
        let hot = hover == Some(btn);
        let down = press == Some(btn);
        draw_hover_disc(&mut pm.as_mut(), cx, cy, disc_r, hot, down, dark_ink, s);
        let scale = if down { 0.88 } else if hot { 1.06 } else { 1.0 };
        draw_glyph(&mut pm.as_mut(), cx, cy, btn, false, scale, dark_ink, s);
    }

    Some(pm)
}

#[allow(clippy::too_many_arguments)]
fn draw_clipped_line(
    dst: &mut PixmapMut,
    text: &str,
    x: f32,
    cy: f32,
    max_w: f32,
    size_dip: f32,
    weight: i32,
    rgb: (u8, u8, u8),
    opacity: f32,
    shadow: bool,
    s: f32,
) {
    let font = Font {
        face: gfx::ui_face(),
        px: (size_dip * s).round().max(8.0) as i32,
        weight,
    };
    let max_px = (max_w * s).floor() as i32;
    let clipped = fit_ellipsis(text, font, max_px);
    if clipped.is_empty() {
        return;
    }
    if shadow {
        if let Some(sh) = gfx::text_ex(&clipped, font, (0, 0, 0)) {
            let sx = (x * s).round() as i32;
            let sy = (cy * s - sh.height() as f32 * 0.5 + 0.8 * s).round() as i32;
            dst.draw_pixmap(
                sx,
                sy,
                sh.as_ref(),
                &PixmapPaint { opacity: opacity * 0.42, ..Default::default() },
                Transform::identity(),
                None,
            );
        }
    }
    if let Some(img) = gfx::text_ex(&clipped, font, rgb) {
        let tx = (x * s).round() as i32;
        let ty = (cy * s - img.height() as f32 * 0.5).round() as i32;
        dst.draw_pixmap(
            tx,
            ty,
            img.as_ref(),
            &PixmapPaint { opacity, ..Default::default() },
            Transform::identity(),
            None,
        );
    }
}

fn fit_ellipsis(text: &str, font: Font, max_px: i32) -> String {
    let trimmed = text.trim();
    if trimmed.is_empty() || max_px <= 4 {
        return String::new();
    }
    if gfx::measure(trimmed, font).0 <= max_px {
        return trimmed.to_string();
    }
    let mut out = String::new();
    for ch in trimmed.chars() {
        let mut next = out.clone();
        next.push(ch);
        next.push('…');
        if gfx::measure(&next, font).0 > max_px {
            break;
        }
        out.push(ch);
    }
    if !out.is_empty() {
        out.push('…');
    }
    out
}

fn draw_glyph(pm: &mut PixmapMut, cx: f32, cy: f32, btn: WingBtn, playing: bool, scale: f32, dark_ink: bool, s: f32) {
    let g_scale = s * 0.86 * scale;
    let tf = Transform::from_scale(g_scale, g_scale).post_translate(cx * s, cy * s);
    // Subtle readability drop shadow on dark/photo glass so white glyphs stay crisp over bright streaks
    if !dark_ink {
        let sh_tf = Transform::from_scale(g_scale, g_scale).post_translate(cx * s, (cy + 0.85) * s);
        let mut sh_paint = Paint::default();
        sh_paint.set_color(bgra(0, 0, 0, 96));
        sh_paint.anti_alias = true;
        paint_glyph(pm, sh_tf, btn, playing, &sh_paint);
    }
    let mut ink = Paint::default();
    ink.set_color(if dark_ink {
        bgra(20, 26, 38, 236)
    } else {
        bgra(250, 252, 255, 246)
    });
    ink.anti_alias = true;
    paint_glyph(pm, tf, btn, playing, &ink);
}

fn paint_glyph(pm: &mut PixmapMut, tf: Transform, btn: WingBtn, playing: bool, ink: &Paint) {
    let rect = |pm: &mut PixmapMut, x: f32, y: f32, w: f32, h: f32, r: f32, stroke: bool| {
        if let Some(path) = gfx::rrect(x, y, w, h, r) {
            if stroke {
                pm.stroke_path(
                    &path,
                    ink,
                    &Stroke {
                        width: 1.75,
                        line_cap: LineCap::Round,
                        ..Default::default()
                    },
                    tf,
                    None,
                );
            } else {
                pm.fill_path(&path, ink, FillRule::Winding, tf, None);
            }
        }
    };
    match btn {
        WingBtn::Desktop => {
            rect(pm, -9.0, -7.0, 18.0, 12.0, 2.6, true);
            rect(pm, -6.0, -4.2, 5.2, 4.4, 1.1, false);
            rect(pm, 0.8, -2.0, 5.2, 4.4, 1.1, false);
            rect(pm, -4.6, 7.0, 9.2, 1.7, 0.85, false);
        }
        WingBtn::Snip => {
            for sx in [-1.0f32, 1.0] {
                for sy in [-1.0f32, 1.0] {
                    let x = sx * 8.6;
                    let y = sy * 7.6;
                    let mut path = PathBuilder::new();
                    path.move_to(x - 4.4 * sx, y);
                    path.quad_to(x, y, x, y - 4.4 * sy);
                    if let Some(p) = path.finish() {
                        pm.stroke_path(
                            &p,
                            ink,
                            &Stroke {
                                width: 2.0,
                                line_cap: LineCap::Round,
                                ..Default::default()
                            },
                            tf,
                            None,
                        );
                    }
                }
            }
            rect(pm, -2.6, -2.6, 5.2, 5.2, 2.6, true);
        }
        WingBtn::Lock => {
            let mut hook = PathBuilder::new();
            hook.move_to(-4.0, -1.0);
            hook.line_to(-4.0, -4.2);
            hook.cubic_to(-4.0, -9.8, 4.0, -9.8, 4.0, -4.2);
            hook.line_to(4.0, -1.0);
            if let Some(p) = hook.finish() {
                pm.stroke_path(
                    &p,
                    ink,
                    &Stroke {
                        width: 1.95,
                        line_cap: LineCap::Round,
                        ..Default::default()
                    },
                    tf,
                    None,
                );
            }
            rect(pm, -6.5, -1.4, 13.0, 10.0, 2.5, true);
            rect(pm, -1.1, 1.6, 2.2, 4.0, 1.1, false);
        }
        WingBtn::PlayPause if playing => {
            rect(pm, -5.8, -7.2, 4.1, 14.4, 1.4, false);
            rect(pm, 1.7, -7.2, 4.1, 14.4, 1.4, false);
        }
        WingBtn::PlayPause => {
            let mut p = PathBuilder::new();
            p.move_to(-5.4, -7.6);
            p.quad_to(-5.4, -9.2, -3.7, -8.2);
            p.line_to(7.5, -1.2);
            p.quad_to(9.2, 0.0, 7.5, 1.2);
            p.line_to(-3.7, 8.2);
            p.quad_to(-5.4, 9.2, -5.4, 7.6);
            p.close();
            if let Some(path) = p.finish() {
                pm.fill_path(&path, ink, FillRule::Winding, tf, None);
            }
        }
        WingBtn::Prev | WingBtn::Next => {
            let dir = if btn == WingBtn::Prev { -1.0f32 } else { 1.0 };
            let mut p = PathBuilder::new();
            p.move_to(-4.5 * dir, -5.8);
            p.quad_to(-4.5 * dir, -7.2, -2.9 * dir, -6.3);
            p.line_to(4.4 * dir, -1.1);
            p.quad_to(5.8 * dir, 0.0, 4.4 * dir, 1.1);
            p.line_to(-2.9 * dir, 6.3);
            p.quad_to(-4.5 * dir, 7.2, -4.5 * dir, 5.8);
            p.close();
            if let Some(path) = p.finish() {
                pm.fill_path(&path, ink, FillRule::Winding, tf.pre_translate(-4.3, 0.0), None);
                pm.fill_path(&path, ink, FillRule::Winding, tf.pre_translate(4.3, 0.0), None);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wing_layout_places_and_hits_both_capsules_with_clear_gaps() {
        let layout = WingLayout::compute(1707.0, 1552.0, 515.0, 22.5, 518.5, 20.0, 515.0, 63.0, 0.0);
        let left = layout.left.expect("left wing");
        let right = layout.right.expect("right wing");
        let gap_l = 518.5 - (left.x + left.w);
        let gap_r = right.x - (518.5 + 515.0);
        assert!((gap_l - gap_r).abs() < 0.01);
        assert!(gap_l >= 48.0 && gap_l <= 58.0, "expected generous adaptive gap, got {gap_l}");
        assert_eq!(layout.buttons.len(), 6);
        for &(btn, x, y, w, h) in &layout.buttons {
            assert_eq!(layout.hit(x + w * 0.5, y + h * 0.5), Some(btn));
        }
        // Wide gaps between wings and main dock must NOT hit any wing button or capsule
        assert_eq!(layout.hit(left.x + left.w + 20.0, 50.0), None);
        assert_eq!(layout.hit_capsule(left.x + left.w + 20.0, 50.0), None);
        assert_eq!(layout.hit_capsule(right.x - 20.0, 50.0), None);
    }

    #[test]
    fn wing_layout_stays_steady_on_magnify_and_hides_when_narrow() {
        let rest = WingLayout::compute(1707.0, 1552.0, 515.0, 22.5, 518.5, 20.0, 515.0, 63.0, 0.0);
        // Magnified main plate expands +/-22.5 DIP: wings must stay rock-steady (zero jitter)
        let mag = WingLayout::compute(1707.0, 1552.0, 515.0, 22.5, 496.0, 20.0, 560.0, 63.0, 0.0);
        assert!((rest.left.unwrap().x - mag.left.unwrap().x).abs() < 0.01);
        assert!((rest.right.unwrap().x - mag.right.unwrap().x).abs() < 0.01);

        let expanded = WingLayout::compute(1707.0, 1552.0, 515.0, 22.5, 518.5, 20.0, 515.0, 63.0, 1.0);
        assert!(expanded.left.unwrap().w > rest.left.unwrap().w + 140.0);
        let r_exp = expanded.left.unwrap().x + expanded.left.unwrap().w;
        let r_cmp = rest.left.unwrap().x + rest.left.unwrap().w;
        assert!((r_exp - r_cmp).abs() < 0.01);

        // Narrow screen hides wings cleanly instead of clipping
        let narrow = WingLayout::compute(640.0, 640.0, 560.0, 20.0, 40.0, 20.0, 560.0, 56.0, 1.0);
        assert!(narrow.is_empty());
    }

    #[test]
    fn wing_foreground_renders_nonempty_for_light_and_dark_ink() {
        let layout = WingLayout::compute(1707.0, 1552.0, 515.0, 22.5, 518.5, 20.0, 515.0, 63.0, 0.0);
        let mut cache = WingCache::default();
        for dark in [false, true] {
            let l = cache
                .left_pixmap(layout.left.unwrap(), 0.0, 1.5, None, Some(WingBtn::PlayPause), None, dark)
                .unwrap();
            let r = cache
                .right_pixmap(layout.right.unwrap(), 1.5, Some(WingBtn::Lock), None, dark)
                .unwrap();
            assert!(l.data().chunks_exact(4).any(|p| p[3] > 180));
            assert!(r.data().chunks_exact(4).any(|p| p[3] > 180));
        }
    }
}
