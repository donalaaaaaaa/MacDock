//! Direct3D 11 + DirectComposition Liquid Glass Renderer for Variant A.
//! Supports linear-mipmapped app icons, 1:1 point-sampled crisp system icons,
//! and native DirectWrite ClearType RGB dual-source subpixel text.

use std::collections::HashMap;
use std::mem::size_of;
use std::sync::{LazyLock, Mutex};

use tiny_skia::Pixmap;
use windows::core::{s, w, Interface};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL_10_1, D3D_FEATURE_LEVEL_11_0,
    D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST,
};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::DirectComposition::{
    DCompositionCreateDevice, IDCompositionDevice, IDCompositionTarget, IDCompositionVisual,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_PREMULTIPLIED, DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R32G32B32A32_FLOAT,
    DXGI_FORMAT_R32G32_FLOAT, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    IDXGIDevice, IDXGIFactory2, IDXGISwapChain1, DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1,
    DXGI_SWAP_CHAIN_FLAG, DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL, DXGI_USAGE_RENDER_TARGET_OUTPUT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, RegisterClassW, SetLayeredWindowAttributes, SetWindowPos,
    ShowWindow, HMENU, HTTRANSPARENT, HWND_TOPMOST, LWA_ALPHA, MA_NOACTIVATE, SWP_NOACTIVATE, SW_HIDE,
    SW_SHOWNOACTIVATE, WM_MOUSEACTIVATE, WM_NCHITTEST, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
    WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};

const FMT: DXGI_FORMAT = DXGI_FORMAT_B8G8R8A8_UNORM;
const MAX_TEX_CACHE: usize = 320;

static SHARED_D3D: LazyLock<Mutex<Option<(ID3D11Device, ID3D11DeviceContext)>>> = LazyLock::new(|| Mutex::new(None));

pub fn shared_d3d() -> windows::core::Result<(ID3D11Device, ID3D11DeviceContext)> {
    let mut slot = SHARED_D3D.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((dev, ctx)) = slot.as_ref() {
        if unsafe { dev.GetDeviceRemovedReason() }.is_ok() {
            return Ok((dev.clone(), ctx.clone()));
        }
        *slot = None;
    }
    let levels = [D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_10_1];
    let create = |driver| unsafe {
        let (mut dev, mut ctx) = (None, None);
        D3D11CreateDevice(
            None,
            driver,
            windows::Win32::Foundation::HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&levels),
            D3D11_SDK_VERSION,
            Some(&mut dev),
            None,
            Some(&mut ctx),
        )?;
        Ok::<_, windows::core::Error>((dev.unwrap(), ctx.unwrap()))
    };
    let (dev, ctx) = create(D3D_DRIVER_TYPE_HARDWARE).or_else(|_| create(D3D_DRIVER_TYPE_WARP))?;
    if let Ok(mt) = ctx.cast::<ID3D11Multithread>() {
        unsafe {
            let _ = mt.SetMultithreadProtected(true);
        }
    }
    *slot = Some((dev.clone(), ctx.clone()));
    Ok((dev, ctx))
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct PlateParams {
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
    pub frost_strength: f32,
    pub bevel_scale: f32,
    pub shadow_scale: f32,
    pub shadow_alpha: f32,
    pub _plate_pad: [f32; 2],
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

enum Batch {
    Solid { start: u32, count: u32 },
    Textured { key: u64, start: u32, count: u32 },
    ClearType { key: u64, start: u32, count: u32 },
}

struct CachedTex {
    srv: ID3D11ShaderResourceView,
    _tex: ID3D11Texture2D,
    last_frame: u64,
}

pub struct SharedBackdrop {
    pub srv: ID3D11ShaderResourceView,
    pub _tex: ID3D11Texture2D,
    pub origin_x: i32,
    pub origin_y: i32,
    pub width: u32,
    pub height: u32,
    pub is_dark: bool,
}

impl SharedBackdrop {
    pub fn upload(strip: &crate::wallpaper::WallpaperStrip) -> windows::core::Result<Self> {
        let (dev, _ctx) = shared_d3d()?;
        let w = strip.pixmap.width().max(1);
        let h = strip.pixmap.height().max(1);
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: FMT,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_IMMUTABLE,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            ..Default::default()
        };
        let init = D3D11_SUBRESOURCE_DATA {
            pSysMem: strip.pixmap.data().as_ptr().cast(),
            SysMemPitch: w * 4,
            SysMemSlicePitch: 0,
        };
        let mut tex = None;
        unsafe { dev.CreateTexture2D(&desc, Some(&init), Some(&mut tex))? };
        let tex = tex.unwrap();
        let mut srv = None;
        unsafe { dev.CreateShaderResourceView(&tex, None, Some(&mut srv))? };
        Ok(Self {
            srv: srv.unwrap(),
            _tex: tex,
            origin_x: strip.origin_x,
            origin_y: strip.origin_y,
            width: w,
            height: h,
            is_dark: strip.is_dark(),
        })
    }

    pub fn xform_for_window(&self, win_x: i32, win_y: i32) -> [f32; 4] {
        [
            (win_x - self.origin_x) as f32,
            (win_y - self.origin_y) as f32,
            1.0 / self.width.max(1) as f32,
            1.0 / self.height.max(1) as f32,
        ]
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
        let cls = w!("WinBarAGlassVisual");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(vis_wndproc),
            hInstance: hinst.into(),
            lpszClassName: cls,
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);
        let hwnd = CreateWindowExW(
            WS_EX_NOREDIRECTIONBITMAP
                | WS_EX_LAYERED
                | WS_EX_TRANSPARENT
                | WS_EX_TOOLWINDOW
                | WS_EX_TOPMOST
                | WS_EX_NOACTIVATE,
            cls,
            w!("WinBarA Visual"),
            WS_POPUP,
            0,
            0,
            16,
            16,
            HWND::default(),
            HMENU::default(),
            hinst,
            None,
        )?;
        let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA);
        Ok(hwnd)
    }
}

pub struct GlassSurface {
    pub vis_hwnd: HWND,
    dev: ID3D11Device,
    ctx: ID3D11DeviceContext,
    swap: IDXGISwapChain1,
    dcomp: IDCompositionDevice,
    _target: IDCompositionTarget,
    _visual: IDCompositionVisual,
    rtv: Option<ID3D11RenderTargetView>,
    size: (u32, u32),
    win_origin: (i32, i32),
    visible: bool,

    vs_plate: ID3D11VertexShader,
    ps_plate: ID3D11PixelShader,
    vs_sprite: ID3D11VertexShader,
    ps_sprite: ID3D11PixelShader,
    ps_text_ct: ID3D11PixelShader,
    layout: ID3D11InputLayout,
    plate_cb: ID3D11Buffer,
    sprite_cb: ID3D11Buffer,
    vbuf: ID3D11Buffer,
    vbuf_cap: usize,
    sampler_linear: ID3D11SamplerState,
    sampler_point: ID3D11SamplerState,
    raster: ID3D11RasterizerState,
    blend: ID3D11BlendState,
    blend_ct: ID3D11BlendState,

    textures: HashMap<u64, CachedTex>,
    frame_id: u64,
    verts: Vec<SpriteVertex>,
    batches: Vec<Batch>,
}

impl Drop for GlassSurface {
    fn drop(&mut self) {
        if !self.vis_hwnd.0.is_null() {
            unsafe {
                let _ = DestroyWindow(self.vis_hwnd);
            }
            self.vis_hwnd = HWND::default();
        }
    }
}

impl GlassSurface {
    pub fn new() -> windows::core::Result<Self> {
        let vis_hwnd = create_visual_window()?;
        match Self::build(vis_hwnd) {
            Ok(s) => Ok(s),
            Err(e) => {
                unsafe {
                    let _ = DestroyWindow(vis_hwnd);
                }
                Err(e)
            }
        }
    }

    fn build(vis_hwnd: HWND) -> windows::core::Result<Self> {
        let (dev, ctx) = shared_d3d()?;
        unsafe {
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
            let swap = factory.CreateSwapChainForComposition(&dev, &desc, None)?;
            let dcomp: IDCompositionDevice = DCompositionCreateDevice(&dxgi)?;
            let target = dcomp.CreateTargetForHwnd(vis_hwnd, true)?;
            let visual = dcomp.CreateVisual()?;
            visual.SetContent(&swap)?;
            target.SetRoot(&visual)?;
            dcomp.Commit()?;

            let vp_b = include_bytes!(concat!(env!("OUT_DIR"), "/glass_plate.vs"));
            let pp_b = include_bytes!(concat!(env!("OUT_DIR"), "/glass_plate.ps"));
            let vs_b = include_bytes!(concat!(env!("OUT_DIR"), "/glass_sprite.vs"));
            let ps_b = include_bytes!(concat!(env!("OUT_DIR"), "/glass_sprite.ps"));
            let ct_b = include_bytes!(concat!(env!("OUT_DIR"), "/glass_text_ct.ps"));

            let (mut vs_plate, mut ps_plate, mut vs_sprite, mut ps_sprite, mut ps_text_ct) =
                (None, None, None, None, None);
            dev.CreateVertexShader(vp_b, None, Some(&mut vs_plate))?;
            dev.CreatePixelShader(pp_b, None, Some(&mut ps_plate))?;
            dev.CreateVertexShader(vs_b, None, Some(&mut vs_sprite))?;
            dev.CreatePixelShader(ps_b, None, Some(&mut ps_sprite))?;
            dev.CreatePixelShader(ct_b, None, Some(&mut ps_text_ct))?;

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
                    ByteWidth: ((size_of::<PlateParams>() + 15) & !15) as u32,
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
                    ByteWidth: ((size_of::<SpriteCB>() + 15) & !15) as u32,
                    Usage: D3D11_USAGE_DYNAMIC,
                    BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                    CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                    ..Default::default()
                },
                None,
                Some(&mut sprite_cb),
            )?;

            let vbuf_cap = 1024 * 6;
            let mut vbuf = None;
            dev.CreateBuffer(
                &D3D11_BUFFER_DESC {
                    ByteWidth: (vbuf_cap * size_of::<SpriteVertex>()) as u32,
                    Usage: D3D11_USAGE_DYNAMIC,
                    BindFlags: D3D11_BIND_VERTEX_BUFFER.0 as u32,
                    CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                    ..Default::default()
                },
                None,
                Some(&mut vbuf),
            )?;

            let mut sampler_linear = None;
            dev.CreateSamplerState(
                &D3D11_SAMPLER_DESC {
                    Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                    AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                    MaxLOD: f32::MAX,
                    ..Default::default()
                },
                Some(&mut sampler_linear),
            )?;

            let mut sampler_point = None;
            dev.CreateSamplerState(
                &D3D11_SAMPLER_DESC {
                    Filter: D3D11_FILTER_MIN_MAG_MIP_POINT,
                    AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                    AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                    MaxLOD: 0.0,
                    ..Default::default()
                },
                Some(&mut sampler_point),
            )?;

            let mut raster = None;
            dev.CreateRasterizerState(
                &D3D11_RASTERIZER_DESC {
                    FillMode: D3D11_FILL_SOLID,
                    CullMode: D3D11_CULL_NONE,
                    ..Default::default()
                },
                Some(&mut raster),
            )?;

            let mut blend_desc = D3D11_BLEND_DESC::default();
            blend_desc.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC {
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
            dev.CreateBlendState(&blend_desc, Some(&mut blend))?;

            let mut blend_ct_desc = D3D11_BLEND_DESC::default();
            blend_ct_desc.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC {
                BlendEnable: true.into(),
                SrcBlend: D3D11_BLEND_ONE,
                DestBlend: D3D11_BLEND_INV_SRC1_COLOR,
                BlendOp: D3D11_BLEND_OP_ADD,
                SrcBlendAlpha: D3D11_BLEND_ONE,
                DestBlendAlpha: D3D11_BLEND_INV_SRC1_ALPHA,
                BlendOpAlpha: D3D11_BLEND_OP_ADD,
                RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
            };
            let mut blend_ct = None;
            dev.CreateBlendState(&blend_ct_desc, Some(&mut blend_ct))?;

            let mut s = Self {
                vis_hwnd,
                dev,
                ctx,
                swap,
                dcomp,
                _target: target,
                _visual: visual,
                rtv: None,
                size: (16, 16),
                win_origin: (0, 0),
                visible: false,
                vs_plate: vs_plate.unwrap(),
                ps_plate: ps_plate.unwrap(),
                vs_sprite: vs_sprite.unwrap(),
                ps_sprite: ps_sprite.unwrap(),
                ps_text_ct: ps_text_ct.unwrap(),
                layout: layout.unwrap(),
                plate_cb: plate_cb.unwrap(),
                sprite_cb: sprite_cb.unwrap(),
                vbuf: vbuf.unwrap(),
                vbuf_cap,
                sampler_linear: sampler_linear.unwrap(),
                sampler_point: sampler_point.unwrap(),
                raster: raster.unwrap(),
                blend: blend.unwrap(),
                blend_ct: blend_ct.unwrap(),
                textures: HashMap::new(),
                frame_id: 0,
                verts: Vec::with_capacity(512),
                batches: Vec::with_capacity(64),
            };
            s.recreate_rtv()?;
            Ok(s)
        }
    }

    fn recreate_rtv(&mut self) -> windows::core::Result<()> {
        unsafe {
            let back: ID3D11Texture2D = self.swap.GetBuffer(0)?;
            let mut rtv = None;
            self.dev.CreateRenderTargetView(&back, None, Some(&mut rtv))?;
            self.rtv = rtv;
        }
        Ok(())
    }

    pub fn place(&mut self, x: i32, y: i32, w: u32, h: u32, show: bool) -> windows::core::Result<()> {
        let w = w.max(1);
        let h = h.max(1);
        self.win_origin = (x, y);
        unsafe {
            if self.size != (w, h) {
                self.rtv = None;
                self.ctx.OMSetRenderTargets(None, None);
                self.ctx.Flush();
                self.swap.ResizeBuffers(2, w, h, FMT, DXGI_SWAP_CHAIN_FLAG(0))?;
                self.size = (w, h);
                self.recreate_rtv()?;
            }
            let _ = SetWindowPos(self.vis_hwnd, HWND_TOPMOST, x, y, w as i32, h as i32, SWP_NOACTIVATE);
            if show != self.visible {
                let _ = ShowWindow(self.vis_hwnd, if show { SW_SHOWNOACTIVATE } else { SW_HIDE });
                self.visible = show;
            }
        }
        Ok(())
    }

    pub fn hide(&mut self) {
        if self.visible {
            unsafe {
                let _ = ShowWindow(self.vis_hwnd, SW_HIDE);
            }
            self.visible = false;
        }
    }

    pub fn origin(&self) -> (i32, i32) {
        self.win_origin
    }

    pub fn size(&self) -> (u32, u32) {
        self.size
    }

    pub fn begin_frame(&mut self) {
        self.frame_id += 1;
        self.verts.clear();
        self.batches.clear();
    }

    pub fn push_rrect(&mut self, x: f32, y: f32, w: f32, h: f32, r: f32, color: [f32; 4], border_w: f32, border_a: f32) {
        self.push_quad(x, y, w, h, color, [w, h, r, border_w], [0.0, border_a, 0.0, 0.0], None, false);
    }

    pub fn push_glow(&mut self, x: f32, y: f32, w: f32, h: f32, color: [f32; 4]) {
        self.push_quad(x, y, w, h, color, [w, h, 0.0, 0.0], [1.0, 0.0, 0.0, 0.0], None, false);
    }

    /// Smooth app icon texture (single-mip linear for pre-sized icons <= 128px to prevent box-mipmap softness).
    pub fn push_pixmap(&mut self, key: u64, pm: &Pixmap, x: f32, y: f32, w: f32, h: f32, alpha: f32, dim: f32) {
        let use_mips = pm.width() > 128 || pm.height() > 128;
        self.ensure_raw_texture(key, pm.width(), pm.height(), pm.data(), use_mips);
        self.push_quad(x, y, w, h, [1.0, 1.0, 1.0, alpha], [w, h, 0.0, 0.0], [2.0, 0.0, dim, 0.0], Some(key), false);
    }

    /// Crisp 1:1 physical-pixel point-sampled system icon (no mipmaps, integer pixel snap, zero blur).
    pub fn push_crisp_pixmap(&mut self, key: u64, pm: &Pixmap, x: f32, y: f32, alpha: f32) {
        let w = pm.width() as f32;
        let h = pm.height() as f32;
        self.ensure_raw_texture(key, pm.width(), pm.height(), pm.data(), false);
        self.push_quad(
            x.round(),
            y.round(),
            w,
            h,
            [1.0, 1.0, 1.0, alpha],
            [w, h, 0.0, 0.0],
            [3.0, 0.0, 0.0, 0.0],
            Some(key),
            false,
        );
    }

    /// Crisp native DirectWrite ClearType RGB dual-source subpixel text (1:1 pixel-snapped, zero blur).
    pub fn push_text_ct(&mut self, mask: &crate::text::GlyphMask, x: f32, y: f32, rgb: [u8; 3], alpha: f32) {
        let w = mask.w as f32;
        let h = mask.h as f32;
        self.ensure_raw_texture(mask.key, mask.w, mask.h, &mask.bgra, false);
        let col = [rgb[0] as f32 / 255.0, rgb[1] as f32 / 255.0, rgb[2] as f32 / 255.0, alpha];
        self.push_quad(
            x.round(),
            y.round(),
            w,
            h,
            col,
            [w, h, 0.0, 0.0],
            [0.0, 0.0, 0.0, 0.0],
            Some(mask.key),
            true,
        );
    }

    fn ensure_raw_texture(&mut self, key: u64, w: u32, h: u32, data: &[u8], mipmap: bool) {
        if let Some(entry) = self.textures.get_mut(&key) {
            entry.last_frame = self.frame_id;
            return;
        }
        if self.textures.len() >= MAX_TEX_CACHE {
            if let Some(oldest) = self
                .textures
                .iter()
                .min_by_key(|(_, v)| v.last_frame)
                .map(|(k, _)| *k)
            {
                self.textures.remove(&oldest);
            }
        }
        let w = w.max(1);
        let h = h.max(1);
        unsafe {
            let (tex, srv) = if mipmap {
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: w,
                    Height: h,
                    MipLevels: 0,
                    ArraySize: 1,
                    Format: FMT,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
                    MiscFlags: D3D11_RESOURCE_MISC_GENERATE_MIPS.0 as u32,
                    ..Default::default()
                };
                let mut tex = None;
                if self.dev.CreateTexture2D(&desc, None, Some(&mut tex)).is_err() {
                    return;
                }
                let tex = tex.unwrap();
                self.ctx.UpdateSubresource(&tex, 0, None, data.as_ptr().cast(), w * 4, 0);
                let mut srv = None;
                if self.dev.CreateShaderResourceView(&tex, None, Some(&mut srv)).is_err() {
                    return;
                }
                let srv = srv.unwrap();
                self.ctx.GenerateMips(&srv);
                (tex, srv)
            } else {
                let desc = D3D11_TEXTURE2D_DESC {
                    Width: w,
                    Height: h,
                    MipLevels: 1,
                    ArraySize: 1,
                    Format: FMT,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    Usage: D3D11_USAGE_IMMUTABLE,
                    BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
                    ..Default::default()
                };
                let init = D3D11_SUBRESOURCE_DATA {
                    pSysMem: data.as_ptr().cast(),
                    SysMemPitch: w * 4,
                    SysMemSlicePitch: 0,
                };
                let mut tex = None;
                if self.dev.CreateTexture2D(&desc, Some(&init), Some(&mut tex)).is_err() {
                    return;
                }
                let tex = tex.unwrap();
                let mut srv = None;
                if self.dev.CreateShaderResourceView(&tex, None, Some(&mut srv)).is_err() {
                    return;
                }
                (tex, srv.unwrap())
            };
            self.textures.insert(
                key,
                CachedTex {
                    srv,
                    _tex: tex,
                    last_frame: self.frame_id,
                },
            );
        }
    }

    fn push_quad(
        &mut self,
        x: f32,
        y: f32,
        w: f32,
        h: f32,
        color: [f32; 4],
        params: [f32; 4],
        extra: [f32; 4],
        tex_key: Option<u64>,
        cleartype: bool,
    ) {
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        let start = self.verts.len() as u32;
        let x2 = x + w;
        let y2 = y + h;
        let v = |px, py, u, vv| SpriteVertex {
            pos: [px, py],
            uv: [u, vv],
            color,
            params,
            extra,
        };
        self.verts.extend_from_slice(&[
            v(x, y, 0.0, 0.0),
            v(x2, y, 1.0, 0.0),
            v(x2, y2, 1.0, 1.0),
            v(x, y, 0.0, 0.0),
            v(x2, y2, 1.0, 1.0),
            v(x, y2, 0.0, 1.0),
        ]);
        match (self.batches.last_mut(), tex_key, cleartype) {
            (Some(Batch::Solid { count, .. }), None, _) => *count += 6,
            (Some(Batch::Textured { key, count, .. }), Some(k), false) if *key == k => *count += 6,
            (Some(Batch::ClearType { key, count, .. }), Some(k), true) if *key == k => *count += 6,
            (_, None, _) => self.batches.push(Batch::Solid { start, count: 6 }),
            (_, Some(k), false) => self.batches.push(Batch::Textured {
                key: k,
                start,
                count: 6,
            }),
            (_, Some(k), true) => self.batches.push(Batch::ClearType {
                key: k,
                start,
                count: 6,
            }),
        }
    }

    pub fn present(&mut self, plates: &[PlateParams], backdrop: Option<&SharedBackdrop>) -> windows::core::Result<()> {
        let Some(rtv) = self.rtv.clone() else {
            return Ok(());
        };
        let (w, h) = self.size;
        unsafe {
            let vp = D3D11_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: w as f32,
                Height: h as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            };
            self.ctx.RSSetViewports(Some(&[vp]));
            self.ctx.RSSetState(&self.raster);
            self.ctx.OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
            self.ctx.ClearRenderTargetView(&rtv, &[0.0, 0.0, 0.0, 0.0]);
            self.ctx.OMSetBlendState(&self.blend, None, 0xFFFF_FFFF);
            self.ctx.IASetPrimitiveTopology(D3D11_PRIMITIVE_TOPOLOGY_TRIANGLELIST);

            let smps = [Some(self.sampler_linear.clone()), Some(self.sampler_point.clone())];
            self.ctx.PSSetSamplers(0, Some(&smps));

            // Pass 1: Analytical Liquid Glass plates
            self.ctx.IASetInputLayout(None);
            self.ctx.VSSetShader(&self.vs_plate, None);
            self.ctx.PSSetShader(&self.ps_plate, None);
            let bd_srv = [backdrop.map(|b| b.srv.clone())];
            self.ctx.PSSetShaderResources(0, Some(&bd_srv));

            for plate in plates {
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                if self
                    .ctx
                    .Map(&self.plate_cb, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped))
                    .is_ok()
                {
                    *(mapped.pData as *mut PlateParams) = *plate;
                    self.ctx.Unmap(&self.plate_cb, 0);
                }
                let cb = [Some(self.plate_cb.clone())];
                self.ctx.VSSetConstantBuffers(0, Some(&cb));
                self.ctx.PSSetConstantBuffers(0, Some(&cb));
                self.ctx.Draw(3, 0);
            }

            // Pass 2: Batched SDF Primitives, Icons, and ClearType Subpixel Text
            if !self.verts.is_empty() {
                if self.verts.len() > self.vbuf_cap {
                    self.vbuf_cap = self.verts.len().next_power_of_two();
                    let mut nb = None;
                    self.dev.CreateBuffer(
                        &D3D11_BUFFER_DESC {
                            ByteWidth: (self.vbuf_cap * size_of::<SpriteVertex>()) as u32,
                            Usage: D3D11_USAGE_DYNAMIC,
                            BindFlags: D3D11_BIND_VERTEX_BUFFER.0 as u32,
                            CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                            ..Default::default()
                        },
                        None,
                        Some(&mut nb),
                    )?;
                    self.vbuf = nb.unwrap();
                }
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                if self
                    .ctx
                    .Map(&self.vbuf, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped))
                    .is_ok()
                {
                    std::ptr::copy_nonoverlapping(
                        self.verts.as_ptr(),
                        mapped.pData as *mut SpriteVertex,
                        self.verts.len(),
                    );
                    self.ctx.Unmap(&self.vbuf, 0);
                }
                let mut mapped_cb = D3D11_MAPPED_SUBRESOURCE::default();
                if self
                    .ctx
                    .Map(&self.sprite_cb, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped_cb))
                    .is_ok()
                {
                    *(mapped_cb.pData as *mut SpriteCB) = SpriteCB {
                        win_size: [w as f32, h as f32],
                        pad: [0.0, 0.0],
                    };
                    self.ctx.Unmap(&self.sprite_cb, 0);
                }

                let stride = size_of::<SpriteVertex>() as u32;
                let offset = 0u32;
                self.ctx.IASetInputLayout(&self.layout);
                self.ctx
                    .IASetVertexBuffers(0, 1, Some(&Some(self.vbuf.clone())), Some(&stride), Some(&offset));
                self.ctx.VSSetShader(&self.vs_sprite, None);
                let scb = [Some(self.sprite_cb.clone())];
                self.ctx.VSSetConstantBuffers(1, Some(&scb));
                self.ctx.PSSetConstantBuffers(1, Some(&scb));

                let mut ct_active = false;
                self.ctx.PSSetShader(&self.ps_sprite, None);
                self.ctx.OMSetBlendState(&self.blend, None, 0xFFFF_FFFF);

                for b in &self.batches {
                    match *b {
                        Batch::Solid { start, count } => {
                            if ct_active {
                                self.ctx.PSSetShader(&self.ps_sprite, None);
                                self.ctx.OMSetBlendState(&self.blend, None, 0xFFFF_FFFF);
                                ct_active = false;
                            }
                            self.ctx.Draw(count, start);
                        }
                        Batch::Textured { key, start, count } => {
                            if ct_active {
                                self.ctx.PSSetShader(&self.ps_sprite, None);
                                self.ctx.OMSetBlendState(&self.blend, None, 0xFFFF_FFFF);
                                ct_active = false;
                            }
                            if let Some(t) = self.textures.get(&key) {
                                let srv = [Some(t.srv.clone())];
                                self.ctx.PSSetShaderResources(0, Some(&srv));
                                self.ctx.Draw(count, start);
                            }
                        }
                        Batch::ClearType { key, start, count } => {
                            if !ct_active {
                                self.ctx.PSSetShader(&self.ps_text_ct, None);
                                self.ctx.OMSetBlendState(&self.blend_ct, None, 0xFFFF_FFFF);
                                ct_active = true;
                            }
                            if let Some(t) = self.textures.get(&key) {
                                let srv = [Some(t.srv.clone())];
                                self.ctx.PSSetShaderResources(0, Some(&srv));
                                self.ctx.Draw(count, start);
                            }
                        }
                    }
                }
            }

            let none_srv: [Option<ID3D11ShaderResourceView>; 1] = [None];
            self.ctx.PSSetShaderResources(0, Some(&none_srv));
            self.swap.Present(1, windows::Win32::Graphics::Dxgi::DXGI_PRESENT(0)).ok()?;
            self.dcomp.Commit()?;
        }
        Ok(())
    }
}
