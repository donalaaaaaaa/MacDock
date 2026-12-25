//! Unified Direct3D 11 + DirectComposition GPU UI Engine for MacDock.
//!
//! Provides a shared 3-pass GPU pipeline for all transient & persistent UI surfaces
//! (MenuBar, Menu, ControlCenter, Launchpad/Apps, Spotlight, Notifications, Clipboard,
//! SysMon, Tray, Settings, OSD, Alert, Snip, Picker, Switcher):
//!   Pass 0: Dual-pass separable Gaussian blur on backdrop textures in VRAM (`ps_blur_x`, `ps_blur_y`).
//!   Pass 1: Analytical Clear Liquid Glass / Frosted Panel / Solid Bar / Snip Dim (`vs_plate`, `ps_plate`)
//!           with GPU reveal zoom + opacity around anchor, drop shadow, bevel refraction, Fresnel rim,
//!           and nested `clip_rect` + `clip_fade`.
//!   Pass 2: Batched 2D UI primitives (`RRect`, `Circle`, `Line`, `GradientRRect`, `GlassLight`,
//!           `TexturedQuad`, `RoundedImageQuad`, `SnipQuad`) with nested offset & clip-fade stacks
//!           and an LRU-bounded (`MAX_UI_TEX = 384`) hardware-mipmapped texture cache.

use std::cell::RefCell;
use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::mem::size_of;
use std::ptr::null_mut;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Instant;

use tiny_skia::{IntSize, Pixmap};
use windows::core::{s, Interface, PCWSTR};
#[cfg(not(gpu_ui_embedded))]
use windows::core::PCSTR;
use windows::Win32::Foundation::{GENERIC_WRITE, HWND};
#[cfg(not(gpu_ui_embedded))]
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::{D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST, D3D_FEATURE_LEVEL_11_0};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::DirectComposition::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Imaging::*;
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED};

const FMT: DXGI_FORMAT = DXGI_FORMAT_B8G8R8A8_UNORM;
pub const MAX_UI_TEX: usize = 384;
const INITIAL_VBUF_QUADS: usize = 256;

#[cfg(not(gpu_ui_embedded))]
const SHADER: &str = include_str!("gpu_ui.hlsl");

#[cfg(not(gpu_ui_embedded))]
fn compile(entry: PCSTR, target: PCSTR) -> windows::core::Result<Vec<u8>> {
    unsafe {
        let mut code = None;
        let mut err = None;
        D3DCompile(
            SHADER.as_ptr().cast(),
            SHADER.len(),
            None,
            None,
            None,
            entry,
            target,
            0,
            0,
            &mut code,
            Some(&mut err),
        )?;
        let b = code.unwrap();
        Ok(std::slice::from_raw_parts(b.GetBufferPointer().cast::<u8>(), b.GetBufferSize()).to_vec())
    }
}

// ------------------------------------------------------------------ Global Surface Telemetry

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SurfaceTelemetry {
    pub name: String,
    pub backend: &'static str,
    pub frames_presented: u64,
    pub last_cpu_us: u64,
    pub size_px: (u32, u32),
    pub cached_textures: usize,
}

static TELEMETRY: LazyLock<Mutex<HashMap<String, SurfaceTelemetry>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

pub fn record_telemetry(name: &str, cpu_us: u64, size_px: (u32, u32), cached_textures: usize) {
    let mut map = TELEMETRY.lock().unwrap_or_else(|e| e.into_inner());
    let entry = map.entry(name.to_string()).or_insert_with(|| SurfaceTelemetry {
        name: name.to_string(),
        backend: "d3d11_dcomp",
        frames_presented: 0,
        last_cpu_us: 0,
        size_px,
        cached_textures,
    });
    entry.backend = "d3d11_dcomp";
    entry.frames_presented = entry.frames_presented.saturating_add(1);
    entry.last_cpu_us = cpu_us;
    entry.size_px = size_px;
    entry.cached_textures = cached_textures;
}

pub fn snapshot_telemetry() -> Vec<SurfaceTelemetry> {
    let map = TELEMETRY.lock().unwrap_or_else(|e| e.into_inner());
    let mut out: Vec<_> = map.values().cloned().collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

pub fn reset_telemetry() {
    let mut map = TELEMETRY.lock().unwrap_or_else(|e| e.into_inner());
    map.clear();
}

// ------------------------------------------------------------------ Color & Cache Key Helpers

#[inline]
pub fn rgba8_f32(c: (u8, u8, u8, u8)) -> [f32; 4] {
    [
        c.0 as f32 / 255.0,
        c.1 as f32 / 255.0,
        c.2 as f32 / 255.0,
        c.3 as f32 / 255.0,
    ]
}

#[inline]
pub fn premul_pixmap_key(pm: &Pixmap, tag: u64) -> u64 {
    let d = pm.data();
    let mut h = std::collections::hash_map::DefaultHasher::new();
    // Content-addressed hash (never raw pointer address) so reallocated identical pixmaps never leak orphan textures.
    pm.width().hash(&mut h);
    pm.height().hash(&mut h);
    tag.hash(&mut h);
    let step = (d.len() / 4 / 32).max(1) * 4;
    for i in (0..d.len().saturating_sub(3)).step_by(step) {
        u32::from_le_bytes([d[i], d[i + 1], d[i + 2], d[i + 3]]).hash(&mut h);
    }
    if d.len() >= 4 {
        let last = d.len() - 4;
        u32::from_le_bytes([d[last], d[last + 1], d[last + 2], d[last + 3]]).hash(&mut h);
    }
    h.finish()
}

#[inline]
pub fn text_tex_key(text: &str, face: &str, px: i32, weight: i32, rgb: (u8, u8, u8)) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut h);
    face.hash(&mut h);
    px.hash(&mut h);
    weight.hash(&mut h);
    rgb.hash(&mut h);
    h.finish()
}

// ------------------------------------------------------------------ Uniforms, Specs & Draw List

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlateStyle {
    ClearLight = 0,
    ClearDark = 1,
    FrostedPanel = 2,
    SolidBar = 3,
}

#[derive(Clone, Copy, Debug)]
pub struct PlateSpec {
    pub rect: [f32; 4],
    pub radius: f32,
    pub dpi: f32,
    pub style: PlateStyle,
    pub tint_rgba: [f32; 4],
    pub solid_mix: f32,
    pub lens_pos: [f32; 2],
    pub lens_radius: f32,
    pub lens_alpha: f32,
    pub lens_color: [f32; 4],
    pub bevel_band: f32,
    pub shadow_alpha: f32,
    pub shadow_radius: f32,
    pub shadow_drop: f32,
    pub rim_alpha: f32,
    pub alpha: f32,
    pub clip_rect: [f32; 4],
    pub clip_fade: [f32; 4],
    pub snip_rect: [f32; 4],
}

impl Default for PlateSpec {
    fn default() -> Self {
        Self {
            rect: [0.0, 0.0, 0.0, 0.0],
            radius: 22.0,
            dpi: 1.0,
            style: PlateStyle::ClearDark,
            tint_rgba: [0.0, 0.0, 0.0, 0.0],
            solid_mix: 0.0,
            lens_pos: [0.0, 0.0],
            lens_radius: 90.0,
            lens_alpha: 0.0,
            lens_color: [0.9, 0.95, 1.0, 0.5],
            bevel_band: 10.0,
            shadow_alpha: 0.35,
            shadow_radius: 10.0,
            shadow_drop: 4.0,
            rim_alpha: 1.0,
            alpha: 1.0,
            clip_rect: [-1.0e6, -1.0e6, 2.0e6, 2.0e6],
            clip_fade: [0.0; 4],
            snip_rect: [0.0; 4],
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct FrameOpts {
    pub anchor: [f32; 2],
    pub scale: f32,
    pub opacity: f32,
    pub bd_xform: [f32; 4],
    pub snip_rect: [f32; 4],
    pub clear_color: [f32; 4],
}

impl Default for FrameOpts {
    fn default() -> Self {
        Self {
            anchor: [0.0, 0.0],
            scale: 1.0,
            opacity: 1.0,
            bd_xform: [0.0, 0.0, 0.0, 0.0],
            snip_rect: [0.0, 0.0, 0.0, 0.0],
            clear_color: [0.0, 0.0, 0.0, 0.0],
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct BlurCB {
    texel_size: [f32; 2],
    blur_dir: [f32; 2],
    sigma: f32,
    clamp_edge: f32,
    pad: [f32; 2],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct PlateCB {
    win_size: [f32; 2],
    plate_pos: [f32; 2],
    plate_size: [f32; 2],
    plate_radius: f32,
    dpi: f32,
    tint_rgba: [f32; 4],
    lens_pos: [f32; 2],
    lens_radius: f32,
    lens_alpha: f32,
    bd_xform: [f32; 4],
    anchor: [f32; 2],
    scale: f32,
    opacity: f32,
    style: f32,
    has_backdrop: f32,
    solid_mix: f32,
    bevel_band: f32,
    shadow_alpha: f32,
    shadow_radius: f32,
    shadow_drop: f32,
    rim_alpha: f32,
    clip_rect: [f32; 4],
    clip_fade: [f32; 4],
    snip_rect: [f32; 4],
    lens_color: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct UiCB {
    win_size: [f32; 2],
    anchor: [f32; 2],
    scale: f32,
    opacity: f32,
    pad: [f32; 2],
    snip_rect: [f32; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct UiVertex {
    pub pos: [f32; 2],
    pub uv: [f32; 2],
    pub color: [f32; 4],
    pub color2: [f32; 4],
    pub params: [f32; 4],
    pub extra: [f32; 4],
    pub clip_rect: [f32; 4],
    pub clip_fade: [f32; 4],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DrawCmd {
    Plate { index: usize },
    Solid { start: u32, count: u32 },
    Textured { key: u64, start: u32, count: u32 },
    ClearType { key: u64, start: u32, count: u32 },
}

#[derive(Clone, Copy, Debug)]
struct ClipEntry {
    rect: [f32; 4],
    fade: [f32; 4],
}

const UNCLIPPED: ClipEntry = ClipEntry {
    rect: [-1.0e6, -1.0e6, 2.0e6, 2.0e6],
    fade: [0.0; 4],
};

/// Reusable per-frame GPU command list (zero per-frame heap allocations after warmup).
pub struct GpuDrawList {
    plates: Vec<PlateSpec>,
    verts: Vec<UiVertex>,
    cmds: Vec<DrawCmd>,
    clip_stack: Vec<ClipEntry>,
    offset_stack: Vec<[f32; 2]>,
}

impl Default for GpuDrawList {
    fn default() -> Self {
        Self::new()
    }
}

impl GpuDrawList {
    pub fn new() -> Self {
        Self {
            plates: Vec::with_capacity(16),
            verts: Vec::with_capacity(1024),
            cmds: Vec::with_capacity(64),
            clip_stack: Vec::with_capacity(8),
            offset_stack: Vec::with_capacity(8),
        }
    }

    pub fn clear(&mut self) {
        self.plates.clear();
        self.verts.clear();
        self.cmds.clear();
        self.clip_stack.clear();
        self.offset_stack.clear();
    }

    #[cfg(test)]
    pub fn vertex_count(&self) -> usize {
        self.verts.len()
    }

    #[cfg(test)]
    pub fn batch_count(&self) -> usize {
        self.cmds.len()
    }

    #[cfg(test)]
    pub fn plate_count(&self) -> usize {
        self.plates.len()
    }

    #[inline]
    pub fn offset(&self) -> [f32; 2] {
        self.offset_stack.last().copied().unwrap_or([0.0, 0.0])
    }

    #[inline]
    pub fn clip(&self) -> ([f32; 4], [f32; 4]) {
        let c = self.clip_stack.last().copied().unwrap_or(UNCLIPPED);
        (c.rect, c.fade)
    }

    pub fn push_offset(&mut self, dx: f32, dy: f32) {
        let cur = self.offset();
        self.offset_stack.push([cur[0] + dx, cur[1] + dy]);
    }

    pub fn pop_offset(&mut self) {
        self.offset_stack.pop();
    }

    /// Push a clip rectangle `[x, y, w, h]` in current local coordinates with edge fades
    /// `[top, bottom, left, right]` (in device px), intersecting with any enclosing clip.
    pub fn push_clip_fade(&mut self, rect: [f32; 4], fade_tblr: [f32; 4]) {
        let ox = self.offset();
        let x0 = rect[0] + ox[0];
        let y0 = rect[1] + ox[1];
        let x1 = x0 + rect[2].max(0.0);
        let y1 = y0 + rect[3].max(0.0);

        let parent = self.clip_stack.last().copied().unwrap_or(UNCLIPPED);
        let il = x0.max(parent.rect[0]);
        let it = y0.max(parent.rect[1]);
        let ir = x1.min(parent.rect[2]).max(il);
        let ib = y1.min(parent.rect[3]).max(it);

        let parent_rem_t = (parent.rect[1] + parent.fade[0] - it).max(0.0);
        let parent_rem_b = (ib - (parent.rect[3] - parent.fade[1])).max(0.0);
        let parent_rem_l = (parent.rect[0] + parent.fade[2] - il).max(0.0);
        let parent_rem_r = (ir - (parent.rect[2] - parent.fade[3])).max(0.0);

        let ft = fade_tblr[0].max(0.0).max(parent_rem_t);
        let fb = fade_tblr[1].max(0.0).max(parent_rem_b);
        let fl = fade_tblr[2].max(0.0).max(parent_rem_l);
        let fr = fade_tblr[3].max(0.0).max(parent_rem_r);

        self.clip_stack.push(ClipEntry {
            rect: [il, it, ir, ib],
            fade: [ft, fb, fl, fr],
        });
    }

    pub fn pop_clip_fade(&mut self) {
        self.clip_stack.pop();
    }

    pub fn push_plate(&mut self, mut plate: PlateSpec) {
        let [ox, oy] = self.offset();
        let (clip_rect, clip_fade) = self.clip();
        plate.rect[0] += ox;
        plate.rect[1] += oy;
        plate.lens_pos[0] += ox;
        plate.lens_pos[1] += oy;
        if plate.snip_rect[2] > plate.snip_rect[0] && plate.snip_rect[3] > plate.snip_rect[1] {
            plate.snip_rect[0] += ox;
            plate.snip_rect[1] += oy;
            plate.snip_rect[2] += ox;
            plate.snip_rect[3] += oy;
        }
        plate.clip_rect = clip_rect;
        plate.clip_fade = clip_fade;
        let index = self.plates.len();
        self.plates.push(plate);
        self.cmds.push(DrawCmd::Plate { index });
    }

    fn push_quad_raw(
        &mut self,
        pos: [[f32; 2]; 4],
        uvs: [[f32; 2]; 4],
        color: [f32; 4],
        color2: [f32; 4],
        params: [f32; 4],
        extra_per_v: [[f32; 4]; 4],
        tex_key: Option<u64>,
    ) {
        let (clip_rect, clip_fade) = self.clip();
        // Fast reject completely clipped quads
        let min_x = pos[0][0].min(pos[1][0]).min(pos[2][0]).min(pos[3][0]);
        let max_x = pos[0][0].max(pos[1][0]).max(pos[2][0]).max(pos[3][0]);
        let min_y = pos[0][1].min(pos[1][1]).min(pos[2][1]).min(pos[3][1]);
        let max_y = pos[0][1].max(pos[1][1]).max(pos[2][1]).max(pos[3][1]);
        if max_x <= clip_rect[0] || min_x >= clip_rect[2] || max_y <= clip_rect[1] || min_y >= clip_rect[3] {
            return;
        }

        let start = self.verts.len() as u32;
        let idx = [0usize, 1, 2, 0, 2, 3];
        for i in idx {
            self.verts.push(UiVertex {
                pos: pos[i],
                uv: uvs[i],
                color,
                color2,
                params,
                extra: extra_per_v[i],
                clip_rect,
                clip_fade,
            });
        }
        match (self.cmds.last_mut(), tex_key) {
            (Some(DrawCmd::Solid { count, .. }), None) => *count += 6,
            (Some(DrawCmd::Textured { key, count, .. }), Some(k)) if *key == k => *count += 6,
            (_, None) => self.cmds.push(DrawCmd::Solid { start, count: 6 }),
            (_, Some(k)) => self.cmds.push(DrawCmd::Textured { key: k, start, count: 6 }),
        }
    }

    pub fn push_rrect(&mut self, x: f32, y: f32, w: f32, h: f32, radius: f32, rgba: [f32; 4]) {
        if w <= 0.1 || h <= 0.1 || rgba[3] <= 0.001 {
            return;
        }
        self.push_rrect_outlined(x, y, w, h, radius, rgba, 0.0, [0.0; 4]);
    }

    #[allow(clippy::too_many_arguments)]
    pub fn push_rrect_outlined(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        radius: f32,
        fill_rgba: [f32; 4],
        border_px: f32,
        border_rgba: [f32; 4],
    ) {
        if w <= 0.1 || h <= 0.1 || (fill_rgba[3] <= 0.001 && (border_px <= 0.001 || border_rgba[3] <= 0.001)) {
            return;
        }
        let [ox, oy] = self.offset();
        let (x, y) = (x + ox, y + oy);
        let pad = 1.0;
        let pw = w + pad * 2.0;
        let ph = h + pad * 2.0;
        let corners = [
            [x - pad, y - pad],
            [x + w + pad, y - pad],
            [x + w + pad, y + h + pad],
            [x - pad, y + h + pad],
        ];
        // Map UVs so 0..1 aligns with exact inner rect (x..x+w, y..y+h) inside the 1px AA margin
        let u0 = -pad / w;
        let v0 = -pad / h;
        let u1 = 1.0 + pad / w;
        let v1 = 1.0 + pad / h;
        let _ = (pw, ph);
        let uvs = [[u0, v0], [u1, v0], [u1, v1], [u0, v1]];
        self.push_quad_raw(
            corners,
            uvs,
            fill_rgba,
            border_rgba,
            [w, h, radius, border_px],
            [[0.0; 4]; 4],
            None,
        );
    }

    pub fn push_outline(&mut self, x: f32, y: f32, w: f32, h: f32, radius: f32, border_px: f32, border_rgba: [f32; 4]) {
        self.push_rrect_outlined(x, y, w, h, radius, [0.0; 4], border_px, border_rgba);
    }

    pub fn push_circle(&mut self, cx: f32, cy: f32, r: f32, rgba: [f32; 4]) {
        if r <= 0.1 || rgba[3] <= 0.001 {
            return;
        }
        self.push_rrect(cx - r, cy - r, r * 2.0, r * 2.0, r, rgba);
    }

    pub fn push_line(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, width: f32, rgba: [f32; 4]) {
        if width <= 0.1 || rgba[3] <= 0.001 {
            return;
        }
        let [ox, oy] = self.offset();
        let (ax, ay, bx, by) = (x0 + ox, y0 + oy, x1 + ox, y1 + oy);
        let mx = (ax + bx) * 0.5;
        let my = (ay + by) * 0.5;
        let hdx = (bx - ax) * 0.5;
        let hdy = (by - ay) * 0.5;
        let hw = width * 0.5;
        let pad = hw + 1.5;
        let min_x = ax.min(bx) - pad;
        let max_x = ax.max(bx) + pad;
        let min_y = ay.min(by) - pad;
        let max_y = ay.max(by) + pad;
        let corners = [[min_x, min_y], [max_x, min_y], [max_x, max_y], [min_x, max_y]];
        let uvs = [
            [min_x - mx, min_y - my],
            [max_x - mx, min_y - my],
            [max_x - mx, max_y - my],
            [min_x - mx, max_y - my],
        ];
        self.push_quad_raw(
            corners,
            uvs,
            rgba,
            [0.0; 4],
            [hdx, hdy, hw, 0.0],
            [[1.0, 0.0, 0.0, 0.0]; 4],
            None,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub fn push_gradient_rrect(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        radius: f32,
        start_xy: [f32; 2],
        end_xy: [f32; 2],
        c0: [f32; 4],
        c1: [f32; 4],
    ) {
        if w <= 0.1 || h <= 0.1 || (c0[3] <= 0.001 && c1[3] <= 0.001) {
            return;
        }
        let [ox, oy] = self.offset();
        let (x, y) = (x + ox, y + oy);
        let sx = start_xy[0] + ox;
        let sy = start_xy[1] + oy;
        let gdx = (end_xy[0] + ox) - sx;
        let gdy = (end_xy[1] + oy) - sy;
        let denom = (gdx * gdx + gdy * gdy).max(1e-6);

        let pad = 1.0;
        let corners = [
            [x - pad, y - pad],
            [x + w + pad, y - pad],
            [x + w + pad, y + h + pad],
            [x - pad, y + h + pad],
        ];
        let u0 = -pad / w;
        let v0 = -pad / h;
        let u1 = 1.0 + pad / w;
        let v1 = 1.0 + pad / h;
        let uvs = [[u0, v0], [u1, v0], [u1, v1], [u0, v1]];
        let grad_t = |p: [f32; 2]| ((p[0] - sx) * gdx + (p[1] - sy) * gdy) / denom;
        let extra = [
            [2.0, grad_t(corners[0]), 0.0, 0.0],
            [2.0, grad_t(corners[1]), 0.0, 0.0],
            [2.0, grad_t(corners[2]), 0.0, 0.0],
            [2.0, grad_t(corners[3]), 0.0, 0.0],
        ];
        self.push_quad_raw(corners, uvs, c0, c1, [w, h, radius, 0.0], extra, None);
    }

    #[allow(clippy::too_many_arguments)]
    pub fn push_glass_light(
        &mut self,
        rect: [f32; 4],
        radius: f32,
        center: [f32; 2],
        light_radius: f32,
        fill_rgba: [f32; 4],
        rim_rgba: [f32; 4],
        rim_px: f32,
    ) {
        let [x, y, w, h] = rect;
        if w <= 0.1 || h <= 0.1 || light_radius <= 0.5 {
            return;
        }
        let [ox, oy] = self.offset();
        let (x, y) = (x + ox, y + oy);
        let (cx, cy) = (center[0] + ox, center[1] + oy);
        if cx < x - light_radius || cx > x + w + light_radius || cy < y - light_radius || cy > y + h + light_radius {
            return;
        }
        let pad = 1.0;
        let corners = [
            [x - pad, y - pad],
            [x + w + pad, y - pad],
            [x + w + pad, y + h + pad],
            [x - pad, y + h + pad],
        ];
        let u0 = -pad / w;
        let v0 = -pad / h;
        let u1 = 1.0 + pad / w;
        let v1 = 1.0 + pad / h;
        let uvs = [[u0, v0], [u1, v0], [u1, v1], [u0, v1]];
        let local_lx = cx - (x + w * 0.5);
        let local_ly = cy - (y + h * 0.5);
        self.push_quad_raw(
            corners,
            uvs,
            fill_rgba,
            rim_rgba,
            [w, h, radius, rim_px],
            [[3.0, local_lx, local_ly, light_radius]; 4],
            None,
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub fn push_textured_quad(&mut self, key: u64, x: f32, y: f32, w: f32, h: f32, tint_rgba: [f32; 4], dim: f32) {
        let uvs = [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]];
        self.push_textured_quad_uv(key, x, y, w, h, uvs, tint_rgba, dim);
    }

    /// Push a 1:1 point-sampled premultiplied texture (pixel-aligned icons, vector marks, battery/Wi-Fi).
    pub fn push_crisp_quad(&mut self, key: u64, x: f32, y: f32, w: f32, h: f32, tint_rgba: [f32; 4]) {
        if w <= 0.1 || h <= 0.1 || tint_rgba[3] <= 0.001 {
            return;
        }
        let [ox, oy] = self.offset();
        let (x, y) = (x + ox, y + oy);
        let corners = [[x, y], [x + w, y], [x + w, y + h], [x, y + h]];
        let uvs = [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]];
        self.push_quad_raw(corners, uvs, tint_rgba, [0.0; 4], [w, h, 0.0, 0.0], [[8.0, 0.0, 0.0, 0.0]; 4], Some(key));
    }

    /// Push DirectWrite gamma-corrected grayscale text or crisp icon glyph (uses `smp_point` when 1:1).
    pub fn push_dwrite_gray_text(&mut self, key: u64, x: f32, y: f32, w: f32, h: f32, color_rgba: [f32; 4]) {
        if w <= 0.1 || h <= 0.1 || color_rgba[3] <= 0.001 {
            return;
        }
        let [ox, oy] = self.offset();
        let (x, y) = (x + ox, y + oy);
        let corners = [[x, y], [x + w, y], [x + w, y + h], [x, y + h]];
        let uvs = [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]];
        self.push_quad_raw(corners, uvs, color_rgba, [0.0; 4], [w, h, 0.0, 0.0], [[7.0, 0.0, 0.0, 0.0]; 4], Some(key));
    }

    /// Push DirectWrite ClearType RGB subpixel text (uses D3D11 Dual-Source Color Blending + `smp_point` when 1:1).
    /// Automatically falls back to DirectWrite grayscale Mode 7 inside translucent/clip-faded regions so
    /// premultiplied alpha invariance holds without subpixel color bleed.
    pub fn push_cleartype_text(&mut self, key: u64, x: f32, y: f32, w: f32, h: f32, color_rgba: [f32; 4]) {
        if w <= 0.1 || h <= 0.1 || color_rgba[3] <= 0.001 {
            return;
        }
        let (clip_rect, clip_fade) = self.clip();
        if color_rgba[3] < 0.999 || clip_fade.iter().any(|&f| f > 0.001) {
            self.push_dwrite_gray_text(key, x, y, w, h, color_rgba);
            return;
        }
        let [ox, oy] = self.offset();
        let (x, y) = (x + ox, y + oy);
        if x + w <= clip_rect[0] || x >= clip_rect[2] || y + h <= clip_rect[1] || y >= clip_rect[3] {
            return;
        }
        let corners = [[x, y], [x + w, y], [x + w, y + h], [x, y + h]];
        let uvs = [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]];
        let start = self.verts.len() as u32;
        for idx in [0usize, 1, 2, 0, 2, 3] {
            self.verts.push(UiVertex {
                pos: corners[idx],
                uv: uvs[idx],
                color: color_rgba,
                color2: [0.0; 4],
                params: [w, h, 0.0, 0.0],
                extra: [7.0, 0.0, 0.0, 0.0],
                clip_rect,
                clip_fade,
            });
        }
        match self.cmds.last_mut() {
            Some(DrawCmd::ClearType { key: k, count, .. }) if *k == key => *count += 6,
            _ => self.cmds.push(DrawCmd::ClearType { key, start, count: 6 }),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn push_textured_quad_uv(
        &mut self,
        key: u64,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        uvs: [[f32; 2]; 4],
        tint_rgba: [f32; 4],
        dim: f32,
    ) {
        if w <= 0.1 || h <= 0.1 || tint_rgba[3] <= 0.001 {
            return;
        }
        let [ox, oy] = self.offset();
        let (x, y) = (x + ox, y + oy);
        let corners = [[x, y], [x + w, y], [x + w, y + h], [x, y + h]];
        self.push_quad_raw(
            corners,
            uvs,
            tint_rgba,
            [0.0; 4],
            [w, h, 0.0, 0.0],
            [[4.0, dim.clamp(0.0, 1.0), 0.0, 0.0]; 4],
            Some(key),
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub fn push_rounded_image_quad(
        &mut self,
        key: u64,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        clip_rect: [f32; 4],
        clip_r: f32,
        opacity: f32,
    ) {
        if w <= 0.1 || h <= 0.1 || clip_rect[2] <= 0.1 || clip_rect[3] <= 0.1 || opacity <= 0.001 {
            return;
        }
        let [ox, oy] = self.offset();
        let (x, y) = (x + ox, y + oy);
        let (cx, cy, cw, ch) = (clip_rect[0] + ox, clip_rect[1] + oy, clip_rect[2], clip_rect[3]);
        let l = x.max(cx);
        let t = y.max(cy);
        let r = (x + w).min(cx + cw);
        let b = (y + h).min(cy + ch);
        if r <= l || b <= t {
            return;
        }
        let corners = [[l, t], [r, t], [r, b], [l, b]];
        let uvs = [
            [(l - x) / w, (t - y) / h],
            [(r - x) / w, (t - y) / h],
            [(r - x) / w, (b - y) / h],
            [(l - x) / w, (b - y) / h],
        ];
        let mid_x = cx + cw * 0.5;
        let mid_y = cy + ch * 0.5;
        let extra = [
            [5.0, l - mid_x, t - mid_y, 0.0],
            [5.0, r - mid_x, t - mid_y, 0.0],
            [5.0, r - mid_x, b - mid_y, 0.0],
            [5.0, l - mid_x, b - mid_y, 0.0],
        ];
        self.push_quad_raw(
            corners,
            uvs,
            [1.0, 1.0, 1.0, opacity],
            [0.0; 4],
            [cw, ch, clip_r, 0.0],
            extra,
            Some(key),
        );
    }

    pub fn push_snip_quad(&mut self, key: u64, x: f32, y: f32, w: f32, h: f32, dim_factor: f32) {
        if w <= 0.1 || h <= 0.1 {
            return;
        }
        let [ox, oy] = self.offset();
        let (x, y) = (x + ox, y + oy);
        let corners = [[x, y], [x + w, y], [x + w, y + h], [x, y + h]];
        let uvs = [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]];
        self.push_quad_raw(
            corners,
            uvs,
            [1.0; 4],
            [0.0; 4],
            [w, h, 0.0, 0.0],
            [[6.0, dim_factor.clamp(0.0, 1.0), 0.0, 0.0]; 4],
            Some(key),
        );
    }
}

// ------------------------------------------------------------------ Bounded LRU Texture Cache

pub struct CachedTex {
    srv: ID3D11ShaderResourceView,
    tex: ID3D11Texture2D,
    pub w: u32,
    pub h: u32,
    pub mipmap: bool,
    pinned_frame: u64,
    prev: Option<u64>,
    next: Option<u64>,
}

/// Bounded O(1) doubly-linked LRU GPU texture cache (`MAX_UI_TEX = 384`) with same-frame pinning so
/// textures already enqueued in the current frame are never evicted before `execute_draw`.
pub struct TexCache {
    map: HashMap<u64, CachedTex>,
    head: Option<u64>, // most recently used
    tail: Option<u64>, // least recently used
    frame_id: u64,
    cap: usize,
}

impl Default for TexCache {
    fn default() -> Self {
        Self::new(MAX_UI_TEX)
    }
}

impl TexCache {
    pub fn new(cap: usize) -> Self {
        Self {
            map: HashMap::with_capacity(64),
            head: None,
            tail: None,
            frame_id: 1,
            cap: cap.max(1),
        }
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn clear(&mut self) {
        self.map.clear();
        self.head = None;
        self.tail = None;
    }

    pub fn contains(&self, key: u64) -> bool {
        self.map.contains_key(&key)
    }

    fn detach(&mut self, key: u64) {
        let (prev, next) = match self.map.get_mut(&key) {
            Some(node) => (node.prev.take(), node.next.take()),
            None => return,
        };
        if let Some(p) = prev {
            if let Some(pn) = self.map.get_mut(&p) {
                pn.next = next;
            }
        } else {
            self.head = next;
        }
        if let Some(n) = next {
            if let Some(nn) = self.map.get_mut(&n) {
                nn.prev = prev;
            }
        } else {
            self.tail = prev;
        }
    }

    fn push_front(&mut self, key: u64) {
        let old_head = self.head;
        if let Some(node) = self.map.get_mut(&key) {
            node.prev = None;
            node.next = old_head;
        } else {
            return;
        }
        if let Some(h) = old_head {
            if let Some(hn) = self.map.get_mut(&h) {
                hn.prev = Some(key);
            }
        } else {
            self.tail = Some(key);
        }
        self.head = Some(key);
    }

    fn touch_mru(&mut self, key: u64) {
        if self.head != Some(key) {
            self.detach(key);
            self.push_front(key);
        }
    }

    /// Evict oldest entries from `tail` in O(1) per entry down to `keep_max`,
    /// optionally skipping textures pinned to the active frame.
    fn trim_inner(&mut self, keep_max: usize, respect_pin: bool) {
        let mut cursor = self.tail;
        while self.map.len() > keep_max {
            let Some(k) = cursor else { break };
            let (prev, pinned) = match self.map.get(&k) {
                Some(e) => (e.prev, e.pinned_frame == self.frame_id),
                None => break,
            };
            cursor = prev;
            if respect_pin && pinned {
                continue;
            }
            self.detach(k);
            self.map.remove(&k);
        }
    }

    pub fn trim(&mut self, keep_max: usize) {
        self.trim_inner(keep_max, false);
    }

    /// Advance the frame pin epoch after rendering completes and reclaim any single-frame overflow.
    pub fn end_frame(&mut self) {
        self.frame_id = self.frame_id.wrapping_add(1).max(1);
        if self.map.len() > self.cap {
            self.trim_inner(self.cap, false);
        }
    }

    pub fn ensure(
        &mut self,
        dev: &ID3D11Device,
        ctx: &ID3D11DeviceContext,
        key: u64,
        w: u32,
        h: u32,
        bgra: &[u8],
        mipmap: bool,
    ) -> bool {
        if w == 0 || h == 0 || bgra.len() < (w as usize * h as usize * 4) {
            return false;
        }
        if let Some(entry) = self.map.get_mut(&key) {
            if entry.w == w && entry.h == h && entry.mipmap == mipmap {
                entry.pinned_frame = self.frame_id;
                self.touch_mru(key);
                return true;
            }
        }
        if self.map.contains_key(&key) {
            self.detach(key);
            self.map.remove(&key);
        }
        self.trim_inner(self.cap.saturating_sub(1), true);

        unsafe {
            let max_mips = (32 - w.max(h).leading_zeros()).max(1);
            let mip_levels = if mipmap { max_mips } else { 1 };
            let gen_mips = mip_levels > 1;
            let desc = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: mip_levels,
                ArraySize: 1,
                Format: FMT,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_SHADER_RESOURCE.0
                    | if gen_mips { D3D11_BIND_RENDER_TARGET.0 } else { 0 }) as u32,
                MiscFlags: if gen_mips { D3D11_RESOURCE_MISC_GENERATE_MIPS.0 as u32 } else { 0 },
                ..Default::default()
            };
            let mut tex = None;
            if dev.CreateTexture2D(&desc, None, Some(&mut tex)).is_err() {
                return false;
            }
            let tex = tex.unwrap();
            ctx.UpdateSubresource(&tex, 0, None, bgra.as_ptr().cast(), w * 4, 0);
            let mut srv = None;
            if dev.CreateShaderResourceView(&tex, None, Some(&mut srv)).is_err() {
                return false;
            }
            let srv = srv.unwrap();
            if gen_mips {
                ctx.GenerateMips(&srv);
            }
            self.map.insert(
                key,
                CachedTex {
                    srv,
                    tex,
                    w,
                    h,
                    mipmap,
                    pinned_frame: self.frame_id,
                    prev: None,
                    next: None,
                },
            );
            self.push_front(key);
            true
        }
    }

    pub fn update_existing(&mut self, ctx: &ID3D11DeviceContext, key: u64, w: u32, h: u32, bgra: &[u8]) -> bool {
        let Some(entry) = self.map.get_mut(&key) else {
            return false;
        };
        if entry.w != w || entry.h != h || entry.mipmap || bgra.len() < (w as usize * h as usize * 4) {
            return false;
        }
        unsafe {
            ctx.UpdateSubresource(&entry.tex, 0, None, bgra.as_ptr().cast(), w * 4, 0);
        }
        entry.pinned_frame = self.frame_id;
        self.touch_mru(key);
        true
    }

    fn get_srv(&mut self, key: u64) -> Option<ID3D11ShaderResourceView> {
        let srv = {
            let entry = self.map.get_mut(&key)?;
            entry.pinned_frame = self.frame_id;
            entry.srv.clone()
        };
        self.touch_mru(key);
        Some(srv)
    }
}

// ------------------------------------------------------------------ GpuSurface

struct Pipeline {
    dev_ptr: usize,
    max_tex_dim: u32,
    vs_fs: ID3D11VertexShader,
    ps_blur_x: ID3D11PixelShader,
    ps_blur_y: ID3D11PixelShader,
    vs_plate: ID3D11VertexShader,
    ps_plate: ID3D11PixelShader,
    vs_ui: ID3D11VertexShader,
    ps_ui: ID3D11PixelShader,
    ps_ui_ct: ID3D11PixelShader,
    layout: ID3D11InputLayout,
    blur_cb: ID3D11Buffer,
    plate_cb: ID3D11Buffer,
    ui_cb: ID3D11Buffer,
    vbuf: Mutex<(ID3D11Buffer, usize)>,
    sampler: ID3D11SamplerState,
    sampler_point: ID3D11SamplerState,
    raster: ID3D11RasterizerState,
    blend: ID3D11BlendState,
    cleartype_blend: ID3D11BlendState,
    copy_blend: ID3D11BlendState,
}

static SHARED_PIPE: LazyLock<Mutex<Option<(usize, Arc<Pipeline>)>>> = LazyLock::new(|| Mutex::new(None));

thread_local! {
    static THREAD_DCOMP: RefCell<Option<(usize, IDCompositionDevice)>> = const { RefCell::new(None) };
}

unsafe fn shared_pipeline(dev: &ID3D11Device) -> windows::core::Result<Arc<Pipeline>> {
    let dev_ptr = dev.as_raw() as usize;
    let mut slot = SHARED_PIPE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((ptr, pipe)) = slot.as_ref() {
        if *ptr == dev_ptr {
            return Ok(pipe.clone());
        }
    }
    let pipe = Arc::new(Pipeline::new(dev)?);
    *slot = Some((dev_ptr, pipe.clone()));
    Ok(pipe)
}

fn clear_shared_pipeline(dev_ptr: Option<usize>) {
    let mut slot = SHARED_PIPE.lock().unwrap_or_else(|e| e.into_inner());
    match dev_ptr {
        Some(p) if slot.as_ref().is_some_and(|(sp, _)| *sp != p) => {}
        _ => *slot = None,
    }
}

unsafe fn thread_dcomp(dev: &ID3D11Device) -> windows::core::Result<IDCompositionDevice> {
    let dev_ptr = dev.as_raw() as usize;
    if let Some(dc) = THREAD_DCOMP.with(|slot| {
        let b = slot.borrow();
        b.as_ref().and_then(|(p, dc)| (*p == dev_ptr).then(|| dc.clone()))
    }) {
        return Ok(dc);
    }
    let dxgi: IDXGIDevice = dev.cast()?;
    let dcomp: IDCompositionDevice = DCompositionCreateDevice(&dxgi)?;
    THREAD_DCOMP.with(|slot| {
        *slot.borrow_mut() = Some((dev_ptr, dcomp.clone()));
    });
    Ok(dcomp)
}

fn clear_thread_dcomp() {
    THREAD_DCOMP.with(|slot| {
        *slot.borrow_mut() = None;
    });
}

impl Pipeline {
    unsafe fn new(dev: &ID3D11Device) -> windows::core::Result<Self> {
        #[cfg(gpu_ui_embedded)]
        let (fs_vs_b, bx_ps_b, by_ps_b, pl_vs_b, pl_ps_b, ui_vs_b, ui_ps_b, ct_ps_b): (
            &[u8], &[u8], &[u8], &[u8], &[u8], &[u8], &[u8], &[u8],
        ) = (
            include_bytes!(concat!(env!("OUT_DIR"), "/gpu_ui_fs.vs")),
            include_bytes!(concat!(env!("OUT_DIR"), "/gpu_ui_blur_x.ps")),
            include_bytes!(concat!(env!("OUT_DIR"), "/gpu_ui_blur_y.ps")),
            include_bytes!(concat!(env!("OUT_DIR"), "/gpu_ui_plate.vs")),
            include_bytes!(concat!(env!("OUT_DIR"), "/gpu_ui_plate.ps")),
            include_bytes!(concat!(env!("OUT_DIR"), "/gpu_ui_prim.vs")),
            include_bytes!(concat!(env!("OUT_DIR"), "/gpu_ui_prim.ps")),
            include_bytes!(concat!(env!("OUT_DIR"), "/gpu_ui_ct.ps")),
        );
        #[cfg(not(gpu_ui_embedded))]
        let (fs_vs_v, bx_ps_v, by_ps_v, pl_vs_v, pl_ps_v, ui_vs_v, ui_ps_v, ct_ps_v) = (
            compile(s!("vs_fs"), s!("vs_4_0"))?,
            compile(s!("ps_blur_x"), s!("ps_4_0"))?,
            compile(s!("ps_blur_y"), s!("ps_4_0"))?,
            compile(s!("vs_plate"), s!("vs_4_0"))?,
            compile(s!("ps_plate"), s!("ps_4_0"))?,
            compile(s!("vs_ui"), s!("vs_4_0"))?,
            compile(s!("ps_ui"), s!("ps_4_0"))?,
            compile(s!("ps_ui_ct"), s!("ps_4_0"))?,
        );
        #[cfg(not(gpu_ui_embedded))]
        let (fs_vs_b, bx_ps_b, by_ps_b, pl_vs_b, pl_ps_b, ui_vs_b, ui_ps_b, ct_ps_b): (
            &[u8], &[u8], &[u8], &[u8], &[u8], &[u8], &[u8], &[u8],
        ) = (
            &fs_vs_v, &bx_ps_v, &by_ps_v, &pl_vs_v, &pl_ps_v, &ui_vs_v, &ui_ps_v, &ct_ps_v,
        );

        let (mut vs_fs, mut ps_blur_x, mut ps_blur_y, mut vs_plate, mut ps_plate, mut vs_ui, mut ps_ui, mut ps_ui_ct) =
            (None, None, None, None, None, None, None, None);
        dev.CreateVertexShader(fs_vs_b, None, Some(&mut vs_fs))?;
        dev.CreatePixelShader(bx_ps_b, None, Some(&mut ps_blur_x))?;
        dev.CreatePixelShader(by_ps_b, None, Some(&mut ps_blur_y))?;
        dev.CreateVertexShader(pl_vs_b, None, Some(&mut vs_plate))?;
        dev.CreatePixelShader(pl_ps_b, None, Some(&mut ps_plate))?;
        dev.CreateVertexShader(ui_vs_b, None, Some(&mut vs_ui))?;
        dev.CreatePixelShader(ui_ps_b, None, Some(&mut ps_ui))?;
        dev.CreatePixelShader(ct_ps_b, None, Some(&mut ps_ui_ct))?;

        let elems = [
            D3D11_INPUT_ELEMENT_DESC {
                SemanticName: s!("POSITION"),
                Format: DXGI_FORMAT_R32G32_FLOAT,
                AlignedByteOffset: 0,
                InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA,
                ..Default::default()
            },
            D3D11_INPUT_ELEMENT_DESC {
                SemanticName: s!("TEXCOORD"),
                SemanticIndex: 0,
                Format: DXGI_FORMAT_R32G32_FLOAT,
                AlignedByteOffset: 8,
                InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA,
                ..Default::default()
            },
            D3D11_INPUT_ELEMENT_DESC {
                SemanticName: s!("COLOR"),
                SemanticIndex: 0,
                Format: DXGI_FORMAT_R32G32B32A32_FLOAT,
                AlignedByteOffset: 16,
                InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA,
                ..Default::default()
            },
            D3D11_INPUT_ELEMENT_DESC {
                SemanticName: s!("COLOR"),
                SemanticIndex: 1,
                Format: DXGI_FORMAT_R32G32B32A32_FLOAT,
                AlignedByteOffset: 32,
                InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA,
                ..Default::default()
            },
            D3D11_INPUT_ELEMENT_DESC {
                SemanticName: s!("TEXCOORD"),
                SemanticIndex: 1,
                Format: DXGI_FORMAT_R32G32B32A32_FLOAT,
                AlignedByteOffset: 48,
                InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA,
                ..Default::default()
            },
            D3D11_INPUT_ELEMENT_DESC {
                SemanticName: s!("TEXCOORD"),
                SemanticIndex: 2,
                Format: DXGI_FORMAT_R32G32B32A32_FLOAT,
                AlignedByteOffset: 64,
                InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA,
                ..Default::default()
            },
            D3D11_INPUT_ELEMENT_DESC {
                SemanticName: s!("TEXCOORD"),
                SemanticIndex: 3,
                Format: DXGI_FORMAT_R32G32B32A32_FLOAT,
                AlignedByteOffset: 80,
                InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA,
                ..Default::default()
            },
            D3D11_INPUT_ELEMENT_DESC {
                SemanticName: s!("TEXCOORD"),
                SemanticIndex: 4,
                Format: DXGI_FORMAT_R32G32B32A32_FLOAT,
                AlignedByteOffset: 96,
                InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA,
                ..Default::default()
            },
        ];
        let mut layout = None;
        dev.CreateInputLayout(&elems, ui_vs_b, Some(&mut layout))?;

        let make_cb = |bytes: usize| -> windows::core::Result<ID3D11Buffer> {
            let mut b = None;
            dev.CreateBuffer(
                &D3D11_BUFFER_DESC {
                    ByteWidth: bytes as u32,
                    Usage: D3D11_USAGE_DYNAMIC,
                    BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                    CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                    ..Default::default()
                },
                None,
                Some(&mut b),
            )?;
            Ok(b.unwrap())
        };
        let blur_cb = make_cb(size_of::<BlurCB>())?;
        let plate_cb = make_cb(size_of::<PlateCB>())?;
        let ui_cb = make_cb(size_of::<UiCB>())?;
        let vbuf = Self::make_vbuf(dev, INITIAL_VBUF_QUADS)?;

        let mut sampler = None;
        dev.CreateSamplerState(
            &D3D11_SAMPLER_DESC {
                Filter: D3D11_FILTER_ANISOTROPIC,
                AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                MipLODBias: -0.35,
                MaxAnisotropy: 4,
                MaxLOD: f32::MAX,
                ..Default::default()
            },
            Some(&mut sampler),
        )?;

        let mut sampler_point = None;
        dev.CreateSamplerState(
            &D3D11_SAMPLER_DESC {
                Filter: D3D11_FILTER_MIN_MAG_MIP_POINT,
                AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                MaxLOD: f32::MAX,
                ..Default::default()
            },
            Some(&mut sampler_point),
        )?;

        let mut raster = None;
        dev.CreateRasterizerState(
            &D3D11_RASTERIZER_DESC {
                FillMode: D3D11_FILL_SOLID,
                CullMode: D3D11_CULL_NONE,
                DepthClipEnable: true.into(),
                ..Default::default()
            },
            Some(&mut raster),
        )?;

        let mut bd = D3D11_BLEND_DESC::default();
        bd.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC {
            BlendEnable: true.into(),
            SrcBlend: D3D11_BLEND_ONE,
            DestBlend: D3D11_BLEND_INV_SRC_ALPHA,
            BlendOp: D3D11_BLEND_OP_ADD,
            SrcBlendAlpha: D3D11_BLEND_ONE,
            DestBlendAlpha: D3D11_BLEND_INV_SRC_ALPHA,
            BlendOpAlpha: D3D11_BLEND_OP_ADD,
            RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
        };
        let mut blend = None;
        dev.CreateBlendState(&bd, Some(&mut blend))?;

        let mut ctbd = D3D11_BLEND_DESC::default();
        ctbd.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC {
            BlendEnable: true.into(),
            SrcBlend: D3D11_BLEND_ONE,
            DestBlend: D3D11_BLEND_INV_SRC1_COLOR,
            BlendOp: D3D11_BLEND_OP_ADD,
            SrcBlendAlpha: D3D11_BLEND_ONE,
            DestBlendAlpha: D3D11_BLEND_INV_SRC1_ALPHA,
            BlendOpAlpha: D3D11_BLEND_OP_ADD,
            RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
        };
        let mut cleartype_blend = None;
        dev.CreateBlendState(&ctbd, Some(&mut cleartype_blend))?;

        let mut cbd = D3D11_BLEND_DESC::default();
        cbd.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC {
            BlendEnable: false.into(),
            RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
            ..Default::default()
        };
        let mut copy_blend = None;
        dev.CreateBlendState(&cbd, Some(&mut copy_blend))?;

        let max_tex_dim = if dev.GetFeatureLevel().0 >= D3D_FEATURE_LEVEL_11_0.0 {
            16384
        } else {
            8192
        };

        Ok(Self {
            dev_ptr: dev.as_raw() as usize,
            max_tex_dim,
            vs_fs: vs_fs.unwrap(),
            ps_blur_x: ps_blur_x.unwrap(),
            ps_blur_y: ps_blur_y.unwrap(),
            vs_plate: vs_plate.unwrap(),
            ps_plate: ps_plate.unwrap(),
            vs_ui: vs_ui.unwrap(),
            ps_ui: ps_ui.unwrap(),
            ps_ui_ct: ps_ui_ct.unwrap(),
            layout: layout.unwrap(),
            blur_cb,
            plate_cb,
            ui_cb,
            vbuf: Mutex::new((vbuf, INITIAL_VBUF_QUADS)),
            sampler: sampler.unwrap(),
            sampler_point: sampler_point.unwrap(),
            raster: raster.unwrap(),
            blend: blend.unwrap(),
            cleartype_blend: cleartype_blend.unwrap(),
            copy_blend: copy_blend.unwrap(),
        })
    }

    unsafe fn ensure_vbuf(&self, dev: &ID3D11Device, needed_quads: usize) -> windows::core::Result<ID3D11Buffer> {
        let mut guard = self.vbuf.lock().unwrap_or_else(|e| e.into_inner());
        if needed_quads > guard.1 {
            let new_cap = (needed_quads * 2).max(INITIAL_VBUF_QUADS);
            let new_buf = Self::make_vbuf(dev, new_cap)?;
            *guard = (new_buf, new_cap);
        }
        Ok(guard.0.clone())
    }

    unsafe fn make_vbuf(dev: &ID3D11Device, quads: usize) -> windows::core::Result<ID3D11Buffer> {
        let mut vbuf = None;
        dev.CreateBuffer(
            &D3D11_BUFFER_DESC {
                ByteWidth: (quads * 6 * size_of::<UiVertex>()) as u32,
                Usage: D3D11_USAGE_DYNAMIC,
                BindFlags: D3D11_BIND_VERTEX_BUFFER.0 as u32,
                CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                ..Default::default()
            },
            None,
            Some(&mut vbuf),
        )?;
        Ok(vbuf.unwrap())
    }
}

struct RtTex {
    tex: ID3D11Texture2D,
    rtv: ID3D11RenderTargetView,
    srv: ID3D11ShaderResourceView,
    w: u32,
    h: u32,
}

impl RtTex {
    unsafe fn new(dev: &ID3D11Device, w: u32, h: u32) -> windows::core::Result<Self> {
        let (w, h) = (w.max(1), h.max(1));
        let mut tex = None;
        dev.CreateTexture2D(
            &D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: FMT,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                ..Default::default()
            },
            None,
            Some(&mut tex),
        )?;
        let tex = tex.unwrap();
        let mut rtv = None;
        dev.CreateRenderTargetView(&tex, None, Some(&mut rtv))?;
        let mut srv = None;
        dev.CreateShaderResourceView(&tex, None, Some(&mut srv))?;
        Ok(Self {
            tex,
            rtv: rtv.unwrap(),
            srv: srv.unwrap(),
            w,
            h,
        })
    }
}

struct DcompChain {
    swap: IDXGISwapChain1,
    dcomp: IDCompositionDevice,
    target: IDCompositionTarget,
    visual: IDCompositionVisual,
    effect: Option<IDCompositionEffectGroup>,
    rtv: Option<ID3D11RenderTargetView>,
    size: (u32, u32),
}

impl Drop for DcompChain {
    fn drop(&mut self) {
        unsafe {
            let _ = self.target.SetRoot(Option::<&IDCompositionVisual>::None);
            let _ = self.visual.SetContent(Option::<&windows::core::IUnknown>::None);
            let _ = self.dcomp.Commit();
        }
    }
}

impl DcompChain {
    unsafe fn new(dev: &ID3D11Device, hwnd: HWND, w: u32, h: u32, opacity: f32) -> windows::core::Result<Self> {
        let (w, h) = (w.max(1), h.max(1));
        let dxgi: IDXGIDevice = dev.cast()?;
        let factory: IDXGIFactory2 = dxgi.GetAdapter()?.GetParent()?;
        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: w,
            Height: h,
            Format: FMT,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            Scaling: DXGI_SCALING_STRETCH,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
            AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED,
            ..Default::default()
        };
        let swap = factory.CreateSwapChainForComposition(dev, &desc, None)?;
        let dcomp = thread_dcomp(dev)?;
        let target = dcomp.CreateTargetForHwnd(hwnd, true)?;
        let visual = dcomp.CreateVisual()?;
        visual.SetContent(&swap)?;
        let effect = if opacity < 0.999 {
            let eg = dcomp.CreateEffectGroup()?;
            eg.SetOpacity2(opacity.clamp(0.0, 1.0))?;
            visual.SetEffect(&eg)?;
            Some(eg)
        } else {
            None
        };
        target.SetRoot(&visual)?;
        dcomp.Commit()?;
        let mut out = Self {
            swap,
            dcomp,
            target,
            visual,
            effect,
            rtv: None,
            size: (w, h),
        };
        out.bind_rtv(dev)?;
        Ok(out)
    }

    unsafe fn bind_rtv(&mut self, dev: &ID3D11Device) -> windows::core::Result<()> {
        let back: ID3D11Texture2D = self.swap.GetBuffer(0)?;
        let mut rtv = None;
        dev.CreateRenderTargetView(&back, None, Some(&mut rtv))?;
        self.rtv = rtv;
        Ok(())
    }

    unsafe fn resize(&mut self, dev: &ID3D11Device, ctx: &ID3D11DeviceContext, w: u32, h: u32) -> windows::core::Result<()> {
        let (w, h) = (w.max(1), h.max(1));
        if self.size == (w, h) && self.rtv.is_some() {
            return Ok(());
        }
        ctx.OMSetRenderTargets(None, None);
        self.rtv = None;
        self.swap.ResizeBuffers(2, w, h, DXGI_FORMAT_UNKNOWN, DXGI_SWAP_CHAIN_FLAG(0))?;
        self.size = (w, h);
        self.bind_rtv(dev)?;
        // Defer DWM presentation until the next Present() draws real pixels (avoid blank flash).
        Ok(())
    }

    unsafe fn set_opacity(&mut self, opacity: f32) -> windows::core::Result<()> {
        let opacity = opacity.clamp(0.0, 1.0);
        if self.effect.is_none() {
            let eg = self.dcomp.CreateEffectGroup()?;
            self.visual.SetEffect(&eg)?;
            self.effect = Some(eg);
        }
        if let Some(eg) = &self.effect {
            eg.SetOpacity2(opacity)?;
            self.dcomp.Commit()?;
        }
        Ok(())
    }
}

/// GPU-accelerated D3D11 + DirectComposition UI surface with GPU blur, analytical glass,
/// mipmapped texture cache, offscreen readback, and automatic device-loss recovery.
pub struct GpuSurface {
    name: String,
    hwnd: Option<HWND>,
    pipe: Option<Arc<Pipeline>>,
    chain: Option<DcompChain>,
    opacity: f32,
    generation: u64,

    raw_bd_tex: Option<ID3D11Texture2D>,
    raw_bd_srv: Option<ID3D11ShaderResourceView>,
    raw_bd_size: (u32, u32),
    raw_bd_tag: u64,

    blur_a: Option<RtTex>,
    blur_b: Option<RtTex>,
    blurred_srv: Option<ID3D11ShaderResourceView>,
    blurred_size: (u32, u32),
    blurred_key: Option<(u64, u32, bool)>,

    off_rt: Option<RtTex>,
    off_staging: Option<(ID3D11Texture2D, u32, u32)>,

    tex_cache: TexCache,
}

impl GpuSurface {
    pub fn new(hwnd: HWND, name: impl Into<String>) -> windows::core::Result<Self> {
        Self::new_impl(hwnd, name.into(), MAX_UI_TEX)
    }

    pub fn new_with_tex_cap(hwnd: HWND, name: &'static str, max_tex: usize) -> windows::core::Result<Self> {
        Self::new_impl(hwnd, name.to_string(), max_tex)
    }

    fn new_impl(hwnd: HWND, name: String, max_tex: usize) -> windows::core::Result<Self> {
        let mut s = Self {
            name,
            hwnd: Some(hwnd),
            pipe: None,
            chain: None,
            opacity: 1.0,
            generation: 1,
            raw_bd_tex: None,
            raw_bd_srv: None,
            raw_bd_size: (0, 0),
            raw_bd_tag: 0,
            blur_a: None,
            blur_b: None,
            blurred_srv: None,
            blurred_size: (0, 0),
            blurred_key: None,
            off_rt: None,
            off_staging: None,
            tex_cache: TexCache::new(max_tex),
        };
        s.ensure_ready(16, 16)?;
        Ok(s)
    }

    pub fn new_offscreen(name: impl Into<String>, w: u32, h: u32) -> windows::core::Result<Self> {
        let mut s = Self {
            name: name.into(),
            hwnd: None,
            pipe: None,
            chain: None,
            opacity: 1.0,
            generation: 1,
            raw_bd_tex: None,
            raw_bd_srv: None,
            raw_bd_size: (0, 0),
            raw_bd_tag: 0,
            blur_a: None,
            blur_b: None,
            blurred_srv: None,
            blurred_size: (0, 0),
            blurred_key: None,
            off_rt: None,
            off_staging: None,
            tex_cache: TexCache::new(MAX_UI_TEX),
        };
        crate::gfx::with_d3d(|dev, _ctx| unsafe {
            let p = shared_pipeline(dev)?;
            let rt = RtTex::new(dev, w, h)?;
            s.pipe = Some(p);
            s.off_rt = Some(rt);
            Ok::<(), windows::core::Error>(())
        })
        .ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))??;
        Ok(s)
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn max_texture_dim(&self) -> u32 {
        self.pipe.as_ref().map_or(8192, |p| p.max_tex_dim)
    }

    #[cfg(test)]
    pub fn cached_textures_len(&self) -> usize {
        self.tex_cache.len()
    }

    pub fn has_texture(&self, key: u64) -> bool {
        self.tex_cache.contains(key)
    }

    pub fn trim_textures(&mut self, keep_max: usize) {
        self.tex_cache.trim(keep_max);
    }

    pub fn size(&self) -> (u32, u32) {
        self.chain
            .as_ref()
            .map(|c| c.size)
            .or_else(|| self.off_rt.as_ref().map(|r| (r.w, r.h)))
            .unwrap_or((0, 0))
    }

    fn invalidate_gpu_resources(&mut self) {
        let old_ptr = self.pipe.as_ref().map(|p| p.dev_ptr);
        clear_shared_pipeline(old_ptr);
        clear_thread_dcomp();
        self.generation = self.generation.wrapping_add(1);
        self.chain = None;
        self.pipe = None;
        self.raw_bd_tex = None;
        self.raw_bd_srv = None;
        self.raw_bd_size = (0, 0);
        self.raw_bd_tag = 0;
        self.blur_a = None;
        self.blur_b = None;
        self.blurred_srv = None;
        self.blurred_size = (0, 0);
        self.blurred_key = None;
        self.off_rt = None;
        self.off_staging = None;
        self.tex_cache.clear();
    }

    fn ensure_ready(&mut self, w: u32, h: u32) -> windows::core::Result<()> {
        let (w, h) = (w.max(1), h.max(1));
        let opacity = self.opacity;
        let hwnd = self.hwnd;
        let mut stale = false;
        let res = crate::gfx::with_d3d(|dev, ctx| unsafe {
            let dev_ptr = dev.as_raw() as usize;
            if self.pipe.as_ref().is_some_and(|p| p.dev_ptr != dev_ptr) {
                stale = true;
                return Ok(());
            }
            if self.pipe.is_none() {
                self.pipe = Some(shared_pipeline(dev)?);
            }
            if let Some(hwnd) = hwnd {
                if self.chain.is_none() {
                    self.chain = Some(DcompChain::new(dev, hwnd, w, h, opacity)?);
                } else if let Some(chain) = &mut self.chain {
                    chain.resize(dev, ctx, w, h)?;
                }
            }
            Ok::<(), windows::core::Error>(())
        });
        if stale {
            self.invalidate_gpu_resources();
            return self.ensure_ready(w, h);
        }
        res.ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?
    }

    pub fn resize(&mut self, w: u32, h: u32) -> windows::core::Result<()> {
        self.ensure_ready(w, h)
    }

    pub fn set_opacity(&mut self, opacity: f32) -> windows::core::Result<()> {
        self.opacity = opacity.clamp(0.0, 1.0);
        if let Some(chain) = &mut self.chain {
            unsafe { chain.set_opacity(self.opacity) }?;
        }
        Ok(())
    }

    /// Free transient swapchain, DComp visual/target, backdrop, blur, offscreen buffers, and cached textures
    /// when hidden (keeping `hwnd` and shared `Arc<Pipeline>` so next show recreates cleanly).
    pub fn release_transient(&mut self) {
        self.chain = None;
        self.raw_bd_tex = None;
        self.raw_bd_srv = None;
        self.raw_bd_size = (0, 0);
        self.raw_bd_tag = 0;
        self.blur_a = None;
        self.blur_b = None;
        self.blurred_srv = None;
        self.blurred_size = (0, 0);
        self.blurred_key = None;
        self.off_rt = None;
        self.off_staging = None;
        self.tex_cache.clear();
    }

    pub fn clear_backdrop(&mut self) {
        self.raw_bd_srv = None;
        self.raw_bd_tag = 0;
        self.blurred_srv = None;
        self.blurred_key = None;
    }

    pub fn upload_backdrop(&mut self, tag: u64, pm: &Pixmap) -> bool {
        self.upload_backdrop_bgra(tag, pm.width(), pm.height(), pm.data())
    }

    pub fn upload_backdrop_bgra(&mut self, tag: u64, w: u32, h: u32, bgra: &[u8]) -> bool {
        if w == 0 || h == 0 || bgra.len() < (w as usize * h as usize * 4) {
            return false;
        }
        let mut stale = false;
        let ok = crate::gfx::with_d3d(|dev, ctx| unsafe {
            let dev_ptr = dev.as_raw() as usize;
            if self.pipe.as_ref().is_some_and(|p| p.dev_ptr != dev_ptr) {
                stale = true;
                return false;
            }
            if self.pipe.is_none() {
                if let Ok(p) = shared_pipeline(dev) {
                    self.pipe = Some(p);
                }
            }
            if self.raw_bd_tag == tag && self.raw_bd_size == (w, h) && self.raw_bd_srv.is_some() {
                return true;
            }
            let reuse = self.raw_bd_tex.is_some() && self.raw_bd_size == (w, h);
            if !reuse {
                let mut tex = None;
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: w,
                    Height: h,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: FMT,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                    ..Default::default()
                };
                if dev.CreateTexture2D(&desc, None, Some(&mut tex)).is_err() {
                    return false;
                }
                let tex = tex.unwrap();
                let mut srv = None;
                if dev.CreateShaderResourceView(&tex, None, Some(&mut srv)).is_err() {
                    return false;
                }
                self.raw_bd_tex = Some(tex);
                self.raw_bd_srv = srv;
                self.raw_bd_size = (w, h);
            }
            if let Some(tex) = &self.raw_bd_tex {
                ctx.UpdateSubresource(tex, 0, None, bgra.as_ptr().cast(), w * 4, 0);
                self.raw_bd_tag = tag;
                self.blurred_srv = None;
                self.blurred_key = None;
                true
            } else {
                false
            }
        })
        .unwrap_or(false);
        if stale {
            self.invalidate_gpu_resources();
            return self.upload_backdrop_bgra(tag, w, h, bgra);
        }
        ok
    }

    /// Run Pass 0 separable Gaussian blur on the uploaded backdrop in VRAM.
    pub fn blur_backdrop(&mut self, blur_px: f32, clamp_edge: bool) -> bool {
        let Some(raw_srv) = self.raw_bd_srv.clone() else {
            return false;
        };
        let (bw, bh) = self.raw_bd_size;
        if bw == 0 || bh == 0 {
            return false;
        }
        let key = (self.raw_bd_tag, (blur_px * 10.0).round() as u32, clamp_edge);
        let half_res = blur_px > 9.0 && bw >= 8 && bh >= 8;
        let (tw, th) = if half_res { ((bw / 2).max(1), (bh / 2).max(1)) } else { (bw, bh) };
        let sigma_base = (blur_px * 0.5).max(0.75);
        let sigma = if half_res { sigma_base * 0.5 } else { sigma_base };
        let rounds = if half_res && blur_px > 16.0 { 2 } else { 1 };
        let step = (sigma / 3.0).max(1.0);

        let mut stale = false;
        let ok = crate::gfx::with_d3d(|dev, ctx| unsafe {
            let dev_ptr = dev.as_raw() as usize;
            if self.pipe.as_ref().is_some_and(|p| p.dev_ptr != dev_ptr) {
                stale = true;
                return false;
            }
            if self.pipe.is_none() {
                let Ok(p) = shared_pipeline(dev) else { return false };
                self.pipe = Some(p);
            }
            if blur_px <= 0.4 {
                self.blurred_srv = Some(raw_srv.clone());
                self.blurred_size = (bw, bh);
                self.blurred_key = Some((self.raw_bd_tag, 0, clamp_edge));
                return true;
            }
            if self.blurred_key == Some(key) && self.blurred_srv.is_some() {
                return true;
            }
            if self.blur_a.as_ref().is_none_or(|r| r.w != tw || r.h != th) {
                let Ok(rt) = RtTex::new(dev, tw, th) else { return false };
                self.blur_a = Some(rt);
            }
            if self.blur_b.as_ref().is_none_or(|r| r.w != tw || r.h != th) {
                let Ok(rt) = RtTex::new(dev, tw, th) else { return false };
                self.blur_b = Some(rt);
            }
            let (Some(pipe), Some(ba), Some(bb)) = (&self.pipe, &self.blur_a, &self.blur_b) else {
                return false;
            };

            let vp = D3D11_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: tw as f32,
                Height: th as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            };
            ctx.RSSetViewports(Some(&[vp]));
            ctx.RSSetState(&pipe.raster);
            ctx.OMSetBlendState(&pipe.copy_blend, None, u32::MAX);
            ctx.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            ctx.IASetInputLayout(None);
            ctx.VSSetShader(&pipe.vs_fs, None);
            ctx.PSSetSamplers(0, Some(&[Some(pipe.sampler.clone())]));

            let mut src_srv = raw_srv;
            let (mut src_w, mut src_h) = (bw, bh);
            for round in 0..rounds {
                // Horizontal pass -> blur_a
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                if ctx.Map(&pipe.blur_cb, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped)).is_err() {
                    return false;
                }
                *(mapped.pData as *mut BlurCB) = BlurCB {
                    texel_size: [1.0 / src_w as f32, 1.0 / src_h as f32],
                    blur_dir: [step, 0.0],
                    sigma,
                    clamp_edge: if clamp_edge { 1.0 } else { 0.0 },
                    pad: [0.0; 2],
                };
                ctx.Unmap(&pipe.blur_cb, 0);

                ctx.OMSetRenderTargets(Some(&[Some(ba.rtv.clone())]), None);
                ctx.PSSetShader(&pipe.ps_blur_x, None);
                ctx.PSSetConstantBuffers(0, Some(&[Some(pipe.blur_cb.clone())]));
                ctx.PSSetShaderResources(0, Some(&[Some(src_srv.clone())]));
                ctx.Draw(3, 0);
                ctx.PSSetShaderResources(0, Some(&[None]));

                // Vertical pass -> blur_b
                let mut mapped_y = D3D11_MAPPED_SUBRESOURCE::default();
                if ctx.Map(&pipe.blur_cb, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped_y)).is_err() {
                    return false;
                }
                *(mapped_y.pData as *mut BlurCB) = BlurCB {
                    texel_size: [1.0 / tw as f32, 1.0 / th as f32],
                    blur_dir: [0.0, step],
                    sigma,
                    clamp_edge: if clamp_edge { 1.0 } else { 0.0 },
                    pad: [0.0; 2],
                };
                ctx.Unmap(&pipe.blur_cb, 0);

                ctx.OMSetRenderTargets(Some(&[Some(bb.rtv.clone())]), None);
                ctx.PSSetShader(&pipe.ps_blur_y, None);
                ctx.PSSetShaderResources(0, Some(&[Some(ba.srv.clone())]));
                ctx.Draw(3, 0);
                ctx.PSSetShaderResources(0, Some(&[None]));

                if round + 1 < rounds {
                    src_srv = bb.srv.clone();
                    src_w = tw;
                    src_h = th;
                }
            }
            ctx.OMSetRenderTargets(None, None);
            self.blurred_srv = Some(bb.srv.clone());
            self.blurred_size = (tw, th);
            self.blurred_key = Some(key);
            true
        })
        .unwrap_or(false);
        if stale {
            self.invalidate_gpu_resources();
            return false;
        }
        ok
    }

    pub fn ensure_texture(&mut self, key: u64, pm: &Pixmap, mipmap: bool) -> bool {
        self.ensure_texture_rgba(key, pm.width(), pm.height(), pm.data(), mipmap)
    }

    pub fn ensure_texture_rgba(&mut self, key: u64, w: u32, h: u32, bgra: &[u8], mipmap: bool) -> bool {
        let mut stale = false;
        let ok = crate::gfx::with_d3d(|dev, ctx| {
            let dev_ptr = dev.as_raw() as usize;
            if self.pipe.as_ref().is_some_and(|p| p.dev_ptr != dev_ptr) {
                stale = true;
                return false;
            }
            if self.pipe.is_none() {
                if let Ok(p) = unsafe { shared_pipeline(dev) } {
                    self.pipe = Some(p);
                }
            }
            self.tex_cache.ensure(dev, ctx, key, w, h, bgra, mipmap)
        })
        .unwrap_or(false);
        if stale {
            self.invalidate_gpu_resources();
            return self.ensure_texture_rgba(key, w, h, bgra, mipmap);
        }
        ok
    }

    /// Update a fixed-slot non-mipmapped texture in-place when dimensions match, or allocate/replace cleanly.
    pub fn upsert_texture_rgba(&mut self, key: u64, w: u32, h: u32, bgra: &[u8]) -> bool {
        if self.update_texture_rgba(key, w, h, bgra) {
            return true;
        }
        self.ensure_texture_rgba(key, w, h, bgra, false)
    }

    pub fn update_texture_rgba(&mut self, key: u64, w: u32, h: u32, bgra: &[u8]) -> bool {
        let mut stale = false;
        let ok = crate::gfx::with_d3d(|dev, ctx| {
            let dev_ptr = dev.as_raw() as usize;
            if self.pipe.as_ref().is_some_and(|p| p.dev_ptr != dev_ptr) {
                stale = true;
                return false;
            }
            self.tex_cache.update_existing(ctx, key, w, h, bgra)
        })
        .unwrap_or(false);
        if stale {
            self.invalidate_gpu_resources();
            return false;
        }
        ok
    }

    /// Upload an arbitrarily large virtual-screen BGRA image split into GPU tiles `<= tile_max`.
    pub fn upload_tiled_bgra(
        &mut self,
        base_key: u64,
        w: u32,
        h: u32,
        bgra: &[u8],
        tile_max: u32,
    ) -> Vec<(u64, f32, f32, f32, f32)> {
        if w == 0 || h == 0 || bgra.len() < (w as usize * h as usize * 4) {
            return Vec::new();
        }
        let max_dim = tile_max.clamp(16, self.max_texture_dim());
        if w <= max_dim && h <= max_dim {
            if self.ensure_texture_rgba(base_key, w, h, bgra, false) {
                return vec![(base_key, 0.0, 0.0, w as f32, h as f32)];
            }
            return Vec::new();
        }
        let mut tiles = Vec::new();
        let src_stride = w as usize * 4;
        let mut scratch = Vec::new();
        let mut ty = 0u32;
        let mut idx = 0u64;
        while ty < h {
            let th = (h - ty).min(max_dim);
            let mut tx = 0u32;
            while tx < w {
                let tw = (w - tx).min(max_dim);
                let dst_stride = tw as usize * 4;
                scratch.resize(dst_stride * th as usize, 0);
                for row in 0..th as usize {
                    let s_off = (ty as usize + row) * src_stride + tx as usize * 4;
                    let d_off = row * dst_stride;
                    scratch[d_off..d_off + dst_stride].copy_from_slice(&bgra[s_off..s_off + dst_stride]);
                }
                let key = base_key ^ idx.wrapping_mul(0x9E37_79B9_7F4A_7C15);
                if self.ensure_texture_rgba(key, tw, th, &scratch, false) {
                    tiles.push((key, tx as f32, ty as f32, tw as f32, th as f32));
                }
                idx += 1;
                tx += tw;
            }
            ty += th;
        }
        tiles
    }

    pub fn render(&mut self, draw: &mut GpuDrawList, opts: FrameOpts) -> windows::core::Result<()> {
        let t0 = Instant::now();
        let (w, h) = self.size();
        let (w, h) = (w.max(1), h.max(1));
        self.ensure_ready(w, h)?;

        let mut lost = false;
        let res = crate::gfx::with_d3d(|dev, ctx| -> windows::core::Result<()> {
            let Some(pipe) = self.pipe.as_deref() else {
                return Err(windows::core::Error::from(windows::Win32::Foundation::E_FAIL));
            };
            let Some(chain) = self.chain.as_ref() else {
                return Err(windows::core::Error::from(windows::Win32::Foundation::E_FAIL));
            };
            let Some(rtv) = chain.rtv.clone() else {
                return Ok(());
            };
            let bd_srv = self.blurred_srv.clone().or_else(|| self.raw_bd_srv.clone());
            let bd_size = if self.blurred_srv.is_some() {
                self.blurred_size
            } else {
                self.raw_bd_size
            };
            unsafe {
                execute_draw(
                    dev,
                    ctx,
                    pipe,
                    &mut self.tex_cache,
                    &rtv,
                    chain.size,
                    bd_srv,
                    bd_size,
                    draw,
                    opts,
                )?;
                match chain.swap.Present(0, DXGI_PRESENT(0)).ok() {
                    Ok(()) => Ok(()),
                    Err(e)
                        if e.code() == DXGI_ERROR_DEVICE_REMOVED || e.code() == DXGI_ERROR_DEVICE_RESET =>
                    {
                        lost = true;
                        Err(e)
                    }
                    Err(e) => Err(e),
                }
            }
        })
        .ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?;

        if lost {
            crate::gfx::reset_d3d();
            self.invalidate_gpu_resources();
            self.ensure_ready(w, h)?;
            let retry = crate::gfx::with_d3d(|dev, ctx| -> windows::core::Result<()> {
                let (Some(pipe), Some(chain)) = (self.pipe.as_deref(), self.chain.as_ref()) else {
                    return Err(windows::core::Error::from(windows::Win32::Foundation::E_FAIL));
                };
                if let Some(rtv) = chain.rtv.clone() {
                    unsafe {
                        execute_draw(dev, ctx, pipe, &mut self.tex_cache, &rtv, chain.size, None, (0, 0), draw, opts)?;
                        chain.swap.Present(0, DXGI_PRESENT(0)).ok()?;
                    }
                }
                Ok(())
            })
            .ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?;
            retry?;
        } else {
            res?;
        }

        let cpu_us = t0.elapsed().as_micros() as u64;
        self.tex_cache.end_frame();
        record_telemetry(&self.name, cpu_us, self.size(), self.tex_cache.len());
        Ok(())
    }

    /// Render Pass 1 + Pass 2 to an offscreen `B8G8R8A8_UNORM` texture and copy back to CPU `Pixmap`
    /// via `CopyResource` staging readback (for automated GPU tests and `--verify-surfaces`).
    pub fn render_offscreen(
        &mut self,
        draw: &mut GpuDrawList,
        opts: FrameOpts,
        w: u32,
        h: u32,
    ) -> windows::core::Result<Pixmap> {
        self.render_offscreen_timed(draw, opts, w, h).map(|(pm, _, _)| pm)
    }

    /// Render Pass 1 + Pass 2 offscreen and return `(pixmap, submit_ms, readback_ms)` separately so `--bench`
    /// can isolate real GPU draw submission from synchronous staging `Map(D3D11_MAP_READ)` bandwidth.
    pub fn render_offscreen_timed(
        &mut self,
        draw: &mut GpuDrawList,
        opts: FrameOpts,
        w: u32,
        h: u32,
    ) -> windows::core::Result<(Pixmap, f64, f64)> {
        let t0 = Instant::now();
        let (w, h) = (w.max(1), h.max(1));
        let mut stale = false;
        let pix_res = crate::gfx::with_d3d(|dev, ctx| -> windows::core::Result<(Pixmap, f64, f64)> {
            if self.pipe.as_ref().is_some_and(|p| p.dev_ptr != dev.as_raw() as usize) {
                stale = true;
                return Err(windows::core::Error::from(DXGI_ERROR_DEVICE_RESET));
            }
            if self.pipe.is_none() {
                self.pipe = Some(unsafe { shared_pipeline(dev) }?);
            }
            if self.off_rt.as_ref().is_none_or(|r| r.w != w || r.h != h) {
                self.off_rt = Some(unsafe { RtTex::new(dev, w, h) }?);
            }
            if self.off_staging.as_ref().is_none_or(|(_, sw, sh)| *sw != w || *sh != h) {
                let mut st = None;
                unsafe {
                    dev.CreateTexture2D(
                        &D3D11_TEXTURE2D_DESC {
                            Width: w,
                            Height: h,
                            MipLevels: 1,
                            ArraySize: 1,
                            Format: FMT,
                            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                            Usage: D3D11_USAGE_STAGING,
                            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                            ..Default::default()
                        },
                        None,
                        Some(&mut st),
                    )?;
                }
                self.off_staging = Some((st.unwrap(), w, h));
            }
            let (Some(pipe), Some(rt), Some((staging, _, _))) =
                (self.pipe.as_deref(), self.off_rt.as_ref(), self.off_staging.as_ref())
            else {
                return Err(windows::core::Error::from(windows::Win32::Foundation::E_FAIL));
            };
            let bd_srv = self.blurred_srv.clone().or_else(|| self.raw_bd_srv.clone());
            let bd_size = if self.blurred_srv.is_some() {
                self.blurred_size
            } else {
                self.raw_bd_size
            };
            unsafe {
                let t_sub = Instant::now();
                execute_draw(
                    dev,
                    ctx,
                    pipe,
                    &mut self.tex_cache,
                    &rt.rtv,
                    (w, h),
                    bd_srv,
                    bd_size,
                    draw,
                    opts,
                )?;
                ctx.OMSetRenderTargets(None, None);
                let submit_ms = t_sub.elapsed().as_secs_f64() * 1000.0;

                let t_rb = Instant::now();
                ctx.CopyResource(staging, &rt.tex);
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                ctx.Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
                let row_bytes = w as usize * 4;
                let mut out = vec![0u8; row_bytes * h as usize];
                let src_base = mapped.pData as *const u8;
                let pitch = mapped.RowPitch as usize;
                for y in 0..h as usize {
                    std::ptr::copy_nonoverlapping(
                        src_base.add(y * pitch),
                        out.as_mut_ptr().add(y * row_bytes),
                        row_bytes,
                    );
                }
                ctx.Unmap(staging, 0);
                let readback_ms = t_rb.elapsed().as_secs_f64() * 1000.0;
                let pm = IntSize::from_wh(w, h)
                    .and_then(|sz| Pixmap::from_vec(out, sz))
                    .ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?;
                Ok((pm, submit_ms, readback_ms))
            }
        })
        .ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?;

        if stale {
            self.invalidate_gpu_resources();
            return self.render_offscreen_timed(draw, opts, w, h);
        }
        let (pm, submit_ms, readback_ms) = pix_res?;
        let cpu_us = t0.elapsed().as_micros() as u64;
        self.tex_cache.end_frame();
        record_telemetry(&self.name, cpu_us, (w, h), self.tex_cache.len());
        Ok((pm, submit_ms, readback_ms))
    }

    /// Write a premultiplied BGRA `Pixmap` (such as offscreen GPU readback) to a PNG file via WIC.
    pub fn write_png(pm: &Pixmap, path: &std::path::Path) -> bool {
        let (w, h) = (pm.width(), pm.height());
        if w == 0 || h == 0 {
            return false;
        }
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        unsafe {
            let com_ok = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
            let res = (|| -> windows::core::Result<()> {
                let factory: IWICImagingFactory =
                    CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
                let stream = factory.CreateStream()?;
                let wide: Vec<u16> = path.as_os_str().to_string_lossy().encode_utf16().chain(Some(0)).collect();
                stream.InitializeFromFilename(PCWSTR(wide.as_ptr()), GENERIC_WRITE.0)?;

                let encoder = factory.CreateEncoder(&GUID_ContainerFormatPng, std::ptr::null())?;
                encoder.Initialize(&stream, WICBitmapEncoderNoCache)?;

                let mut frame = None;
                let mut props = None;
                encoder.CreateNewFrame(&mut frame, &mut props)?;
                let frame = frame.ok_or_else(windows::core::Error::from_win32)?;
                frame.Initialize(props.as_ref())?;
                frame.SetSize(w, h)?;

                let mut fmt = GUID_WICPixelFormat32bppPBGRA;
                frame.SetPixelFormat(&mut fmt)?;
                if fmt == GUID_WICPixelFormat32bppPBGRA {
                    frame.WritePixels(h, w * 4, pm.data())?;
                } else {
                    let mut fmt32 = GUID_WICPixelFormat32bppBGRA;
                    frame.SetPixelFormat(&mut fmt32)?;
                    let mut straight = vec![0u8; pm.data().len()];
                    for (d, s) in straight.chunks_exact_mut(4).zip(pm.data().chunks_exact(4)) {
                        let a = s[3] as u32;
                        if a == 0 {
                            d.fill(0);
                        } else if a == 255 {
                            d.copy_from_slice(s);
                        } else {
                            d[0] = ((s[0] as u32 * 255) / a).min(255) as u8;
                            d[1] = ((s[1] as u32 * 255) / a).min(255) as u8;
                            d[2] = ((s[2] as u32 * 255) / a).min(255) as u8;
                            d[3] = a as u8;
                        }
                    }
                    frame.WritePixels(h, w * 4, &straight)?;
                }
                frame.Commit()?;
                encoder.Commit()?;
                Ok(())
            })();
            if com_ok {
                CoUninitialize();
            }
            res.is_ok()
        }
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn execute_draw(
    dev: &ID3D11Device,
    ctx: &ID3D11DeviceContext,
    pipe: &Pipeline,
    tex_cache: &mut TexCache,
    rtv: &ID3D11RenderTargetView,
    size: (u32, u32),
    bd_srv: Option<ID3D11ShaderResourceView>,
    bd_size: (u32, u32),
    draw: &GpuDrawList,
    opts: FrameOpts,
) -> windows::core::Result<()> {
    let win_size = [size.0.max(1) as f32, size.1.max(1) as f32];
    let has_backdrop = if bd_srv.is_some() { 1.0 } else { 0.0 };
    let bd_xform = if opts.bd_xform[2] > 0.0 && opts.bd_xform[3] > 0.0 {
        opts.bd_xform
    } else if bd_size.0 > 0 && bd_size.1 > 0 {
        [0.0, 0.0, 1.0 / bd_size.0 as f32, 1.0 / bd_size.1 as f32]
    } else {
        [0.0, 0.0, 1.0 / win_size[0], 1.0 / win_size[1]]
    };

    let vp = D3D11_VIEWPORT {
        TopLeftX: 0.0,
        TopLeftY: 0.0,
        Width: win_size[0],
        Height: win_size[1],
        MinDepth: 0.0,
        MaxDepth: 1.0,
    };
    ctx.OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
    ctx.RSSetViewports(Some(&[vp]));
    ctx.RSSetState(&pipe.raster);
    ctx.OMSetBlendState(&pipe.blend, None, u32::MAX);
    ctx.ClearRenderTargetView(rtv, &opts.clear_color);
    ctx.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
    ctx.PSSetSamplers(0, Some(&[Some(pipe.sampler.clone()), Some(pipe.sampler_point.clone())]));

    // Upload Pass 2 vertices once if any exist
    let mut active_vbuf: Option<ID3D11Buffer> = None;
    if !draw.verts.is_empty() {
        let needed_quads = draw.verts.len().div_ceil(6);
        let vbuf = pipe.ensure_vbuf(dev, needed_quads)?;
        let mut vm = D3D11_MAPPED_SUBRESOURCE::default();
        ctx.Map(&vbuf, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut vm))?;
        std::ptr::copy_nonoverlapping(draw.verts.as_ptr(), vm.pData as *mut UiVertex, draw.verts.len());
        ctx.Unmap(&vbuf, 0);
        active_vbuf = Some(vbuf);

        let mut ucb = D3D11_MAPPED_SUBRESOURCE::default();
        ctx.Map(&pipe.ui_cb, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut ucb))?;
        *(ucb.pData as *mut UiCB) = UiCB {
            win_size,
            anchor: opts.anchor,
            scale: opts.scale,
            opacity: opts.opacity,
            pad: [0.0; 2],
            snip_rect: opts.snip_rect,
        };
        ctx.Unmap(&pipe.ui_cb, 0);
    }

    #[derive(PartialEq, Eq)]
    enum BoundPass {
        None,
        Plate,
        Ui,
        ClearType,
    }
    let mut bound = BoundPass::None;
    let mut bound_srv_key: Option<u64> = None;

    for &cmd in &draw.cmds {
        match cmd {
            DrawCmd::Plate { index } => {
                let p = &draw.plates[index];
                if p.alpha <= 0.001 || opts.opacity <= 0.001 {
                    continue;
                }
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                ctx.Map(&pipe.plate_cb, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped))?;
                *(mapped.pData as *mut PlateCB) = PlateCB {
                    win_size,
                    plate_pos: [p.rect[0], p.rect[1]],
                    plate_size: [p.rect[2], p.rect[3]],
                    plate_radius: p.radius,
                    dpi: p.dpi,
                    tint_rgba: p.tint_rgba,
                    lens_pos: p.lens_pos,
                    lens_radius: p.lens_radius,
                    lens_alpha: p.lens_alpha,
                    bd_xform,
                    anchor: opts.anchor,
                    scale: opts.scale,
                    opacity: p.alpha * opts.opacity,
                    style: (p.style as u32) as f32,
                    has_backdrop,
                    solid_mix: p.solid_mix,
                    bevel_band: p.bevel_band,
                    shadow_alpha: p.shadow_alpha,
                    shadow_radius: p.shadow_radius,
                    shadow_drop: p.shadow_drop,
                    rim_alpha: p.rim_alpha,
                    clip_rect: p.clip_rect,
                    clip_fade: p.clip_fade,
                    snip_rect: p.snip_rect,
                    lens_color: p.lens_color,
                };
                ctx.Unmap(&pipe.plate_cb, 0);

                if bound != BoundPass::Plate {
                    if bound == BoundPass::ClearType {
                        ctx.OMSetBlendState(&pipe.blend, None, u32::MAX);
                    }
                    ctx.IASetInputLayout(None);
                    ctx.VSSetShader(&pipe.vs_plate, None);
                    ctx.PSSetShader(&pipe.ps_plate, None);
                    ctx.VSSetConstantBuffers(0, Some(&[Some(pipe.plate_cb.clone())]));
                    ctx.PSSetConstantBuffers(0, Some(&[Some(pipe.plate_cb.clone())]));
                    ctx.PSSetShaderResources(0, Some(&[bd_srv.clone()]));
                    bound = BoundPass::Plate;
                    bound_srv_key = None;
                }
                ctx.Draw(6, 0);
            }
            DrawCmd::Solid { start, count } => {
                if bound != BoundPass::Ui {
                    let Some(vb) = active_vbuf.as_ref() else { continue };
                    if bound == BoundPass::ClearType {
                        ctx.OMSetBlendState(&pipe.blend, None, u32::MAX);
                    }
                    if bound != BoundPass::ClearType {
                        let stride = size_of::<UiVertex>() as u32;
                        let offset = 0u32;
                        ctx.IASetInputLayout(&pipe.layout);
                        ctx.IASetVertexBuffers(0, 1, Some(&Some(vb.clone())), Some(&stride), Some(&offset));
                        ctx.VSSetShader(&pipe.vs_ui, None);
                        ctx.VSSetConstantBuffers(1, Some(&[Some(pipe.ui_cb.clone())]));
                        ctx.PSSetConstantBuffers(1, Some(&[Some(pipe.ui_cb.clone())]));
                    }
                    ctx.PSSetShader(&pipe.ps_ui, None);
                    bound = BoundPass::Ui;
                }
                if bound_srv_key.is_some() {
                    ctx.PSSetShaderResources(0, Some(&[None]));
                    bound_srv_key = None;
                }
                ctx.Draw(count, start);
            }
            DrawCmd::Textured { key, start, count } => {
                let Some(srv) = tex_cache.get_srv(key) else {
                    continue;
                };
                if bound != BoundPass::Ui {
                    let Some(vb) = active_vbuf.as_ref() else { continue };
                    if bound == BoundPass::ClearType {
                        ctx.OMSetBlendState(&pipe.blend, None, u32::MAX);
                    }
                    if bound != BoundPass::ClearType {
                        let stride = size_of::<UiVertex>() as u32;
                        let offset = 0u32;
                        ctx.IASetInputLayout(&pipe.layout);
                        ctx.IASetVertexBuffers(0, 1, Some(&Some(vb.clone())), Some(&stride), Some(&offset));
                        ctx.VSSetShader(&pipe.vs_ui, None);
                        ctx.VSSetConstantBuffers(1, Some(&[Some(pipe.ui_cb.clone())]));
                        ctx.PSSetConstantBuffers(1, Some(&[Some(pipe.ui_cb.clone())]));
                    }
                    ctx.PSSetShader(&pipe.ps_ui, None);
                    bound = BoundPass::Ui;
                }
                if bound_srv_key != Some(key) {
                    ctx.PSSetShaderResources(0, Some(&[Some(srv)]));
                    bound_srv_key = Some(key);
                }
                ctx.Draw(count, start);
            }
            DrawCmd::ClearType { key, start, count } => {
                let Some(srv) = tex_cache.get_srv(key) else {
                    continue;
                };
                // During panel open/close fade (opts.opacity < 1.0), fall back to Mode 7 grayscale
                // blending (already encoded in vertex extra.x = 7.0) so subpixel blend never bleeds
                // over translucent destination pixels.
                let use_ct = opts.opacity >= 0.999;
                let want = if use_ct { BoundPass::ClearType } else { BoundPass::Ui };
                if bound != want {
                    let Some(vb) = active_vbuf.as_ref() else { continue };
                    if bound == BoundPass::ClearType && want == BoundPass::Ui {
                        ctx.OMSetBlendState(&pipe.blend, None, u32::MAX);
                    }
                    if bound != BoundPass::Ui && bound != BoundPass::ClearType {
                        let stride = size_of::<UiVertex>() as u32;
                        let offset = 0u32;
                        ctx.IASetInputLayout(&pipe.layout);
                        ctx.IASetVertexBuffers(0, 1, Some(&Some(vb.clone())), Some(&stride), Some(&offset));
                        ctx.VSSetShader(&pipe.vs_ui, None);
                        ctx.VSSetConstantBuffers(1, Some(&[Some(pipe.ui_cb.clone())]));
                        ctx.PSSetConstantBuffers(1, Some(&[Some(pipe.ui_cb.clone())]));
                    }
                    if use_ct {
                        ctx.PSSetShader(&pipe.ps_ui_ct, None);
                        ctx.OMSetBlendState(&pipe.cleartype_blend, None, u32::MAX);
                    } else {
                        ctx.PSSetShader(&pipe.ps_ui, None);
                    }
                    bound = want;
                }
                if bound_srv_key != Some(key) {
                    ctx.PSSetShaderResources(0, Some(&[Some(srv)]));
                    bound_srv_key = Some(key);
                }
                ctx.Draw(count, start);
            }
        }
    }
    if bound == BoundPass::ClearType {
        ctx.OMSetBlendState(&pipe.blend, None, u32::MAX);
    }

    ctx.PSSetShaderResources(0, Some(&[None]));
    let _ = null_mut::<u8>();
    Ok(())
}

// ------------------------------------------------------------------ Automated Unit & D3D11 Tests

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn draw_list_batches_and_nested_offset_clip_stack() {
        let mut dl = GpuDrawList::new();
        dl.push_plate(PlateSpec {
            rect: [10.0, 10.0, 200.0, 120.0],
            style: PlateStyle::ClearLight,
            ..Default::default()
        });
        // Two consecutive solid primitives merge into 1 batch
        dl.push_rrect(20.0, 20.0, 60.0, 24.0, 8.0, [1.0, 0.0, 0.0, 1.0]);
        dl.push_circle(90.0, 32.0, 10.0, [0.0, 1.0, 0.0, 1.0]);
        assert_eq!(dl.plate_count(), 1);
        assert_eq!(dl.batch_count(), 2); // 1 Plate + 1 merged Solid

        // Nested clip & offset (mirrors badges.rs swipe_card_ret inside scroll viewport)
        dl.push_clip_fade([10.0, 40.0, 180.0, 80.0], [8.0, 8.0, 0.0, 0.0]);
        dl.push_offset(-15.0, 5.0);
        dl.push_clip_fade([0.0, 50.0, 200.0, 40.0], [0.0, 0.0, 0.0, 0.0]);
        let (cr, cf) = dl.clip();
        assert_eq!(cr, [10.0, 55.0, 185.0, 95.0]);
        assert_eq!(cf, [0.0, 0.0, 0.0, 0.0]);

        // Textured quads with identical key batch together
        dl.push_textured_quad(42, 20.0, 55.0, 32.0, 32.0, [1.0; 4], 0.0);
        dl.push_textured_quad(42, 60.0, 55.0, 32.0, 32.0, [1.0; 4], 0.0);
        // Completely clipped quad is culled
        dl.push_rrect(250.0, 55.0, 20.0, 20.0, 4.0, [1.0; 4]);
        dl.pop_clip_fade();
        dl.pop_offset();
        dl.pop_clip_fade();

        assert_eq!(dl.vertex_count(), 4 * 6);
        assert_eq!(dl.batch_count(), 3); // Plate + Solid + Textured(42)

        // Reuse clears without dropping capacity
        let cap_before = dl.verts.capacity();
        dl.clear();
        assert_eq!(dl.vertex_count(), 0);
        assert_eq!(dl.batch_count(), 0);
        assert_eq!(dl.verts.capacity(), cap_before);
    }

    #[test]
    fn lru_cache_evicts_at_max_ui_tex() {
        let mut surf = GpuSurface::new_offscreen("LruTest", 32, 32).expect("LruTest");
        surf.tex_cache = TexCache::new(6);
        let mut pm = Pixmap::new(4, 4).unwrap();
        pm.fill(tiny_skia::Color::from_rgba8(100, 140, 220, 255));
        for k in 0..6u64 {
            assert!(surf.ensure_texture(k, &pm, false));
            surf.tex_cache.end_frame();
        }
        assert_eq!(surf.cached_textures_len(), 6);
        // Touch key 0 so key 1 becomes tail (least recently used)
        assert!(surf.ensure_texture(0, &pm, false));
        surf.tex_cache.end_frame();
        assert!(surf.ensure_texture(6, &pm, false));
        assert!(surf.has_texture(0));
        assert!(!surf.has_texture(1));
        assert!(surf.has_texture(6));
        assert_eq!(surf.cached_textures_len(), 6);
    }

    #[test]
    fn gpu_offscreen_blur_glass_primitives_and_telemetry() {
        let before_frames = snapshot_telemetry()
            .into_iter()
            .find(|t| t.name == "TestSurface")
            .map_or(0, |t| t.frames_presented);
        let mut surf = GpuSurface::new_offscreen("TestSurface", 160, 120).expect("GpuSurface::new_offscreen");

        // 1. Upload synthetic gradient backdrop & run Pass 0 GPU blur
        let mut bd = Pixmap::new(160, 120).unwrap();
        for y in 0..120u32 {
            for x in 0..160u32 {
                let o = ((y * 160 + x) * 4) as usize;
                let d = bd.data_mut();
                d[o] = ((x * 255) / 160) as u8;
                d[o + 1] = ((y * 255) / 120) as u8;
                d[o + 2] = 200;
                d[o + 3] = 255;
            }
        }
        assert!(surf.upload_backdrop(101, &bd));
        assert!(surf.blur_backdrop(10.0, true));

        // 2. Upload a mipmapped icon texture into TexCache
        let mut icon = Pixmap::new(64, 64).unwrap();
        icon.fill(tiny_skia::Color::from_rgba8(240, 120, 40, 255));
        let icon_key = premul_pixmap_key(&icon, 7);
        assert!(surf.ensure_texture(icon_key, &icon, true));
        assert!(surf.has_texture(icon_key));

        // 3. Build draw list with Pass 1 glass plate + Pass 2 SDF primitives + textured icon + clip-fade
        let mut dl = GpuDrawList::new();
        dl.push_plate(PlateSpec {
            rect: [32.0, 24.0, 96.0, 72.0],
            radius: 18.0,
            dpi: 1.0,
            style: PlateStyle::ClearDark,
            shadow_alpha: 0.4,
            shadow_radius: 5.0,
            shadow_drop: 2.0,
            ..Default::default()
        });
        dl.push_rrect(40.0, 32.0, 48.0, 24.0, 12.0, [0.04, 0.52, 1.0, 1.0]);
        dl.push_line(40.0, 62.0, 120.0, 62.0, 2.0, [1.0, 1.0, 1.0, 0.85]);
        dl.push_clip_fade([40.0, 66.0, 80.0, 24.0], [4.0, 4.0, 0.0, 0.0]);
        dl.push_textured_quad(icon_key, 44.0, 68.0, 20.0, 20.0, [1.0, 1.0, 1.0, 1.0], 0.0);
        dl.pop_clip_fade();

        let pm = surf
            .render_offscreen(&mut dl, FrameOpts::default(), 160, 120)
            .expect("render_offscreen");
        assert_eq!((pm.width(), pm.height()), (160, 120));

        // Verify valid premultiplied alpha across every pixel and non-empty center/corner output
        assert!(pm.data().chunks_exact(4).all(|c| c[..3].iter().all(|&v| v <= c[3])));
        let center = &pm.data()[((44 * 160 + 60) * 4) as usize..][..4];
        assert!(center[3] > 200, "expected opaque center pixel, got {:?}", center);
        let corner = &pm.data()[0..4];
        assert_eq!(corner[3], 0, "expected transparent outer corner, got {:?}", corner);

        // Verify telemetry
        let snap = snapshot_telemetry();
        let entry = snap.iter().find(|t| t.name == "TestSurface").expect("telemetry entry");
        assert_eq!(entry.backend, "d3d11_dcomp");
        assert!(entry.frames_presented > before_frames);
        assert_eq!(entry.size_px, (160, 120));
        assert_eq!(entry.cached_textures, 1);
    }

    #[test]
    fn gpu_snip_shader_dims_outside_and_keeps_1to1_inside() {
        let mut surf = GpuSurface::new_offscreen("TestSnip", 64, 64).expect("GpuSurface::new_offscreen");
        let mut raw = vec![0u8; 64 * 64 * 4];
        for px in raw.chunks_exact_mut(4) {
            px.copy_from_slice(&[200, 200, 200, 255]);
        }
        let tiles = surf.upload_tiled_bgra(999, 64, 64, &raw, 32);
        assert_eq!(tiles.len(), 4);

        let mut dl = GpuDrawList::new();
        for (key, x, y, w, h) in tiles {
            dl.push_snip_quad(key, x, y, w, h, 132.0 / 256.0);
        }
        let opts = FrameOpts {
            snip_rect: [16.0, 16.0, 48.0, 48.0],
            ..Default::default()
        };
        let pm = surf.render_offscreen(&mut dl, opts, 64, 64).unwrap();
        let inside = &pm.data()[((32 * 64 + 32) * 4) as usize..][..4];
        let outside = &pm.data()[((4 * 64 + 4) * 4) as usize..][..4];
        assert_eq!(inside[0], 200);
        assert!(outside[0] < 120 && outside[0] > 90, "expected dimmed pixel, got {:?}", outside);
    }

    #[test]
    fn shared_pipeline_capped_mips_and_dynamic_vbuf_growth() {
        let mut s1 = GpuSurface::new_offscreen("ShareA", 64, 64).expect("ShareA");
        let s2 = GpuSurface::new_offscreen("ShareB", 64, 64).expect("ShareB");
        assert!(Arc::ptr_eq(s1.pipe.as_ref().unwrap(), s2.pipe.as_ref().unwrap()));

        let mut icon = Pixmap::new(96, 96).unwrap();
        icon.fill(tiny_skia::Color::from_rgba8(60, 140, 220, 255));
        assert!(s1.ensure_texture(12345, &icon, true));
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe {
            s1.tex_cache.map.get(&12345).unwrap().tex.GetDesc(&mut desc);
        }
        assert_eq!(desc.MipLevels, 32 - 96u32.leading_zeros());

        // Exceed INITIAL_VBUF_QUADS (256) and verify dynamic growth renders cleanly
        let mut dl = GpuDrawList::new();
        for i in 0..320 {
            let x = (i % 20) as f32 * 3.0;
            let y = (i / 20) as f32 * 3.0;
            dl.push_rrect(x, y, 2.5, 2.5, 0.5, [0.2, 0.8, 0.4, 1.0]);
        }
        assert!(dl.vertex_count() / 6 > INITIAL_VBUF_QUADS);
        let pm = s1.render_offscreen(&mut dl, FrameOpts::default(), 64, 64).unwrap();
        assert!(pm.data()[3] > 0);

        s1.release_transient();
        assert_eq!(s1.cached_textures_len(), 0);
        assert_eq!(s1.size(), (0, 0));

        let gen_before = s1.generation();
        s1.invalidate_gpu_resources();
        assert_eq!(s1.generation(), gen_before + 1);
    }

    #[test]
    fn nested_clip_fade_preserves_parent_scroll_fade_band() {
        let mut dl = GpuDrawList::new();
        // Scroll viewport [0, 40..440] with 18px top and bottom fades
        dl.push_clip_fade([0.0, 40.0, 340.0, 400.0], [18.0, 18.0, 0.0, 0.0]);

        // Case 1: Child swipe clip starts inside the top 18px fade band (y = 48..128)
        dl.push_clip_fade([0.0, 48.0, 340.0, 80.0], [0.0; 4]);
        let (cr1, cf1) = dl.clip();
        assert_eq!(cr1, [0.0, 48.0, 340.0, 128.0]);
        assert!((cf1[0] - 10.0).abs() < 1e-4, "expected 10px remaining top fade, got {:?}", cf1);
        assert_eq!(cf1[1], 0.0);
        dl.pop_clip_fade();

        // Case 2: Child swipe clip ends inside the bottom 18px fade band (y = 350..432)
        dl.push_clip_fade([0.0, 350.0, 340.0, 82.0], [0.0; 4]);
        let (cr2, cf2) = dl.clip();
        assert_eq!(cr2, [0.0, 350.0, 340.0, 432.0]);
        assert_eq!(cf2[0], 0.0);
        assert!((cf2[1] - 10.0).abs() < 1e-4, "expected 10px remaining bottom fade, got {:?}", cf2);
        dl.pop_clip_fade();

        dl.pop_clip_fade();
    }

    #[test]
    fn tex_cache_never_evicts_same_frame_textures_before_render() {
        let mut surf = GpuSurface::new_offscreen("PinTest", 160, 160).expect("PinTest");
        surf.tex_cache = TexCache::new(4);
        let mut dl = GpuDrawList::new();
        for i in 0..8u64 {
            let mut pm = Pixmap::new(8, 8).unwrap();
            pm.fill(tiny_skia::Color::from_rgba8(20 + i as u8 * 25, 180, 240, 255));
            assert!(surf.ensure_texture(1000 + i, &pm, false));
            dl.push_crisp_quad(1000 + i, (i as f32) * 16.0, 8.0, 8.0, 8.0, [1.0; 4]);
        }
        // All 8 textures stay resident until render_offscreen consumes them
        assert_eq!(surf.cached_textures_len(), 8);
        let pm = surf.render_offscreen(&mut dl, FrameOpts::default(), 160, 160).unwrap();
        // Verify the very first texture (key 1000 at x=4, y=12) was NOT evicted mid-frame
        let first_px = &pm.data()[((12 * 160 + 4) * 4) as usize..][..4];
        assert!(first_px[3] > 240, "first texture in burst frame vanished: {:?}", first_px);
        // After end_frame(), excess textures are reclaimed back down to cap (4)
        assert_eq!(surf.cached_textures_len(), 4);
    }

    #[test]
    fn cleartype_premultiplied_and_translucent_fallback_valid() {
        let mut surf = GpuSurface::new_offscreen("CtPremulTest", 120, 48).expect("CtPremulTest");
        // Synthetic subpixel mask with high R-vs-B separation
        let mut mask = vec![0u8; 32 * 16 * 4];
        for px in mask.chunks_exact_mut(4) {
            px.copy_from_slice(&[20, 128, 250, 130]); // B=20, G=128, R=250, Gray=130
        }
        assert!(surf.ensure_texture_rgba(777, 32, 16, &mask, false));
        let mut dl = GpuDrawList::new();
        // Translucent destination (alpha = 0.5) + ClearType quad: must stay premultiplied (rgb <= a)
        dl.push_rrect(0.0, 0.0, 120.0, 48.0, 0.0, [0.12, 0.12, 0.12, 0.5]);
        dl.push_cleartype_text(777, 10.0, 10.0, 32.0, 16.0, [1.0, 1.0, 1.0, 1.0]);
        // Clip-faded ClearType quad automatically routes to grayscale Mode 7
        dl.push_clip_fade([50.0, 0.0, 60.0, 48.0], [0.0, 0.0, 12.0, 0.0]);
        dl.push_cleartype_text(777, 52.0, 10.0, 32.0, 16.0, [1.0, 1.0, 1.0, 1.0]);
        dl.pop_clip_fade();
        for op in [1.0f32, 0.45] {
            let pm = surf.render_offscreen(&mut dl, FrameOpts { opacity: op, ..Default::default() }, 120, 48).unwrap();
            assert!(
                pm.data().chunks_exact(4).all(|c| c[..3].iter().all(|&v| v <= c[3])),
                "premultiplied alpha violation at opacity={op}"
            );
        }
    }
}
