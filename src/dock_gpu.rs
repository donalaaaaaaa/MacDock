//! Native Direct3D 11 + DirectComposition GPU Renderer for MacDock.
//!
//! Replaces ~10 ms/frame CPU software rendering + `UpdateLayeredWindow` with a 2-pass GPU pipeline:
//!   Pass 1: Analytical Liquid Glass dock plate (SDF + drop shadow + edge chromatic refraction + cursor moving lens).
//!   Pass 2: Batched hardware-mipmapped icons + analytical SDF dots/badges/separators/tooltip pills + contact glows.
//!
//! Zero per-frame CPU pixel clearing, zero GDI DIB blits, zero `UpdateLayeredWindow`.
//! Typical frame cost: < 0.05 ms CPU, < 0.15 ms GPU — locked 120/144/240/360 Hz.

use std::collections::HashMap;
use std::mem::size_of;
use std::path::Path;
use std::time::Instant;

use tiny_skia::{IntSize, Pixmap};
use windows::core::{s, w, Interface};
#[cfg(not(dock_embedded))]
use windows::core::PCSTR;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, WPARAM};
#[cfg(not(dock_embedded))]
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::DirectComposition::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;

const FMT: DXGI_FORMAT = DXGI_FORMAT_B8G8R8A8_UNORM;
const INITIAL_QUADS: usize = 512;
const MAX_TEX_CACHE: usize = 256;

#[cfg(not(dock_embedded))]
const SHADER: &str = include_str!("dock.hlsl");

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct PlateUniforms {
    pub win_size: [f32; 2],
    pub plate_pos: [f32; 2],
    pub plate_size: [f32; 2],
    pub plate_radius: f32,
    pub dpi: f32,
    pub tint_rgba: [f32; 4],
    pub lens_pos: [f32; 2],
    pub lens_power: f32,
    pub plate_alpha: f32,
    pub bd_xform: [f32; 4],
    pub has_backdrop: f32,
    pub dark_mode: f32,
    pub vertical: f32,
    pub pad0: f32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct SpriteCB {
    win_size: [f32; 2],
    pad: [f32; 2],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct SpriteVertex {
    pos: [f32; 2],
    uv: [f32; 2],
    color: [f32; 4],
    params: [f32; 4],
    extra: [f32; 4],
}

enum DrawBatch {
    /// Analytical SDF primitive or contact glow (no texture bound).
    Solid { start: u32, count: u32 },
    /// Mipmapped textured quad (icon, badge text, tooltip text).
    Textured { key: usize, start: u32, count: u32 },
}

struct CachedTex {
    srv: ID3D11ShaderResourceView,
    tex: ID3D11Texture2D,
    w: u32,
    h: u32,
    mipmap: bool,
    pinned_frame: u64,
    prev: Option<usize>,
    next: Option<usize>,
}

/// GPU-accelerated Direct3D 11 + DirectComposition presenter for a single Dock window.
/// Owns a dedicated click-through visual window (`WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOREDIRECTIONBITMAP`)
/// so transparent headroom (shadows, tooltips, bounce) never intercepts cross-process mouse input.
pub struct DockGpu {
    vis_hwnd: HWND,
    dev: ID3D11Device,
    swap: IDXGISwapChain1,
    dcomp: IDCompositionDevice,
    _target: IDCompositionTarget,
    _visual: IDCompositionVisual,
    rtv: Option<ID3D11RenderTargetView>,
    size: (u32, u32),

    // Shaders & pipeline states
    vs_plate: ID3D11VertexShader,
    ps_plate: ID3D11PixelShader,
    vs_sprite: ID3D11VertexShader,
    ps_sprite: ID3D11PixelShader,
    layout: ID3D11InputLayout,
    plate_cb: ID3D11Buffer,
    sprite_cb: ID3D11Buffer,
    vbuf: ID3D11Buffer,
    vbuf_cap_verts: usize,
    sampler: ID3D11SamplerState,
    raster: ID3D11RasterizerState,
    blend: ID3D11BlendState,

    // Backdrop texture (persistent D3D11_USAGE_DEFAULT reused via UpdateSubresource when dimensions match)
    backdrop_tex: Option<ID3D11Texture2D>,
    backdrop_srv: Option<ID3D11ShaderResourceView>,
    backdrop_size: (u32, u32),
    backdrop_tag: (u64, usize),

    // Bounded O(1) LRU cached icon & text GPU textures (with same-frame pinning)
    textures: HashMap<usize, CachedTex>,
    lru_head: Option<usize>,
    lru_tail: Option<usize>,
    frame_id: u64,

    // Reused per-frame batch buffers (zero per-frame heap allocations)
    verts: Vec<SpriteVertex>,
    batches: Vec<DrawBatch>,
}

#[cfg(not(dock_embedded))]
fn compile(entry: PCSTR, target: PCSTR) -> windows::core::Result<Vec<u8>> {
    unsafe {
        let mut code = None;
        let mut err = None;
        D3DCompile(
            SHADER.as_ptr() as _,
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
        Ok(std::slice::from_raw_parts(b.GetBufferPointer() as *const u8, b.GetBufferSize()).to_vec())
    }
}

unsafe extern "system" fn vis_wndproc(h: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        _ => DefWindowProcW(h, msg, w, l),
    }
}

fn create_visual_window() -> windows::core::Result<HWND> {
    unsafe {
        let hinst = GetModuleHandleW(None)?;
        let class = w!("MacDockGpuVisual");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(vis_wndproc),
            hInstance: hinst.into(),
            lpszClassName: class,
            ..Default::default()
        };
        RegisterClassW(&wc);
        let hwnd = CreateWindowExW(
            WS_EX_NOREDIRECTIONBITMAP
                | WS_EX_LAYERED
                | WS_EX_TRANSPARENT
                | WS_EX_TOOLWINDOW
                | WS_EX_TOPMOST
                | WS_EX_NOACTIVATE,
            class,
            w!("MacDock Visual"),
            WS_POPUP,
            0,
            0,
            1,
            1,
            HWND::default(),
            HMENU::default(),
            hinst,
            None,
        )?;
        let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA);
        Ok(hwnd)
    }
}

impl Drop for DockGpu {
    fn drop(&mut self) {
        if !self.vis_hwnd.0.is_null() {
            unsafe {
                let _ = DestroyWindow(self.vis_hwnd);
            }
            self.vis_hwnd = HWND::default();
        }
    }
}

impl DockGpu {
    pub fn new() -> windows::core::Result<Self> {
        let vis_hwnd = create_visual_window()?;
        match unsafe { Self::build(vis_hwnd) } {
            Ok(g) => Ok(g),
            Err(e) => {
                unsafe {
                    let _ = DestroyWindow(vis_hwnd);
                }
                Err(e)
            }
        }
    }

    unsafe fn build(vis_hwnd: HWND) -> windows::core::Result<Self> {
        crate::gfx::with_d3d(|dev, _ctx| unsafe {
            let dxgi: IDXGIDevice = dev.cast()?;
            let factory: IDXGIFactory2 = dxgi.GetAdapter()?.GetParent()?;
            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: 16,
                Height: 16,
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
            let dcomp: IDCompositionDevice = DCompositionCreateDevice(&dxgi)?;
            let target = dcomp.CreateTargetForHwnd(vis_hwnd, true)?;
            let visual = dcomp.CreateVisual()?;
            visual.SetContent(&swap)?;
            target.SetRoot(&visual)?;
            dcomp.Commit()?;

            #[cfg(dock_embedded)]
            let (vp_b, pp_b, vs_b, ps_b): (&[u8], &[u8], &[u8], &[u8]) = (
                include_bytes!(concat!(env!("OUT_DIR"), "/dock_plate.vs")),
                include_bytes!(concat!(env!("OUT_DIR"), "/dock_plate.ps")),
                include_bytes!(concat!(env!("OUT_DIR"), "/dock_sprite.vs")),
                include_bytes!(concat!(env!("OUT_DIR"), "/dock_sprite.ps")),
            );
            #[cfg(not(dock_embedded))]
            let (vp_v, pp_v, vs_v, ps_v) = (
                compile(s!("vs_plate"), s!("vs_4_0"))?,
                compile(s!("ps_plate"), s!("ps_4_0"))?,
                compile(s!("vs_sprite"), s!("vs_4_0"))?,
                compile(s!("ps_sprite"), s!("ps_4_0"))?,
            );
            #[cfg(not(dock_embedded))]
            let (vp_b, pp_b, vs_b, ps_b): (&[u8], &[u8], &[u8], &[u8]) = (&vp_v, &pp_v, &vs_v, &ps_v);

            let (mut vs_plate, mut ps_plate, mut vs_sprite, mut ps_sprite) = (None, None, None, None);
            dev.CreateVertexShader(vp_b, None, Some(&mut vs_plate))?;
            dev.CreatePixelShader(pp_b, None, Some(&mut ps_plate))?;
            dev.CreateVertexShader(vs_b, None, Some(&mut vs_sprite))?;
            dev.CreatePixelShader(ps_b, None, Some(&mut ps_sprite))?;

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
                    Format: DXGI_FORMAT_R32G32B32A32_FLOAT,
                    AlignedByteOffset: 16,
                    InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA,
                    ..Default::default()
                },
                D3D11_INPUT_ELEMENT_DESC {
                    SemanticName: s!("TEXCOORD"),
                    SemanticIndex: 1,
                    Format: DXGI_FORMAT_R32G32B32A32_FLOAT,
                    AlignedByteOffset: 32,
                    InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA,
                    ..Default::default()
                },
                D3D11_INPUT_ELEMENT_DESC {
                    SemanticName: s!("TEXCOORD"),
                    SemanticIndex: 2,
                    Format: DXGI_FORMAT_R32G32B32A32_FLOAT,
                    AlignedByteOffset: 48,
                    InputSlotClass: D3D11_INPUT_PER_VERTEX_DATA,
                    ..Default::default()
                },
            ];
            let mut layout = None;
            dev.CreateInputLayout(&elems, vs_b, Some(&mut layout))?;

            let mut plate_cb = None;
            dev.CreateBuffer(
                &D3D11_BUFFER_DESC {
                    ByteWidth: size_of::<PlateUniforms>() as u32,
                    Usage: D3D11_USAGE_DYNAMIC,
                    BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                    CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                    ..Default::default()
                },
                None,
                Some(&mut plate_cb),
            )?;

            let mut sprite_cb = None;
            dev.CreateBuffer(
                &D3D11_BUFFER_DESC {
                    ByteWidth: size_of::<SpriteCB>() as u32,
                    Usage: D3D11_USAGE_DYNAMIC,
                    BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                    CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                    ..Default::default()
                },
                None,
                Some(&mut sprite_cb),
            )?;

            let mut vbuf = None;
            dev.CreateBuffer(
                &D3D11_BUFFER_DESC {
                    ByteWidth: (INITIAL_QUADS * 6 * size_of::<SpriteVertex>()) as u32,
                    Usage: D3D11_USAGE_DYNAMIC,
                    BindFlags: D3D11_BIND_VERTEX_BUFFER.0 as u32,
                    CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                    ..Default::default()
                },
                None,
                Some(&mut vbuf),
            )?;

            let mut sampler = None;
            dev.CreateSamplerState(
                &D3D11_SAMPLER_DESC {
                    Filter: D3D11_FILTER_ANISOTROPIC,
                    AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                    MipLODBias: -0.4,
                    MaxAnisotropy: 4,
                    MaxLOD: f32::MAX,
                    ..Default::default()
                },
                Some(&mut sampler),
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

            Ok(Self {
                vis_hwnd,
                dev: dev.clone(),
                swap,
                dcomp,
                _target: target,
                _visual: visual,
                rtv: None,
                size: (16, 16),
                vs_plate: vs_plate.unwrap(),
                ps_plate: ps_plate.unwrap(),
                vs_sprite: vs_sprite.unwrap(),
                ps_sprite: ps_sprite.unwrap(),
                layout: layout.unwrap(),
                plate_cb: plate_cb.unwrap(),
                sprite_cb: sprite_cb.unwrap(),
                vbuf: vbuf.unwrap(),
                vbuf_cap_verts: INITIAL_QUADS * 6,
                sampler: sampler.unwrap(),
                raster: raster.unwrap(),
                blend: blend.unwrap(),
                backdrop_tex: None,
                backdrop_srv: None,
                backdrop_size: (0, 0),
                backdrop_tag: (0, 0),
                textures: HashMap::with_capacity(64),
                lru_head: None,
                lru_tail: None,
                frame_id: 1,
                verts: Vec::with_capacity(1024),
                batches: Vec::with_capacity(64),
            })
        })
        .ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?
    }

    pub fn is_healthy(&self) -> bool {
        unsafe {
            self.dev.GetDeviceRemovedReason().is_ok()
                && crate::gfx::d3d().is_some_and(|(d, _)| d.as_raw() == self.dev.as_raw())
        }
    }

    pub fn set_bounds(&self, x: i32, y: i32, w: i32, h: i32, topmost: bool) {
        let flags = if topmost { SWP_NOACTIVATE } else { SWP_NOACTIVATE | SWP_NOZORDER };
        unsafe {
            let _ = SetWindowPos(self.vis_hwnd, HWND_TOPMOST, x, y, w, h, flags);
        }
    }

    pub fn show(&self) {
        unsafe {
            let _ = ShowWindow(self.vis_hwnd, SW_SHOWNOACTIVATE);
            let _ = SetWindowPos(self.vis_hwnd, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        }
    }

    pub fn hide(&self) {
        unsafe {
            let _ = ShowWindow(self.vis_hwnd, SW_HIDE);
        }
    }

    /// Resize swap chain only when window pixel dimensions change.
    pub fn ensure_size(&mut self, w: u32, h: u32) -> windows::core::Result<()> {
        let (w, h) = (w.max(1), h.max(1));
        if self.size == (w, h) && self.rtv.is_some() {
            return Ok(());
        }
        crate::gfx::with_d3d(|dev, ctx| unsafe {
            if dev.as_raw() != self.dev.as_raw() {
                return Err(windows::core::Error::from(DXGI_ERROR_DEVICE_RESET));
            }
            ctx.OMSetRenderTargets(None, None);
            self.rtv = None;
            self.swap.ResizeBuffers(2, w, h, FMT, DXGI_SWAP_CHAIN_FLAG(0))?;
            let back: ID3D11Texture2D = self.swap.GetBuffer(0)?;
            let mut rtv = None;
            dev.CreateRenderTargetView(&back, None, Some(&mut rtv))?;
            self.rtv = rtv;
            self.size = (w, h);
            self.dcomp.Commit()?;
            Ok(())
        })
        .ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?
    }

    /// Upload backdrop pixmap only when `(gen, ptr)` changes, reusing persistent `D3D11_USAGE_DEFAULT`
    /// texture via `UpdateSubresource` when dimensions match.
    pub fn sync_backdrop(&mut self, tag: (u64, usize), pm: &Pixmap) {
        if self.backdrop_tag == tag && self.backdrop_srv.is_some() && self.backdrop_size == (pm.width(), pm.height()) {
            return;
        }
        let (w, h) = (pm.width(), pm.height());
        if w == 0 || h == 0 {
            return;
        }
        let _ = crate::gfx::with_d3d(|dev, ctx| unsafe {
            if dev.as_raw() != self.dev.as_raw() {
                return;
            }
            let reuse = self.backdrop_tex.is_some() && self.backdrop_srv.is_some() && self.backdrop_size == (w, h);
            if !reuse {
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
                let mut tex = None;
                if dev.CreateTexture2D(&desc, None, Some(&mut tex)).is_err() {
                    return;
                }
                let tex = tex.unwrap();
                let mut srv = None;
                if dev.CreateShaderResourceView(&tex, None, Some(&mut srv)).is_err() {
                    return;
                }
                self.backdrop_tex = Some(tex);
                self.backdrop_srv = srv;
                self.backdrop_size = (w, h);
            }
            if let Some(tex) = &self.backdrop_tex {
                ctx.UpdateSubresource(tex, 0, None, pm.data().as_ptr().cast(), w * 4, 0);
                self.backdrop_tag = tag;
            }
        });
    }

    pub fn clear_backdrop(&mut self) {
        self.backdrop_tex = None;
        self.backdrop_srv = None;
        self.backdrop_size = (0, 0);
        self.backdrop_tag = (0, 0);
    }

    fn lru_detach(&mut self, key: usize) {
        let (prev, next) = match self.textures.get_mut(&key) {
            Some(n) => (n.prev.take(), n.next.take()),
            None => return,
        };
        if let Some(p) = prev {
            if let Some(pn) = self.textures.get_mut(&p) {
                pn.next = next;
            }
        } else {
            self.lru_head = next;
        }
        if let Some(n) = next {
            if let Some(nn) = self.textures.get_mut(&n) {
                nn.prev = prev;
            }
        } else {
            self.lru_tail = prev;
        }
    }

    fn lru_push_front(&mut self, key: usize) {
        let old_head = self.lru_head;
        if let Some(node) = self.textures.get_mut(&key) {
            node.prev = None;
            node.next = old_head;
        } else {
            return;
        }
        if let Some(h) = old_head {
            if let Some(hn) = self.textures.get_mut(&h) {
                hn.prev = Some(key);
            }
        } else {
            self.lru_tail = Some(key);
        }
        self.lru_head = Some(key);
    }

    fn lru_touch(&mut self, key: usize) {
        if self.lru_head != Some(key) {
            self.lru_detach(key);
            self.lru_push_front(key);
        }
    }

    fn trim_inner(&mut self, keep_max: usize, respect_pin: bool) {
        let mut cursor = self.lru_tail;
        while self.textures.len() > keep_max {
            let Some(k) = cursor else { break };
            let (prev, pinned) = match self.textures.get(&k) {
                Some(e) => (e.prev, e.pinned_frame == self.frame_id),
                None => break,
            };
            cursor = prev;
            if respect_pin && pinned {
                continue;
            }
            self.lru_detach(k);
            self.textures.remove(&k);
        }
    }

    fn ensure_vbuf_capacity(&mut self, dev: &ID3D11Device, needed_verts: usize) -> windows::core::Result<()> {
        if needed_verts <= self.vbuf_cap_verts {
            return Ok(());
        }
        let mut new_cap = self.vbuf_cap_verts.max(INITIAL_QUADS * 6);
        while new_cap < needed_verts {
            new_cap *= 2;
        }
        let mut vb = None;
        unsafe {
            dev.CreateBuffer(
                &D3D11_BUFFER_DESC {
                    ByteWidth: (new_cap * size_of::<SpriteVertex>()) as u32,
                    Usage: D3D11_USAGE_DYNAMIC,
                    BindFlags: D3D11_BIND_VERTEX_BUFFER.0 as u32,
                    CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                    ..Default::default()
                },
                None,
                Some(&mut vb),
            )?;
        }
        self.vbuf = vb.unwrap();
        self.vbuf_cap_verts = new_cap;
        Ok(())
    }

    pub fn has_texture(&self, key: usize) -> bool {
        self.textures.contains_key(&key)
    }

    /// Upload an icon or text pixmap once into a hardware-mipmapped GPU texture.
    pub fn ensure_texture(&mut self, key: usize, pm: &Pixmap, mipmap: bool) -> bool {
        self.ensure_texture_rgba(key, pm.width(), pm.height(), pm.data(), mipmap)
    }

    /// Upload raw BGRA bytes into a cached GPU texture (O(1) LRU with same-frame pinning).
    pub fn ensure_texture_rgba(&mut self, key: usize, w: u32, h: u32, bgra: &[u8], mipmap: bool) -> bool {
        if w == 0 || h == 0 || bgra.len() < (w as usize * h as usize * 4) {
            return false;
        }
        if let Some(t) = self.textures.get_mut(&key) {
            if t.w == w && t.h == h && t.mipmap == mipmap {
                t.pinned_frame = self.frame_id;
                self.lru_touch(key);
                return true;
            }
        }
        if self.textures.contains_key(&key) {
            self.lru_detach(key);
            self.textures.remove(&key);
        }
        self.trim_inner(MAX_TEX_CACHE.saturating_sub(1), true);
        let created = crate::gfx::with_d3d(|dev, ctx| unsafe {
            if dev.as_raw() != self.dev.as_raw() {
                return None;
            }
            let desc = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: if mipmap { 0 } else { 1 },
                ArraySize: 1,
                Format: FMT,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_SHADER_RESOURCE.0
                    | if mipmap { D3D11_BIND_RENDER_TARGET.0 } else { 0 }) as u32,
                MiscFlags: if mipmap { D3D11_RESOURCE_MISC_GENERATE_MIPS.0 as u32 } else { 0 },
                ..Default::default()
            };
            let mut tex = None;
            if dev.CreateTexture2D(&desc, None, Some(&mut tex)).is_err() {
                return None;
            }
            let tex = tex.unwrap();
            ctx.UpdateSubresource(&tex, 0, None, bgra.as_ptr().cast(), w * 4, 0);
            let mut srv = None;
            if dev.CreateShaderResourceView(&tex, None, Some(&mut srv)).is_err() {
                return None;
            }
            let srv = srv.unwrap();
            if mipmap {
                ctx.GenerateMips(&srv);
            }
            Some((tex, srv))
        })
        .flatten();
        let Some((tex, srv)) = created else { return false };
        self.textures.insert(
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
        self.lru_push_front(key);
        true
    }

    /// Update a fixed-slot non-mipmapped texture in-place via `UpdateSubresource` when dimensions match
    /// (zero allocation & zero orphan keys for dynamic wing/tooltip/badge slots).
    pub fn upsert_slot_rgba(&mut self, key: usize, w: u32, h: u32, bgra: &[u8]) -> bool {
        if w == 0 || h == 0 || bgra.len() < (w as usize * h as usize * 4) {
            return false;
        }
        let same_slot = self.textures.get(&key).is_some_and(|t| t.w == w && t.h == h && !t.mipmap);
        if same_slot {
            let tex = self.textures.get(&key).map(|t| t.tex.clone()).unwrap();
            let updated = crate::gfx::with_d3d(|dev, ctx| unsafe {
                if dev.as_raw() != self.dev.as_raw() {
                    return false;
                }
                ctx.UpdateSubresource(&tex, 0, None, bgra.as_ptr().cast(), w * 4, 0);
                true
            })
            .unwrap_or(false);
            if updated {
                if let Some(t) = self.textures.get_mut(&key) {
                    t.pinned_frame = self.frame_id;
                }
                self.lru_touch(key);
                return true;
            }
        }
        self.ensure_texture_rgba(key, w, h, bgra, false)
    }

    pub fn begin_frame(&mut self) {
        self.verts.clear();
        self.batches.clear();
    }

    fn push_quad_raw(
        &mut self,
        corners: [[f32; 2]; 4], // TL, TR, BR, BL
        color: [f32; 4],
        params: [f32; 4],
        extra: [f32; 4],
        tex_key: Option<usize>,
    ) {
        let start = self.verts.len() as u32;
        let uvs = [[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 1.0]];
        let idx = [0, 1, 2, 0, 2, 3];
        for i in idx {
            self.verts.push(SpriteVertex {
                pos: corners[i],
                uv: uvs[i],
                color,
                params,
                extra,
            });
        }
        match (self.batches.last_mut(), tex_key) {
            (Some(DrawBatch::Solid { count, .. }), None) => *count += 6,
            (Some(DrawBatch::Textured { key, count, .. }), Some(k)) if *key == k => *count += 6,
            (_, None) => self.batches.push(DrawBatch::Solid { start, count: 6 }),
            (_, Some(k)) => self.batches.push(DrawBatch::Textured { key: k, start, count: 6 }),
        }
    }

    /// Queue an analytical SDF rounded rectangle, circle, or pill (with optional crisp hairline border).
    #[allow(clippy::too_many_arguments)]
    pub fn push_rrect(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        radius: f32,
        rgba: [f32; 4],
        border_px: f32,
        border_alpha: f32,
    ) {
        if w <= 0.5 || h <= 0.5 || rgba[3] <= 0.001 {
            return;
        }
        let corners = [[x, y], [x + w, y], [x + w, y + h], [x, y + h]];
        self.push_quad_raw(corners, rgba, [w, h, radius, border_px], [0.0, border_alpha, 0.0, 0.0], None);
    }

    /// Queue an analytical Gaussian contact shadow / colored icon reflection glow.
    pub fn push_contact_glow(&mut self, cx: f32, cy: f32, rx: f32, ry: f32, rgb: [f32; 3], alpha: f32) {
        if rx <= 0.5 || ry <= 0.5 || alpha <= 0.002 {
            return;
        }
        let corners = [[cx - rx, cy - ry], [cx + rx, cy - ry], [cx + rx, cy + ry], [cx - rx, cy + ry]];
        self.push_quad_raw(corners, [rgb[0], rgb[1], rgb[2], alpha], [rx * 2.0, ry * 2.0, 0.0, 0.0], [1.0, 0.0, 0.0, 0.0], None);
    }

    /// Queue a hardware-mipmapped icon or text quad with optional tilt angle and press darkening.
    #[allow(clippy::too_many_arguments)]
    pub fn push_texture(
        &mut self,
        key: usize,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        opacity: f32,
        dim: f32,
        tilt_rad: f32,
    ) {
        if w <= 0.5 || h <= 0.5 || opacity <= 0.001 || !self.textures.contains_key(&key) {
            return;
        }
        let corners = if tilt_rad.abs() < 0.0005 {
            [[x, y], [x + w, y], [x + w, y + h], [x, y + h]]
        } else {
            let (s, c) = tilt_rad.sin_cos();
            let (cx, cy) = (x + w * 0.5, y + h * 0.5);
            let (hw, hh) = (w * 0.5, h * 0.5);
            let rot = |dx: f32, dy: f32| [cx + dx * c - dy * s, cy + dx * s + dy * c];
            [rot(-hw, -hh), rot(hw, -hh), rot(hw, hh), rot(-hw, hh)]
        };
        self.push_quad_raw(corners, [1.0, 1.0, 1.0, opacity], [w, h, 0.0, 0.0], [2.0, 0.0, dim, 0.0], Some(key));
    }

    /// Queue a DirectWrite gamma-corrected grayscale text quad (Mode 3 in `dock.hlsl`).
    pub fn push_dwrite_text(&mut self, key: usize, x: f32, y: f32, w: f32, h: f32, rgba: [f32; 4]) {
        if w <= 0.5 || h <= 0.5 || rgba[3] <= 0.001 || !self.textures.contains_key(&key) {
            return;
        }
        let corners = [[x, y], [x + w, y], [x + w, y + h], [x, y + h]];
        self.push_quad_raw(corners, rgba, [w, h, 0.0, 0.0], [3.0, 0.0, 0.0, 0.0], Some(key));
    }

    /// Execute both GPU passes (supporting 1..N Clear Liquid Glass capsules in Pass 1) and flip DirectComposition.
    pub fn finish_and_present(&mut self, plates: &[PlateUniforms]) -> windows::core::Result<()> {
        let t0 = Instant::now();
        let Some(rtv) = self.rtv.clone() else {
            return Ok(());
        };
        let win_size = [self.size.0 as f32, self.size.1 as f32];
        let has_backdrop = if self.backdrop_srv.is_some() { 1.0 } else { 0.0 };

        let mut lost = false;
        let res = crate::gfx::with_d3d(|dev, ctx| unsafe {
            if dev.as_raw() != self.dev.as_raw() {
                return Err(windows::core::Error::from(DXGI_ERROR_DEVICE_RESET));
            }
            let vp = D3D11_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: self.size.0 as f32,
                Height: self.size.1 as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            };
            ctx.OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
            ctx.RSSetViewports(Some(&[vp]));
            ctx.RSSetState(&self.raster);
            ctx.OMSetBlendState(&self.blend, None, u32::MAX);
            ctx.ClearRenderTargetView(&rtv, &[0.0, 0.0, 0.0, 0.0]);
            ctx.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            ctx.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));

            // --- Pass 1: Liquid Glass Plate(s) (main Dock plate + optional left/right wing capsules) ---
            let mut plate_bound = false;
            for &raw in plates {
                if raw.plate_alpha <= 0.001 || raw.plate_size[0] <= 1.0 || raw.plate_size[1] <= 1.0 {
                    continue;
                }
                let mut plate = raw;
                plate.win_size = win_size;
                plate.has_backdrop = has_backdrop;
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                ctx.Map(&self.plate_cb, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped))?;
                *(mapped.pData as *mut PlateUniforms) = plate;
                ctx.Unmap(&self.plate_cb, 0);

                if !plate_bound {
                    ctx.IASetInputLayout(None);
                    ctx.VSSetShader(&self.vs_plate, None);
                    ctx.PSSetShader(&self.ps_plate, None);
                    ctx.VSSetConstantBuffers(0, Some(&[Some(self.plate_cb.clone())]));
                    ctx.PSSetConstantBuffers(0, Some(&[Some(self.plate_cb.clone())]));
                    ctx.PSSetShaderResources(0, Some(&[self.backdrop_srv.clone()]));
                    plate_bound = true;
                }
                ctx.Draw(3, 0);
            }

            // --- Pass 2: Batched Icons, Contact Glows, Dots, Badges & Tooltip Pill ---
            if !self.verts.is_empty() {
                self.ensure_vbuf_capacity(dev, self.verts.len())?;
                let mut sm = D3D11_MAPPED_SUBRESOURCE::default();
                ctx.Map(&self.sprite_cb, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut sm))?;
                *(sm.pData as *mut SpriteCB) = SpriteCB { win_size, pad: [0.0; 2] };
                ctx.Unmap(&self.sprite_cb, 0);

                let mut vm = D3D11_MAPPED_SUBRESOURCE::default();
                ctx.Map(&self.vbuf, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut vm))?;
                std::ptr::copy_nonoverlapping(
                    self.verts.as_ptr(),
                    vm.pData as *mut SpriteVertex,
                    self.verts.len(),
                );
                ctx.Unmap(&self.vbuf, 0);

                let stride = size_of::<SpriteVertex>() as u32;
                let offset = 0u32;
                ctx.IASetInputLayout(&self.layout);
                ctx.IASetVertexBuffers(0, 1, Some(&Some(self.vbuf.clone())), Some(&stride), Some(&offset));
                ctx.VSSetShader(&self.vs_sprite, None);
                ctx.PSSetShader(&self.ps_sprite, None);
                ctx.VSSetConstantBuffers(1, Some(&[Some(self.sprite_cb.clone())]));
                ctx.PSSetConstantBuffers(1, Some(&[Some(self.sprite_cb.clone())]));

                for batch in &self.batches {
                    match *batch {
                        DrawBatch::Solid { start, count } => {
                            ctx.PSSetShaderResources(0, Some(&[None]));
                            ctx.Draw(count, start);
                        }
                        DrawBatch::Textured { key, start, count } => {
                            if let Some(t) = self.textures.get(&key) {
                                ctx.PSSetShaderResources(0, Some(&[Some(t.srv.clone())]));
                                ctx.Draw(count, start);
                            }
                        }
                    }
                }
            }

            // Unbind SRVs cleanly before presenting
            ctx.PSSetShaderResources(0, Some(&[None]));
            match self.swap.Present(0, DXGI_PRESENT(0)).ok() {
                Ok(()) => Ok(()),
                Err(e) if e.code() == DXGI_ERROR_DEVICE_REMOVED || e.code() == DXGI_ERROR_DEVICE_RESET => {
                    lost = true;
                    Err(e)
                }
                Err(e) => Err(e),
            }
        })
        .ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_FAIL))?;

        if lost {
            crate::gfx::reset_d3d();
        }
        res?;
        self.frame_id = self.frame_id.wrapping_add(1).max(1);
        if self.textures.len() > MAX_TEX_CACHE {
            self.trim_inner(MAX_TEX_CACHE, false);
        }
        let cpu_us = t0.elapsed().as_micros() as u64;
        crate::gpu_ui::record_telemetry("Dock", cpu_us, self.size, self.textures.len());
        Ok(())
    }

    /// Free stale GPU textures when idle in O(1) per eviction.
    pub fn trim_cache(&mut self, keep_max: usize) {
        self.trim_inner(keep_max, false);
    }
}

/// Render a representative Dock Clear Liquid Glass + icons frame via `dock.hlsl` offscreen readback.
pub fn render_offscreen_sample(out_dir: &Path) -> Result<crate::gpu_ui::SurfaceTelemetry, String> {
    let (w, h) = (760u32, 192u32);
    let (pm, _, _) = render_offscreen_dock(w, h, 1, 0)?;
    if !crate::gpu_ui::GpuSurface::write_png(&pm, &out_dir.join("Dock.png")) {
        return Err("Dock write_png failed".into());
    }
    crate::gpu_ui::snapshot_telemetry()
        .into_iter()
        .find(|t| t.name == "Dock")
        .ok_or_else(|| "Dock telemetry missing".into())
}

/// Render `frames` offscreen Dock hover frames via `dock.hlsl` for `--bench` (with 2 cold-warmup frames).
pub fn bench_offscreen_frames(frames: usize) -> Result<(Vec<f64>, f64), String> {
    let (w, h) = (760u32, 192u32);
    let (_, times, readback_ms) = render_offscreen_dock(w, h, frames, 2)?;
    Ok((times, readback_ms))
}

fn render_offscreen_dock(w: u32, h: u32, frames: usize, warmup: usize) -> Result<(Pixmap, Vec<f64>, f64), String> {
    let mut gpu = DockGpu::new().map_err(|e| format!("DockGpu init: {e}"))?;
    gpu.size = (w, h);

    let mut bd = Pixmap::new(w, h).ok_or("Dock backdrop pixmap")?;
    for y in 0..h as usize {
        for x in 0..w as usize {
            let o = (y * w as usize + x) * 4;
            let d = bd.data_mut();
            d[o] = (60 + (x * 140 / w as usize)) as u8;
            d[o + 1] = (90 + (y * 100 / h as usize)) as u8;
            d[o + 2] = 170;
            d[o + 3] = 255;
        }
    }
    gpu.sync_backdrop((1, 1), &bd);

    let colors = [
        (46, 148, 255),
        (52, 199, 89),
        (255, 149, 0),
        (255, 59, 48),
        (175, 82, 222),
        (90, 200, 250),
    ];
    for (i, c) in colors.iter().enumerate() {
        let mut ic = Pixmap::new(64, 64).ok_or("Dock icon pixmap")?;
        ic.fill(tiny_skia::Color::from_rgba8(c.2, c.1, c.0, 255));
        gpu.ensure_texture(100 + i, &ic, true);
    }

    let (rt_tex, rtv, staging) = unsafe {
        let mut rt_tex = None;
        gpu.dev
            .CreateTexture2D(
                &D3D11_TEXTURE2D_DESC {
                    Width: w,
                    Height: h,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: FMT,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                    ..Default::default()
                },
                None,
                Some(&mut rt_tex),
            )
            .map_err(|e| format!("Dock rt tex: {e}"))?;
        let rt_tex = rt_tex.unwrap();
        let mut rtv = None;
        gpu.dev
            .CreateRenderTargetView(&rt_tex, None, Some(&mut rtv))
            .map_err(|e| format!("Dock rtv: {e}"))?;
        let mut staging = None;
        gpu.dev
            .CreateTexture2D(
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
                Some(&mut staging),
            )
            .map_err(|e| format!("Dock staging: {e}"))?;
        (rt_tex, rtv.unwrap(), staging.unwrap())
    };

    let mut times = Vec::with_capacity(frames);
    let total_iters = warmup + frames.max(1);
    for iter in 0..total_iters {
        let f = iter.saturating_sub(warmup);
        let t0 = Instant::now();
        let lens_x = 200.0 + (f as f32 / frames.max(1) as f32) * 360.0;
        gpu.begin_frame();
        // Cumulative magnified slot layout (matches real Dock magnification physics with zero overlap)
        let base_sz = 56.0f32;
        let gap = 14.0f32;
        let mut sizes = [base_sz; 6];
        let mut total_w = gap * (colors.len().saturating_sub(1) as f32);
        for (i, sz) in sizes.iter_mut().enumerate() {
            let approx_cx = 160.0 + i as f32 * (base_sz + gap) + base_sz * 0.5;
            let dist = (approx_cx - lens_x).abs();
            let boost = (1.0 - dist / 140.0).max(0.0);
            *sz = base_sz + 22.0 * boost;
            total_w += *sz;
        }
        let plate_w = (total_w + 48.0).max(500.0);
        let plate_x = (w as f32 - plate_w) * 0.5;
        let plate_y = 56.0f32;
        let plate_h = 86.0f32;
        let base_y = plate_y + plate_h - 14.0;
        let mut cur_x = (w as f32 - total_w) * 0.5;
        for (i, (&col, &sz)) in colors.iter().zip(sizes.iter()).enumerate() {
            let x = cur_x;
            let y = base_y - sz;
            gpu.push_contact_glow(
                x + sz * 0.5,
                base_y + 2.0,
                sz * 0.45,
                sz * 0.14,
                [col.0 as f32 / 255.0, col.1 as f32 / 255.0, col.2 as f32 / 255.0],
                0.30,
            );
            gpu.push_texture(100 + i, x, y, sz, sz, 1.0, 0.0, 0.0);
            if i % 2 == 0 {
                gpu.push_rrect(x + sz * 0.5 - 3.0, base_y + 7.0, 6.0, 6.0, 3.0, [0.96, 0.96, 0.98, 0.92], 0.0, 0.0);
            }
            cur_x += sz + gap;
        }
        let plate = PlateUniforms {
            win_size: [w as f32, h as f32],
            plate_pos: [plate_x, plate_y],
            plate_size: [plate_w, plate_h],
            plate_radius: 26.0,
            dpi: 1.5,
            tint_rgba: [0.0; 4],
            lens_pos: [lens_x, plate_y + plate_h * 0.5],
            lens_power: 0.9,
            plate_alpha: 1.0,
            bd_xform: [0.0, 0.0, 1.0 / w as f32, 1.0 / h as f32],
            has_backdrop: 1.0,
            dark_mode: 1.0,
            vertical: 0.0,
            pad0: 0.0,
        };
        crate::gfx::with_d3d(|_dev, ctx| unsafe {
            let win_size = [w as f32, h as f32];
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
            ctx.RSSetState(&gpu.raster);
            ctx.OMSetBlendState(&gpu.blend, None, u32::MAX);
            ctx.ClearRenderTargetView(&rtv, &[0.0, 0.0, 0.0, 0.0]);
            ctx.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            ctx.PSSetSamplers(0, Some(&[Some(gpu.sampler.clone())]));

            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            ctx.Map(&gpu.plate_cb, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped))
                .map_err(|e| format!("Dock map plate_cb: {e}"))?;
            *(mapped.pData as *mut PlateUniforms) = plate;
            ctx.Unmap(&gpu.plate_cb, 0);
            ctx.IASetInputLayout(None);
            ctx.VSSetShader(&gpu.vs_plate, None);
            ctx.PSSetShader(&gpu.ps_plate, None);
            ctx.VSSetConstantBuffers(0, Some(&[Some(gpu.plate_cb.clone())]));
            ctx.PSSetConstantBuffers(0, Some(&[Some(gpu.plate_cb.clone())]));
            ctx.PSSetShaderResources(0, Some(&[gpu.backdrop_srv.clone()]));
            ctx.Draw(3, 0);

            if !gpu.verts.is_empty() {
                let mut sm = D3D11_MAPPED_SUBRESOURCE::default();
                ctx.Map(&gpu.sprite_cb, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut sm))
                    .map_err(|e| format!("Dock map sprite_cb: {e}"))?;
                *(sm.pData as *mut SpriteCB) = SpriteCB { win_size, pad: [0.0; 2] };
                ctx.Unmap(&gpu.sprite_cb, 0);
                let mut vm = D3D11_MAPPED_SUBRESOURCE::default();
                ctx.Map(&gpu.vbuf, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut vm))
                    .map_err(|e| format!("Dock map vbuf: {e}"))?;
                std::ptr::copy_nonoverlapping(gpu.verts.as_ptr(), vm.pData as *mut SpriteVertex, gpu.verts.len());
                ctx.Unmap(&gpu.vbuf, 0);
                let stride = size_of::<SpriteVertex>() as u32;
                let offset = 0u32;
                ctx.IASetInputLayout(&gpu.layout);
                ctx.IASetVertexBuffers(0, 1, Some(&Some(gpu.vbuf.clone())), Some(&stride), Some(&offset));
                ctx.VSSetShader(&gpu.vs_sprite, None);
                ctx.PSSetShader(&gpu.ps_sprite, None);
                ctx.VSSetConstantBuffers(1, Some(&[Some(gpu.sprite_cb.clone())]));
                ctx.PSSetConstantBuffers(1, Some(&[Some(gpu.sprite_cb.clone())]));
                for batch in &gpu.batches {
                    match *batch {
                        DrawBatch::Solid { start, count } => {
                            ctx.PSSetShaderResources(0, Some(&[None]));
                            ctx.Draw(count, start);
                        }
                        DrawBatch::Textured { key, start, count } => {
                            if let Some(t) = gpu.textures.get(&key) {
                                ctx.PSSetShaderResources(0, Some(&[Some(t.srv.clone())]));
                                ctx.Draw(count, start);
                            }
                        }
                    }
                }
            }
            ctx.PSSetShaderResources(0, Some(&[None]));
            ctx.OMSetRenderTargets(None, None);
            if iter + 1 == warmup {
                // Drain cold shader JIT + mipmap generation before timed frames begin.
                ctx.CopyResource(&staging, &rt_tex);
                let mut rm = D3D11_MAPPED_SUBRESOURCE::default();
                if ctx.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut rm)).is_ok() {
                    ctx.Unmap(&staging, 0);
                }
            }
            Ok::<(), String>(())
        })
        .ok_or_else(|| "Dock with_d3d unavailable".to_string())??;
        let elapsed_us = t0.elapsed().as_micros() as u64;
        if iter >= warmup {
            crate::gpu_ui::record_telemetry("Dock", elapsed_us, (w, h), gpu.textures.len());
            times.push(elapsed_us as f64 / 1000.0);
        }
    }
    // Single staging readback outside the timed loop so `max_ms` reflects real draw submission.
    let (pm, readback_ms) = crate::gfx::with_d3d(|_dev, ctx| unsafe {
        let t_rb = Instant::now();
        ctx.CopyResource(&staging, &rt_tex);
        let mut rm = D3D11_MAPPED_SUBRESOURCE::default();
        ctx.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut rm))
            .map_err(|e| format!("Dock readback map: {e}"))?;
        let row_bytes = w as usize * 4;
        let mut out = vec![0u8; row_bytes * h as usize];
        let src_base = rm.pData as *const u8;
        let pitch = rm.RowPitch as usize;
        for y in 0..h as usize {
            std::ptr::copy_nonoverlapping(src_base.add(y * pitch), out.as_mut_ptr().add(y * row_bytes), row_bytes);
        }
        ctx.Unmap(&staging, 0);
        let rb_ms = t_rb.elapsed().as_secs_f64() * 1000.0;
        let pm = IntSize::from_wh(w, h)
            .and_then(|sz| Pixmap::from_vec(out, sz))
            .ok_or_else(|| "Dock readback pixmap failed".to_string())?;
        Ok::<(Pixmap, f64), String>((pm, rb_ms))
    })
    .ok_or_else(|| "Dock with_d3d unavailable".to_string())??;
    Ok((pm, times, readback_ms))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dock_backdrop_reuses_texture_and_renders_offscreen_sample() {
        let dir = std::env::temp_dir().join(format!("macdock_dock_gpu_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let tele = render_offscreen_sample(&dir).expect("dock render_offscreen_sample");
        assert_eq!(tele.backend, "d3d11_dcomp");
        assert!(tele.frames_presented >= 1);
        assert!(dir.join("Dock.png").is_file());

        let mut gpu = DockGpu::new().expect("DockGpu::new");
        let mut bd = Pixmap::new(128, 64).unwrap();
        bd.fill(tiny_skia::Color::from_rgba8(80, 120, 180, 255));
        gpu.sync_backdrop((1, 100), &bd);
        let raw_ptr = gpu.backdrop_tex.as_ref().map(|t| t.as_raw() as usize);
        assert!(raw_ptr.is_some());
        bd.fill(tiny_skia::Color::from_rgba8(90, 130, 190, 255));
        gpu.sync_backdrop((2, 100), &bd);
        assert_eq!(gpu.backdrop_tex.as_ref().map(|t| t.as_raw() as usize), raw_ptr);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
